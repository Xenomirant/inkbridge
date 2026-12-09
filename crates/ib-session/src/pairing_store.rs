//! Paired tablets, persisted as a small text file: one
//! `<fingerprint hex> @<last use, unix seconds> <device name>` per line.
//!
//! A paired tablet can inject input, so pairings don't last forever: one
//! that hasn't connected for [`FORGET_AFTER`] is dropped and has to scan
//! the QR code again. Lines from before last-use dates (`<fingerprint>
//! <name>`) count as used when they are loaded.
//!
//! Beside it, [`ADDRESSES_FILE`]: where each paired tablet listens on the
//! network while it connects, as it last said (ADR-0017), one
//! `<fingerprint hex> <address> <address>...` per line. Kept apart so an
//! older host reading the folder sees the store it knows.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ib_transport::Fingerprint;

/// How long a pairing lasts without a connection (the tablet app forgets
/// computers after the same time).
pub const FORGET_AFTER: Duration = Duration::from_hours(90 * 24);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedDevice {
    pub fingerprint: Fingerprint,
    pub name: String,
    /// Unix seconds of the last pairing or connection.
    pub last_used: u64,
}

impl PairedDevice {
    fn expired(&self, now: u64) -> bool {
        now.saturating_sub(self.last_used) > FORGET_AFTER.as_secs()
    }
}

/// The file of tablets' addresses, beside the store's.
pub const ADDRESSES_FILE: &str = "tablet-addresses.txt";

/// Most addresses kept per tablet.
pub const MAX_TABLET_ADDRESSES: usize = ib_protocol::MAX_ADDRESSES;

#[derive(Debug, Default)]
pub struct PairingStore {
    devices: Vec<PairedDevice>,
    addresses: HashMap<Fingerprint, Vec<SocketAddr>>,
    path: Option<PathBuf>,
}

/// Whether the computer could dial a tablet at `addr` (one rule for
/// remembered addresses and typed codes, ADR-0017).
fn dialable(addr: &SocketAddr) -> bool {
    ib_protocol::tablet_code::dialable(*addr)
}

/// The addresses a tablet reported that are kept: dialable, no repeats,
/// at most [`MAX_TABLET_ADDRESSES`].
pub fn kept_addresses(reported: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut kept: Vec<SocketAddr> = Vec::new();
    for a in reported.iter().filter(|a| dialable(a)) {
        // One spelling per address: an IPv4-mapped one is kept as IPv4.
        let a = SocketAddr::new(a.ip().to_canonical(), a.port());
        if !kept.contains(&a) && kept.len() < MAX_TABLET_ADDRESSES {
            kept.push(a);
        }
    }
    kept
}

fn parse_addresses(text: &str) -> HashMap<Fingerprint, Vec<SocketAddr>> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let fp = Fingerprint::from_hex(words.next()?)?;
            let addrs: Vec<SocketAddr> = words.filter_map(|w| w.parse().ok()).collect();
            Some((fp, kept_addresses(&addrs)))
        })
        .filter(|(_, a)| !a.is_empty())
        .collect()
}

/// Unix seconds now.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One line of the file, in either format.
fn parse_line(line: &str, loaded_at: u64) -> Option<PairedDevice> {
    let (fp, rest) = line.split_once(' ')?;
    let (last_used, name) = match rest.strip_prefix('@').and_then(|r| r.split_once(' ')) {
        Some((secs, name)) => (secs.parse().ok()?, name),
        None => (loaded_at, rest),
    };
    Some(PairedDevice {
        fingerprint: Fingerprint::from_hex(fp)?,
        name: name.to_owned(),
        last_used,
    })
}

impl PairingStore {
    /// In-memory store (tests, or "don't remember" mode).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Loads from `path`; a missing file means no paired devices yet.
    /// Malformed lines are skipped rather than failing the whole host, and
    /// expired pairings are dropped (the file is rewritten without them).
    pub fn load(path: &Path) -> std::io::Result<Self> {
        Self::load_at(path, now())
    }

    fn load_at(path: &Path, now: u64) -> std::io::Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let all: Vec<PairedDevice> = text.lines().filter_map(|l| parse_line(l, now)).collect();
        let count = all.len();
        // Lines from before last-use dates get today's date written down.
        let undated = text.lines().any(|l| {
            l.split_once(' ')
                .is_some_and(|(_, rest)| !rest.starts_with('@'))
        });
        let devices: Vec<PairedDevice> = all.into_iter().filter(|d| !d.expired(now)).collect();
        let mut addresses = parse_addresses(
            &std::fs::read_to_string(path.with_file_name(ADDRESSES_FILE)).unwrap_or_default(),
        );
        let known = addresses.len();
        addresses.retain(|fp, _| devices.iter().any(|d| d.fingerprint == *fp));
        let store = Self {
            devices,
            addresses,
            path: Some(path.to_owned()),
        };
        if store.addresses.len() < known {
            store.save_addresses()?;
        }
        if store.devices.len() < count {
            tracing::info!(
                forgotten = count - store.devices.len(),
                "forgot tablets that haven't connected for 90 days"
            );
        }
        if store.devices.len() < count || undated {
            store.save()?;
        }
        Ok(store)
    }

    pub fn devices(&self) -> &[PairedDevice] {
        &self.devices
    }

    /// Whether `fp` is paired and the pairing hasn't expired.
    pub fn is_paired(&self, fp: Fingerprint) -> bool {
        let now = now();
        self.devices
            .iter()
            .any(|d| d.fingerprint == fp && !d.expired(now))
    }

    /// Adds or renames a device, marks it used and persists the store.
    pub fn add(&mut self, fingerprint: Fingerprint, name: &str) -> std::io::Result<()> {
        // Names come from the network: keep them single-line and bounded.
        let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
        let last_used = now();
        match self
            .devices
            .iter_mut()
            .find(|d| d.fingerprint == fingerprint)
        {
            Some(d) => {
                d.name = name;
                d.last_used = last_used;
            }
            None => self.devices.push(PairedDevice {
                fingerprint,
                name,
                last_used,
            }),
        }
        self.save()
    }

    /// A paired tablet connected: its pairing lasts from now. Written at
    /// most once a day, so reconnects don't rewrite the file each time.
    pub fn mark_used(&mut self, fingerprint: Fingerprint) -> std::io::Result<()> {
        let now = now();
        let Some(d) = self
            .devices
            .iter_mut()
            .find(|d| d.fingerprint == fingerprint)
        else {
            return Ok(());
        };
        if now.saturating_sub(d.last_used) < 24 * 60 * 60 {
            return Ok(());
        }
        d.last_used = now;
        self.save()
    }

    pub fn remove(&mut self, fingerprint: Fingerprint) -> std::io::Result<()> {
        self.devices.retain(|d| d.fingerprint != fingerprint);
        if self.addresses.remove(&fingerprint).is_some() {
            self.save_addresses()?;
        }
        self.save()
    }

    /// Forgets every paired tablet.
    pub fn clear(&mut self) -> std::io::Result<()> {
        self.devices.clear();
        self.addresses.clear();
        self.save_addresses()?;
        self.save()
    }

    /// Where a paired tablet last said it listens while it connects.
    pub fn addresses(&self, fingerprint: Fingerprint) -> Vec<SocketAddr> {
        self.addresses
            .get(&fingerprint)
            .cloned()
            .unwrap_or_default()
    }

    /// A paired tablet said where it listens ([`kept_addresses`] of
    /// `reported`). Written only when that changed; ignored for a tablet
    /// that isn't paired.
    pub fn set_addresses(
        &mut self,
        fingerprint: Fingerprint,
        reported: &[SocketAddr],
    ) -> std::io::Result<()> {
        if !self.devices.iter().any(|d| d.fingerprint == fingerprint) {
            return Ok(());
        }
        let kept = kept_addresses(reported);
        if self
            .addresses
            .get(&fingerprint)
            .map_or(kept.is_empty(), |a| *a == kept)
        {
            return Ok(());
        }
        if kept.is_empty() {
            self.addresses.remove(&fingerprint);
        } else {
            self.addresses.insert(fingerprint, kept);
        }
        self.save_addresses()
    }

    fn save_addresses(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let path = path.with_file_name(ADDRESSES_FILE);
        if self.addresses.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        let mut lines: Vec<String> = self
            .addresses
            .iter()
            .map(|(fp, addrs)| {
                let addrs: Vec<String> = addrs.iter().map(ToString::to_string).collect();
                format!("{} {}", fp.to_hex(), addrs.join(" "))
            })
            .collect();
        lines.sort();
        write_atomically(&path, &(lines.join("\n") + "\n"))
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut text = String::new();
        for d in &self.devices {
            let _ = writeln!(
                text,
                "{} @{} {}",
                d.fingerprint.to_hex(),
                d.last_used,
                d.name
            );
        }
        write_atomically(path, &text)
    }
}

/// Write-then-rename, so a crash never leaves a truncated file. The file
/// is owner-only from its creation (it names the paired tablets and where
/// they are), like the folder when this makes it.
fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    // A file from an older version may be readable by others.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(text.as_bytes())?;
    drop(file);
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(test: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ib-pairing-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.join("paired.txt"), dir)
    }

    #[test]
    fn persists_and_sanitises_names() {
        let (path, dir) = temp_file("names");
        let mut s = PairingStore::load(&path).unwrap();
        s.add(Fingerprint([1; 32]), "Tab\nlet").unwrap();
        s.add(Fingerprint([2; 32]), "Other").unwrap();
        s.remove(Fingerprint([2; 32])).unwrap();

        let back = PairingStore::load(&path).unwrap();
        assert_eq!(back.devices().len(), 1);
        assert_eq!(back.devices()[0].fingerprint, Fingerprint([1; 32]));
        assert_eq!(back.devices()[0].name, "Tablet");
        assert!(back.is_paired(Fingerprint([1; 32])));
        assert!(!back.is_paired(Fingerprint([2; 32])));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tablet_unused_for_90_days_is_forgotten() {
        let (path, dir) = temp_file("expiry");
        let now = 1_900_000_000;
        let day = 24 * 60 * 60;
        let fresh = Fingerprint([1; 32]).to_hex();
        let stale = Fingerprint([2; 32]).to_hex();
        std::fs::write(
            &path,
            format!(
                "{fresh} @{} Recent tab\n{stale} @{} Old tab\n",
                now - 89 * day,
                now - 91 * day
            ),
        )
        .unwrap();

        let s = PairingStore::load_at(&path, now).unwrap();
        let names: Vec<&str> = s.devices().iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Recent tab"]);
        // The file no longer lists the forgotten tablet.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&stale), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lines_without_a_date_count_as_used_when_loaded() {
        let (path, dir) = temp_file("old-format");
        let fp = Fingerprint([3; 32]);
        std::fs::write(&path, format!("{} Tab with spaces\n", fp.to_hex())).unwrap();

        let s = PairingStore::load_at(&path, 1_900_000_000).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(" @1900000000 Tab with spaces"), "{text}");
        assert_eq!(
            s.devices(),
            &[PairedDevice {
                fingerprint: fp,
                name: "Tab with spaces".into(),
                last_used: 1_900_000_000,
            }]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_tablets_addresses_are_kept_until_it_is_forgotten() {
        let (path, dir) = temp_file("addresses");
        let (tab, stranger) = (Fingerprint([5; 32]), Fingerprint([6; 32]));
        let mut s = PairingStore::load(&path).unwrap();
        s.add(tab, "Tab").unwrap();
        s.set_addresses(
            tab,
            &[at("10.200.71.98:27841"), at("[::ffff:192.168.4.2]:40000")],
        )
        .unwrap();
        s.set_addresses(stranger, &[at("10.0.0.9:27841")]).unwrap();

        let mut back = PairingStore::load(&path).unwrap();
        assert_eq!(
            back.addresses(tab),
            [at("10.200.71.98:27841"), at("192.168.4.2:40000")]
        );
        assert!(back.addresses(stranger).is_empty(), "only paired tablets");
        back.remove(tab).unwrap();
        assert!(!dir.join(ADDRESSES_FILE).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_files_are_readable_by_their_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (path, dir) = temp_file("private-files");
        let tab = Fingerprint([9; 32]);
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut s = PairingStore::load(&path).unwrap();
        s.add(tab, "Tab").unwrap();
        s.set_addresses(tab, &[at("10.0.0.7:27841")]).unwrap();
        for file in [path.clone(), dir.join(ADDRESSES_FILE)] {
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", file.display());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_dialable_addresses_are_kept_and_at_most_four() {
        let reported = [
            at("127.0.0.1:27841"),
            at("0.0.0.0:27841"),
            at("169.254.3.4:27841"),
            at("[fe80::1]:27841"),
            at("224.0.0.251:5353"),
            at("10.0.0.2:0"),
            at("[::ffff:127.0.0.1]:27841"),
            at("[2001:db8::7]:27841"),
            at("10.0.0.2:27841"),
            at("[::ffff:10.0.0.2]:27841"),
            at("10.0.0.2:27841"),
            at("10.0.0.3:27841"),
            at("10.0.0.4:27841"),
            at("10.0.0.5:27841"),
            at("10.0.0.6:27841"),
        ];
        assert_eq!(
            kept_addresses(&reported),
            [
                at("10.0.0.2:27841"),
                at("10.0.0.3:27841"),
                at("10.0.0.4:27841"),
                at("10.0.0.5:27841")
            ]
        );
    }

    #[test]
    fn addresses_of_tablets_no_longer_paired_are_dropped_on_load() {
        let (path, dir) = temp_file("stale-addresses");
        let (tab, gone) = (Fingerprint([7; 32]), Fingerprint([8; 32]));
        std::fs::write(&path, format!("{} @{} Tab\n", tab.to_hex(), now())).unwrap();
        std::fs::write(
            dir.join(ADDRESSES_FILE),
            format!(
                "{} 10.0.0.7:27841\n{} 10.0.0.8:27841 nonsense\n",
                tab.to_hex(),
                gone.to_hex()
            ),
        )
        .unwrap();
        let s = PairingStore::load(&path).unwrap();
        assert_eq!(s.addresses(tab), [at("10.0.0.7:27841")]);
        let text = std::fs::read_to_string(dir.join(ADDRESSES_FILE)).unwrap();
        assert!(!text.contains(&gone.to_hex()), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_connection_renews_the_pairing() {
        let (path, dir) = temp_file("renew");
        let fp = Fingerprint([4; 32]);
        let long_ago = now() - 30 * 24 * 60 * 60;
        std::fs::write(&path, format!("{} @{long_ago} Tab\n", fp.to_hex())).unwrap();

        let mut s = PairingStore::load(&path).unwrap();
        s.mark_used(fp).unwrap();
        let back = PairingStore::load(&path).unwrap();
        assert!(back.devices()[0].last_used >= now() - 5);
        let _ = std::fs::remove_dir_all(dir);
    }
}
