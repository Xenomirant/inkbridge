//! The core's errors. Apps show their text as it is, so each one reads as
//! a plain sentence for the tablet's user and says what to do where there
//! is something to do.
//!
//! The error stays flat for the apps (`#[uniffi(flat_error)]`): Kotlin and
//! Swift get the kind and the text. With fields, UniFFI's Kotlin exception
//! message would list the fields instead of the sentence.

use std::net::{IpAddr, SocketAddr};

use ib_protocol::{PROTOCOL_VERSION, ProtocolVersion, RejectReason};
use ib_session::SessionError;
use ib_transport::PairingOfferError;

#[derive(Debug, thiserror::Error, uniffi::Error)]
#[uniffi(flat_error)]
pub enum InkbridgeError {
    /// The text isn't a pairing code this app can use.
    #[error("{0}")]
    InvalidCode(String),
    /// No address of the computer answered.
    #[error("{0}")]
    Unreachable(String),
    /// The computer turned this tablet away (not paired, a spent code).
    #[error("{0}")]
    Rejected(String),
    /// Another tablet, named here, is using the computer.
    #[error("In use by {0}.")]
    Busy(String),
    /// This app and Inkbridge on the computer can't work together.
    #[error("{0}")]
    Incompatible(String),
    /// The connection failed or ended.
    #[error("{0}")]
    Transport(String),
    /// The app's own files (identity, paired computers, settings).
    #[error("Couldn't save the app's data ({0}).")]
    Storage(String),
    /// The user stopped the attempt ([`crate::Attempt::cancel`]).
    #[error("{0}")]
    Cancelled(String),
}

impl InkbridgeError {
    /// A pairing code that doesn't parse.
    pub(crate) fn invalid_code(e: &PairingOfferError) -> Self {
        Self::InvalidCode(match e {
            PairingOfferError::UnsupportedVersion => {
                "This pairing code comes from a newer Inkbridge. Update the app.".into()
            }
            PairingOfferError::NotInkbridge | PairingOfferError::BadField(_) => {
                "That isn't an Inkbridge pairing code. Scan the code that Inkbridge shows on the computer."
                    .into()
            }
        })
    }

    /// None of `tried` answered (the addresses of the pairing code).
    pub(crate) fn unreachable(tried: &[SocketAddr]) -> Self {
        let mut ips: Vec<IpAddr> = Vec::new();
        for addr in tried {
            if !ips.contains(&addr.ip()) {
                ips.push(addr.ip());
            }
        }
        let ips: Vec<String> = ips.iter().map(ToString::to_string).collect();
        let at = match ips.as_slice() {
            [] => String::new(),
            [one] => format!(" at {one}"),
            [rest @ .., last] => format!(" at {} or {last}", rest.join(", ")),
        };
        Self::Unreachable(format!(
            "Couldn't reach the computer{at}. Connect the tablet to the same network as the computer, or connect them with a USB cable."
        ))
    }

    /// The user stopped connecting.
    pub(crate) fn cancelled() -> Self {
        Self::Cancelled("Cancelled.".into())
    }

    /// Nothing answered on the USB cable.
    pub(crate) fn no_cable() -> Self {
        Self::Unreachable("No computer answered on the USB cable.".into())
    }

    /// The connection failed: `e` says how.
    pub(crate) fn connection(e: impl std::fmt::Display) -> Self {
        Self::Transport(format!("The connection to the computer failed ({e})."))
    }

    /// A call on a session that has ended.
    pub(crate) fn ended() -> Self {
        Self::Transport("The session with the computer has ended.".into())
    }

    /// Something of the app's own data couldn't be read or written.
    pub(crate) fn storage(e: impl std::fmt::Display) -> Self {
        Self::Storage(e.to_string())
    }

    /// The computer speaks protocol `host`, which this app can't.
    fn incompatible(host: ProtocolVersion) -> Self {
        Self::Incompatible(if host < PROTOCOL_VERSION {
            "Inkbridge on the computer is too old for this app. Update Inkbridge on the computer."
                .into()
        } else {
            "This app is too old for Inkbridge on the computer. Update the app.".into()
        })
    }
}

impl From<SessionError> for InkbridgeError {
    fn from(e: SessionError) -> Self {
        match e {
            SessionError::InUse { by } => Self::Busy(by),
            SessionError::Incompatible { host } => Self::incompatible(host),
            SessionError::Rejected(RejectReason::Busy) => Self::Busy("another tablet".into()),
            SessionError::Rejected(RejectReason::NotPaired) => Self::Rejected(
                "This computer doesn't know this tablet any more. Pair again: scan the code that Inkbridge shows on the computer."
                    .into(),
            ),
            SessionError::Rejected(RejectReason::BadPairingSecret) => Self::Rejected(
                "The pairing code has expired or was used already. Show a new code on the computer and scan it."
                    .into(),
            ),
            SessionError::Rejected(RejectReason::IncompatibleVersion) => Self::Incompatible(
                "This app and Inkbridge on the computer don't work together. Update both.".into(),
            ),
            SessionError::Unexpected(what) => Self::Transport(format!(
                "The computer answered in a way this app doesn't understand ({what}). Update the app and Inkbridge on the computer."
            )),
            SessionError::Transport(e) => Self::connection(e),
            SessionError::Store(e) => Self::storage(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(e: impl Into<InkbridgeError>) -> String {
        e.into().to_string()
    }

    #[test]
    fn busy_names_the_tablet_in_session() {
        let by = "Xiaoxin Pad".to_owned();
        assert_eq!(text(SessionError::InUse { by }), "In use by Xiaoxin Pad.");
        assert_eq!(
            text(SessionError::Rejected(RejectReason::Busy)),
            "In use by another tablet."
        );
    }

    #[test]
    fn rejections_say_what_to_do() {
        let not_paired = text(SessionError::Rejected(RejectReason::NotPaired));
        assert!(not_paired.contains("Pair again"), "{not_paired}");
        let spent = text(SessionError::Rejected(RejectReason::BadPairingSecret));
        assert!(spent.contains("new code"), "{spent}");
        let older = ProtocolVersion { major: 0, minor: 0 };
        let newer = ProtocolVersion {
            major: PROTOCOL_VERSION.major + 1,
            minor: 0,
        };
        assert_eq!(
            text(SessionError::Incompatible { host: older }),
            "Inkbridge on the computer is too old for this app. Update Inkbridge on the computer."
        );
        assert_eq!(
            text(SessionError::Incompatible { host: newer }),
            "This app is too old for Inkbridge on the computer. Update the app."
        );
    }

    #[test]
    fn unreachable_names_every_address_tried() {
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        let tried = [
            addr("192.168.1.5:27840"),
            addr("10.0.0.2:27840"),
            addr("192.168.1.5:27841"),
            addr("100.101.1.2:27840"),
        ];
        assert_eq!(
            InkbridgeError::unreachable(&tried).to_string(),
            "Couldn't reach the computer at 192.168.1.5, 10.0.0.2 or 100.101.1.2. Connect the tablet to \
             the same network as the computer, or connect them with a USB cable."
        );
        assert!(
            InkbridgeError::unreachable(&tried[..1])
                .to_string()
                .starts_with("Couldn't reach the computer at 192.168.1.5. ")
        );
    }

    #[test]
    fn storage_is_not_a_connection_problem() {
        let e = InkbridgeError::storage("disk full");
        assert!(matches!(e, InkbridgeError::Storage(_)));
        assert_eq!(e.to_string(), "Couldn't save the app's data (disk full).");
    }

    #[test]
    fn every_text_is_a_sentence() {
        let all = [
            InkbridgeError::invalid_code(&PairingOfferError::NotInkbridge),
            InkbridgeError::invalid_code(&PairingOfferError::UnsupportedVersion),
            InkbridgeError::unreachable(&[]),
            InkbridgeError::no_cable(),
            InkbridgeError::connection("timed out"),
            InkbridgeError::ended(),
            InkbridgeError::cancelled(),
            SessionError::Unexpected("expected HostHello").into(),
            SessionError::Rejected(RejectReason::IncompatibleVersion).into(),
        ];
        for e in all {
            let t = e.to_string();
            assert!(t.starts_with(char::is_uppercase) && t.ends_with('.'), "{t}");
        }
    }
}
