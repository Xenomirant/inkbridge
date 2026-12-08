//! The restore tokens of the extra screens' portal sessions (GNOME), one
//! file per tablet in the config directory. A restore token is used up
//! when a session restores it (the desktop hands out a new one), so two
//! tablets with extra screens at once can't share one: each tablet asks
//! the desktop once, the first time it is an extra screen.
//!
//! Platform-neutral so it is tested everywhere; only the Wayland host uses
//! it.

use std::path::{Path, PathBuf};

use crate::displays::Owner;

/// The one token file of hosts before per-tablet tokens. The first tablet
/// that asks for an extra screen takes it over.
const SHARED: &str = "wayland-extra-screen-token";

/// The token file of `owner`: the start of its fingerprint tells tablets
/// apart.
pub fn file_name(owner: &Owner) -> String {
    let hex = owner.to_hex();
    format!("{SHARED}-{}", &hex[..16])
}

fn path(dir: &Path, owner: &Owner) -> PathBuf {
    dir.join(file_name(owner))
}

/// The saved token of `owner`, if any. A token saved by an older host
/// (one for all tablets) becomes the token of the first tablet that asks,
/// so that tablet doesn't see the dialog again. It is moved, so no other
/// tablet uses it too.
pub fn load(dir: &Path, owner: &Owner) -> Option<String> {
    let own = path(dir, owner);
    if !own.exists() && std::fs::rename(dir.join(SHARED), &own).is_ok() {
        tracing::info!("the extra screen's saved permission now belongs to this tablet");
    }
    std::fs::read_to_string(&own)
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
}

/// Keeps `token`, the desktop's newest for `owner`'s extra screen.
pub fn save(dir: &Path, owner: &Owner, token: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(path(dir, owner), token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_transport::Fingerprint;

    const A: Owner = Fingerprint([0xa; 32]);
    const B: Owner = Fingerprint([0xb; 32]);

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ib-extra-tokens-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn each_tablet_has_its_own_file() {
        assert_eq!(file_name(&A), "wayland-extra-screen-token-0a0a0a0a0a0a0a0a");
        assert_ne!(file_name(&A), file_name(&B));
    }

    /// Tokens are used up once restored: each tablet keeps its own, and
    /// saving one tablet's leaves the other's alone.
    #[test]
    fn each_tablet_keeps_its_own_token() {
        let dir = temp_dir("own");
        assert_eq!(load(&dir, &A), None, "asks the first time");
        save(&dir, &A, "token-a").unwrap();
        save(&dir, &B, "token-b").unwrap();
        save(&dir, &A, "token-a2\n").unwrap();
        assert_eq!(load(&dir, &A).as_deref(), Some("token-a2"));
        assert_eq!(load(&dir, &B).as_deref(), Some("token-b"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An older host's one token goes to the first tablet that asks, and
    /// only to it.
    #[test]
    fn the_old_shared_token_goes_to_one_tablet() {
        let dir = temp_dir("shared");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SHARED), "old").unwrap();
        assert_eq!(load(&dir, &B).as_deref(), Some("old"));
        assert!(!dir.join(SHARED).exists());
        assert_eq!(load(&dir, &A), None);
        assert_eq!(load(&dir, &B).as_deref(), Some("old"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A tablet with a token of its own leaves the old one for another.
    #[test]
    fn a_tablet_with_its_own_token_leaves_the_shared_one() {
        let dir = temp_dir("both");
        save(&dir, &A, "mine").unwrap();
        std::fs::write(dir.join(SHARED), "old").unwrap();
        assert_eq!(load(&dir, &A).as_deref(), Some("mine"));
        assert_eq!(load(&dir, &B).as_deref(), Some("old"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
