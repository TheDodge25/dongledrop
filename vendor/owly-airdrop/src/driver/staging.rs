//! The extraction sandbox: a fresh staging directory that an upload is
//! written into, moved into the destination only once it's complete (SEC-1),
//! without overwriting anything there (SEC-2).
//!
//! Paths come from the extraction rules already validated, and only this
//! code creates anything in staging, so no entry in it can be a symlink or
//! lead outside it.

use std::io;
use std::path::{Path, PathBuf};

use tokio::fs;
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::proto::archive::extract::{RelPath, collision_name};

/// Received bytes reach the file in writes of this size: each write is a
/// trip to a blocking thread, and the archive comes in 64 KB pieces.
const WRITE_BUF: usize = 1 << 20;
/// How much is written between two looks at the free space.
const SPACE_EVERY: u64 = 16 << 20;

/// The free space where `path` is, in bytes, for a program without special rights. `None` where
/// the system doesn't say.
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let s = rustix::fs::statvfs(path).ok()?;
        Some(s.f_bavail.saturating_mul(s.f_frsize))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub struct Staging {
    dir: tempfile::TempDir,
    dest: PathBuf,
    file: Option<BufWriter<fs::File>>,
    /// Top-level names, in the order they arrived.
    top: Vec<String>,
    /// Free space an upload must leave.
    keep_free: u64,
    /// Written since the free space was last looked at.
    unchecked: u64,
}

impl Staging {
    /// A staging directory inside `dest`, so moving out of it is a rename.
    pub async fn new(dest: &Path) -> io::Result<Self> {
        fs::create_dir_all(dest).await?;
        let dest = dest.to_path_buf();
        let dir = tokio::task::spawn_blocking({
            let dest = dest.clone();
            move || {
                tempfile::Builder::new()
                    .prefix(".owly-staging-")
                    .tempdir_in(dest)
            }
        })
        .await
        .map_err(io::Error::other)??;
        Ok(Staging {
            dir,
            dest,
            file: None,
            top: Vec::new(),
            keep_free: 0,
            unchecked: SPACE_EVERY,
        })
    }

    /// Fails a write that would leave less than `octets` free: a sender may offer a small
    /// file and send a huge one.
    pub fn keep_free(mut self, octets: u64) -> Self {
        self.keep_free = octets;
        self
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    fn join(&mut self, path: &RelPath) -> PathBuf {
        let first = &path.components()[0];
        if !self.top.contains(first) {
            self.top.push(first.clone());
        }
        let mut out = self.dir.path().to_path_buf();
        out.extend(path.components());
        out
    }

    pub async fn create_dir(&mut self, path: &RelPath) -> io::Result<()> {
        let path = self.join(path);
        fs::create_dir_all(path).await
    }

    pub async fn create_file(&mut self, path: &RelPath) -> io::Result<()> {
        // The last file's buffered bytes first.
        self.end_file().await?;
        let path = self.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o644);
        self.file = Some(BufWriter::with_capacity(WRITE_BUF, options.open(path).await?));
        Ok(())
    }

    pub async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.unchecked += data.len() as u64;
        if self.keep_free > 0 && self.unchecked >= SPACE_EVERY {
            self.unchecked = 0;
            if free_space(self.dir.path()).is_some_and(|free| free < self.keep_free) {
                return Err(io::Error::new(io::ErrorKind::StorageFull, "the storage is almost full"));
            }
        }
        match &mut self.file {
            Some(file) => file.write_all(data).await,
            None => Err(io::Error::other("no file open")),
        }
    }

    pub async fn end_file(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            file.flush().await?;
        }
        Ok(())
    }

    /// Moves everything into the destination, renaming on collision, and
    /// returns where each top-level item ended up. Staging is removed.
    pub async fn finish(mut self) -> io::Result<Vec<PathBuf>> {
        self.end_file().await?;
        let staging = self.dir.path().to_path_buf();
        let dest = self.dest.clone();
        let top = std::mem::take(&mut self.top);
        tokio::task::spawn_blocking(move || {
            let mut moved = Vec::new();
            for name in top {
                match move_unique(&staging.join(&name), &dest, &name) {
                    Ok(path) => moved.push(path),
                    Err(error) => {
                        rollback(&moved);
                        return Err(error);
                    }
                }
            }
            Ok(moved)
        })
        .await
        .map_err(io::Error::other)?
        // `self.dir` is dropped here, removing staging and anything left in it.
    }
}

/// Renames `from` to `dest/name`, or the first free `name (n)`, never
/// replacing what's there (SEC-2).
fn move_unique(from: &Path, dest: &Path, name: &str) -> io::Result<PathBuf> {
    for n in 0..10_000 {
        let candidate = if n == 0 {
            name.to_string()
        } else {
            collision_name(name, n)
        };
        let to = dest.join(&candidate);
        match rename_noreplace(from, &to) {
            Ok(()) => return Ok(to),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free name"))
}

#[cfg(target_os = "linux")]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
    renameat2(AT_FDCWD, from, AT_FDCWD, to, RenameFlags::RENAME_NOREPLACE).map_err(io::Error::from)
}

/// Without an atomic no-replace rename, check first. The race is with the
/// destination's owner, not with the sender.
#[cfg(not(any(target_os = "linux", windows)))]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both buffers are terminated and live through this synchronous call.
    // Omitting REPLACE_EXISTING makes collision handling atomic, including races.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Roll back only paths returned by this staging transaction.
pub fn rollback(paths: &[PathBuf]) {
    for path in paths.iter().rev() {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
        {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> RelPath {
        RelPath::parse(p).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_upload_leaves_the_free_space_asked_for() {
        let dest = tempfile::tempdir().unwrap();
        let mut staging = Staging::new(dest.path()).await.unwrap().keep_free(u64::MAX);
        staging.create_file(&path("a")).await.unwrap();
        let e = staging.write(b"x").await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        drop(staging);
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);

        let mut staging = Staging::new(dest.path()).await.unwrap().keep_free(1);
        staging.create_file(&path("a")).await.unwrap();
        staging.write(b"x").await.unwrap();
        assert_eq!(staging.finish().await.unwrap(), [dest.path().join("a")]);
    }

    #[tokio::test]
    async fn directory_collisions_preserve_existing_contents() {
        let dest = tempfile::tempdir().unwrap();
        std::fs::create_dir(dest.path().join("same")).unwrap();
        std::fs::write(dest.path().join("same/user.txt"), b"original").unwrap();
        let mut s = Staging::new(dest.path()).await.unwrap();
        s.create_dir(&path("same")).await.unwrap();
        s.create_file(&path("same/new.txt")).await.unwrap();
        s.write(b"new").await.unwrap();
        let paths = s.finish().await.unwrap();
        assert_eq!(paths, [dest.path().join("same (1)")]);
        assert_eq!(
            std::fs::read(dest.path().join("same/user.txt")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(dest.path().join("same (1)/new.txt")).unwrap(),
            b"new"
        );
    }

    // spec: SEC-1, SEC-2
    #[tokio::test]
    async fn moves_into_place_without_overwriting() {
        let dest = tempfile::tempdir().unwrap();
        std::fs::write(dest.path().join("a.txt"), b"mine").unwrap();
        let mut s = Staging::new(dest.path()).await.unwrap();
        let staging = s.path().to_path_buf();
        assert!(staging.starts_with(dest.path()));
        s.create_file(&path("a.txt")).await.unwrap();
        s.write(b"theirs").await.unwrap();
        s.create_dir(&path("d")).await.unwrap();
        s.create_file(&path("d/e/f")).await.unwrap();
        s.write(b"deep").await.unwrap();
        let moved = s.finish().await.unwrap();
        assert_eq!(
            moved,
            [dest.path().join("a (1).txt"), dest.path().join("d")]
        );
        assert_eq!(std::fs::read(dest.path().join("a.txt")).unwrap(), b"mine");
        assert_eq!(
            std::fs::read(dest.path().join("a (1).txt")).unwrap(),
            b"theirs"
        );
        assert_eq!(std::fs::read(dest.path().join("d/e/f")).unwrap(), b"deep");
        assert!(!staging.exists());
    }

    #[tokio::test]
    async fn dropping_discards_everything() {
        let dest = tempfile::tempdir().unwrap();
        let mut s = Staging::new(dest.path()).await.unwrap();
        s.create_file(&path("x")).await.unwrap();
        s.write(b"partial").await.unwrap();
        drop(s);
        assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn never_replaces_a_file_in_staging() {
        let dest = tempfile::tempdir().unwrap();
        let mut s = Staging::new(dest.path()).await.unwrap();
        s.create_file(&path("x")).await.unwrap();
        assert_eq!(
            s.create_file(&path("x")).await.unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
