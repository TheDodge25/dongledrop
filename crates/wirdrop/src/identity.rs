//! Who this device is to AirDrop peers: its TLS identity (self-signed, or an Apple ID's), and what
//! has to stay the same from one run to the next (the AWDL address and the mDNS service ID).
//!
//! A device can have several Apple IDs. Each has its own identity, and an [Account] that its
//! receiver and sender share.
use std::io;
use std::path::{Path, PathBuf};

use owly_airdrop::driver::tls;
use owly_airdrop::proto::apple_id::{self, AppleIdentity};
use owly_awdl::MacAddr;

pub use owly_airdrop::proto::apple_id::Account;

/// A receiver's TLS identity.
#[derive(Debug, Clone)]
pub struct Identity {
    tls: tls::Identity,
    account: Option<Account>,
}

impl Identity {
    /// The Apple ID AirDrop identity in `dir`: certificate.der, key.pk8.der (PKCS#8) and
    /// validation_record.cms, with intermediate.der and hashes.txt if there (lines of "email
    /// <sha256 hex>" and "phone <sha256 hex>").
    ///
    /// Puts the record into [Account::global], and owly sends it in /Discover and /Ask. The
    /// intermediate certificate goes into the TLS chain.
    pub fn apple_id(dir: &Path) -> io::Result<Identity> {
        Self::apple_id_as(dir, Account::global())
    }

    /// [Identity::apple_id] into `account`: one of this device's several Apple IDs.
    pub fn apple_id_as(dir: &Path, account: Account) -> io::Result<Identity> {
        let read = |name: &str| std::fs::read(dir.join(name));
        let cert = read("certificate.der")?;
        let key = read("key.pk8.der")?;
        let (emails, phones) = install_record(dir, &account)?;
        let contacts = load_contacts(dir, &account);
        tracing::info!(
            "Apple ID AirDrop identity from {} ({} email, {} phone hashes, {} contact hashes)",
            dir.display(),
            emails,
            phones,
            contacts.unwrap_or(0)
        );
        let intermediates = account.get().map(|i| i.intermediates.clone()).unwrap_or_default();
        let tls = tls::Identity::from_der(cert, key).with_intermediates(intermediates);
        Ok(Identity { tls, account: Some(account) })
    }

    /// A self-signed identity kept in `dir`, made on first use. Phones see it in Everyone mode.
    pub fn anonymous(dir: &Path) -> io::Result<Identity> {
        Ok(Identity {
            tls: tls::Identity::load_or_generate(dir)?,
            account: None,
        })
    }

    /// The Apple ID identity in `apple_dir` if there is one, else the anonymous one in `state_dir`.
    pub fn load(apple_dir: Option<&Path>, state_dir: &Path) -> io::Result<Identity> {
        match apple_dir {
            Some(dir) => match std::fs::metadata(dir.join("validation_record.cms")) {
                Ok(m) if m.is_file() => Self::apple_id(dir),
                result => {
                    let why = result.err().map_or_else(|| "not a file".to_string(), |e| e.to_string());
                    tracing::warn!("can't read the Apple ID identity in {} ({why}), so going on without it", dir.display());
                    Self::anonymous(state_dir)
                }
            },
            None => Self::anonymous(state_dir),
        }
    }
}

/// The hashes of the user's contacts: contact_hashes.txt in the identity's folder, with the SHA-256
/// (hex) of one phone number or email address on each line. Put into `account`, its receiver shows
/// this device as a contact only to those people's devices. Returns how many there are, or None
/// without the file.
pub fn load_contacts(dir: &Path, account: &Account) -> Option<usize> {
    let text = std::fs::read_to_string(dir.join(CONTACTS_FILE)).ok()?;
    let set: std::collections::HashSet<[u8; 32]> = text.lines().filter_map(|l| apple_id::hex32(l.trim())).collect();
    let n = set.len();
    account.set_contacts(set);
    Some(n)
}

const CONTACTS_FILE: &str = "contact_hashes.txt";

/// Puts the validation record in `dir` into `account` (the receiver and the sender send it). Leaves
/// the TLS key alone. Returns how many email and phone hashes there are.
pub fn install_record(dir: &Path, account: &Account) -> io::Result<(usize, usize)> {
    let record = std::fs::read(dir.join("validation_record.cms"))?;
    let intermediates = std::fs::read(dir.join("intermediate.der")).map(|c| vec![c]).unwrap_or_default();
    let (mut emails, mut phones) = (Vec::new(), Vec::new());
    if let Ok(text) = std::fs::read_to_string(dir.join("hashes.txt")) {
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let (Some(kind), Some(Some(prefix))) = (fields.next(), fields.next().map(hash_prefix)) else {
                continue;
            };
            match kind {
                "email" => emails.push(prefix),
                "phone" => phones.push(prefix),
                _ => {}
            }
        }
    }
    let nth = |v: &[[u8; 2]], i: usize| v.get(i).copied().unwrap_or_default();
    // The BLE hash fields: Apple ID, phone number, email, second email. The Apple ID is an email
    // address.
    let ble_hashes = [nth(&emails, 0), nth(&phones, 0), nth(&emails, 0), nth(&emails, 1)];
    account.install(AppleIdentity {
        record,
        intermediates,
        ble_hashes,
    });
    Ok((emails.len(), phones.len()))
}

impl Identity {
    pub fn is_apple_id(&self) -> bool {
        self.account.is_some()
    }

    /// The Apple ID, if this is an Apple ID's identity.
    pub fn account(&self) -> Option<&Account> {
        self.account.as_ref()
    }

    pub fn tls(&self) -> &tls::Identity {
        &self.tls
    }
}

fn hash_prefix(hex: &str) -> Option<[u8; 2]> {
    let byte = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
    Some([byte(0)?, byte(2)?])
}

/// What is kept from one run to the next. Peers remember both, so changing them makes this look
/// like a new device.
#[derive(Debug, Clone)]
pub struct State {
    dir: PathBuf,
}

impl State {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<State> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(State { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Our AWDL address (awdl-mac.txt): random, unicast and locally administered. Made once.
    pub fn awdl_mac(&self) -> io::Result<[u8; 6]> {
        let path = self.dir.join("awdl-mac.txt");
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(mac) = text.trim().parse::<MacAddr>()
            && mac.0[0] & 1 == 0
            && mac.0 != [0; 6]
        {
            return Ok(mac.0);
        }
        let mut mac = random::<6>()?;
        mac[0] = (mac[0] & 0xfc) | 0x02;
        std::fs::write(&path, MacAddr(mac).to_string())?;
        Ok(mac)
    }

    /// The mDNS instance name, which is also the AirDrop SenderID (service-id.txt): 12 hex digits.
    /// Made once.
    pub fn service_id(&self) -> io::Result<String> {
        self.service_id_in("service-id.txt")
    }

    /// The service ID of the receiver for another of this device's Apple IDs
    /// (service-id-<key>.txt). `key` is the name of that account's folder.
    pub fn service_id_for(&self, key: &str) -> io::Result<String> {
        let key: String = key.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        self.service_id_in(&format!("service-id-{key}.txt"))
    }

    fn service_id_in(&self, name: &str) -> io::Result<String> {
        let path = self.dir.join(name);
        if let Ok(text) = std::fs::read_to_string(&path) {
            let id = text.trim();
            if id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(id.to_string());
            }
        }
        let id = owly_airdrop::proto::mdns::service_id(random::<6>()?);
        std::fs::write(&path, &id)?;
        Ok(id)
    }
}

pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_keeps_its_values() {
        let dir = std::env::temp_dir().join(format!("wirdrop-state-{}", std::process::id()));
        let state = State::open(&dir).unwrap();
        let (mac, id) = (state.awdl_mac().unwrap(), state.service_id().unwrap());
        assert_eq!(mac[0] & 0x03, 0x02);
        assert_eq!(id.len(), 12);
        assert_eq!((state.awdl_mac().unwrap(), state.service_id().unwrap()), (mac, id));
        let other = state.service_id_for("2").unwrap();
        assert_ne!(other, state.service_id().unwrap());
        assert_eq!(state.service_id_for("2").unwrap(), other);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hash_prefixes() {
        assert_eq!(hash_prefix("5b64b2d8"), Some([0x5b, 0x64]));
        assert_eq!(hash_prefix("5b"), None);
    }
}
