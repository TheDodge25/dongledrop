//! Whom something was accepted from, so that the app can warn when another device uses the same
//! name. A device can call itself anything, but most Apple devices also prove which Apple account
//! they belong to ([Request::tls_account](crate::airdrop::Request)).
use std::io;
use std::path::{Path, PathBuf};

use ring::digest;

/// Devices remembered at most; the one accepted longest ago goes first.
const MOST: usize = 1000;

/// What we know about a device that asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Nothing was accepted from this name before.
    New,
    /// Something was accepted from this name and this account.
    Known,
    /// Something was accepted from this name, but from another account.
    Other,
    /// Something was accepted from this name, and this device proves no account.
    Unproven,
}

/// The devices accepted before: a file with a line for each, the fingerprints of its name and of its
/// account. Read anew each time, so the app can delete it at any moment.
#[derive(Debug, Clone)]
pub struct Known(PathBuf);

impl Known {
    /// Kept in the state folder `dir`. The app deletes it by this name.
    pub fn new(dir: &Path) -> Known {
        Known(dir.join("accepted-devices"))
    }

    pub fn standing(&self, name: &str, account: Option<&str>) -> io::Result<Standing> {
        let name = fingerprint(&plain(name));
        let lines = self.lines()?;
        let mut same_name = lines.iter().filter_map(|l| l.split_once(' ')).filter(|(n, _)| *n == name).peekable();
        if same_name.peek().is_none() {
            return Ok(Standing::New);
        }
        let Some(account) = account.map(fingerprint) else {
            return Ok(Standing::Unproven);
        };
        Ok(if same_name.any(|(_, a)| a == account) {
            Standing::Known
        } else {
            Standing::Other
        })
    }

    /// Remembers that something was accepted from this name and account.
    pub fn accepted(&self, name: &str, account: &str) -> io::Result<()> {
        let line = format!("{} {}", fingerprint(&plain(name)), fingerprint(account));
        let mut lines = self.lines()?;
        lines.retain(|l| *l != line);
        lines.push(line);
        let from = lines.len().saturating_sub(MOST);
        // Whole or not at all: we can be stopped at any moment.
        let new = self.0.with_extension("new");
        std::fs::write(&new, lines[from..].join("\n") + "\n")?;
        std::fs::rename(new, &self.0)
    }

    fn lines(&self) -> io::Result<Vec<String>> {
        match std::fs::read_to_string(&self.0) {
            Ok(text) => Ok(text.lines().map(str::to_string).collect()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

/// A name without what is easily missed: case, spaces and punctuation. "Anna’s iPad" and
/// "Annas ipad" are one name.
fn plain(name: &str) -> String {
    let letters: String = name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    if letters.is_empty() { name.trim().to_string() } else { letters }
}

fn fingerprint(s: &str) -> String {
    digest::digest(&digest::SHA256, s.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(test: &str) -> Known {
        let dir = std::env::temp_dir().join(format!("known-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Known::new(&dir)
    }

    #[test]
    fn another_account_with_an_accepted_name_stands_out() {
        let k = known("other");
        let ask = |name, account| k.standing(name, account).unwrap();
        assert_eq!(ask("Anna’s iPad", Some("anna")), Standing::New);
        k.accepted("Anna’s iPad", "anna").unwrap();
        assert_eq!(ask("Anna’s iPad", Some("anna")), Standing::Known);
        for name in ["Anna’s iPad", "Anna's iPad", " annas  IPAD\u{200b}"] {
            assert_eq!(ask(name, Some("mallory")), Standing::Other, "{name:?}");
            assert_eq!(ask(name, None), Standing::Unproven, "{name:?}");
        }
        // Her other devices, and other people's.
        assert_eq!(ask("Anna’s iPhone", Some("anna")), Standing::New);
        assert_eq!(ask("Ben’s iPad", None), Standing::New);
        // Two people whose devices are both called "iPad", say.
        k.accepted("Anna’s iPad", "ben").unwrap();
        assert_eq!(ask("Anna’s iPad", Some("anna")), Standing::Known);
        assert_eq!(ask("Anna’s iPad", Some("ben")), Standing::Known);
        assert_eq!(ask("Anna’s iPad", Some("mallory")), Standing::Other);
        // The app forgets them while we run.
        std::fs::remove_file(&k.0).unwrap();
        assert_eq!(ask("Anna’s iPad", Some("mallory")), Standing::New);
    }

    #[test]
    fn names_without_letters_are_told_apart() {
        let k = known("emoji");
        k.accepted("🍎", "anna").unwrap();
        assert_eq!(k.standing("🍎", Some("ben")).unwrap(), Standing::Other);
        assert_eq!(k.standing("🍐", Some("ben")).unwrap(), Standing::New);
        assert_eq!(k.standing("", Some("ben")).unwrap(), Standing::New);
    }

    #[test]
    fn the_file_names_nobody_and_stays_small() {
        let k = known("file");
        k.accepted("Anna’s iPad", "anna").unwrap();
        for i in 0..MOST {
            k.accepted("Anna’s iPad", "anna").unwrap();
            if i % 2 == 0 {
                k.accepted(&format!("iPad {i}"), "ben").unwrap();
            }
        }
        let text = std::fs::read_to_string(&k.0).unwrap();
        assert_eq!(text.lines().count(), 1 + MOST / 2, "once each");
        assert!(text.lines().all(|l| l.len() == 129) && !text.contains("anna"));
        for i in 0..MOST {
            k.accepted(&format!("iPhone {i}"), "ben").unwrap();
        }
        assert_eq!(k.lines().unwrap().len(), MOST);
        assert_eq!(k.standing("Anna’s iPad", Some("anna")).unwrap(), Standing::New, "the oldest went");
    }
}
