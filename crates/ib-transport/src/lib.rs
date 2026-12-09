//! Inkbridge transport layer.
//!
//! - [`Identity`]: each device's long-lived self-signed certificate. Peers are
//!   identified by its SHA-256 [`Fingerprint`], not by any CA.
//! - [`PairingOffer`]: what the host's QR code encodes (addresses, host
//!   fingerprint, one-time secret).
//! - [`HostEndpoint`] / [`ClientEndpoint`]: QUIC endpoints, with TLS over TCP
//!   as the fallback where UDP is blocked or only TCP is carried (adb). The client pins
//!   the host fingerprint from the QR code; the host requires a client
//!   certificate and exposes its fingerprint so the session layer can check it
//!   against the paired-device list.
//! - [`Control`]: length-prefixed `ControlMessage`s on the reliable stream;
//!   [`PenChannel`]: `PenBatch` datagrams.
//!
//! No session policy lives here (that's `ib-session`), so this crate stays
//! small and independently testable.

mod endpoint;
mod framing;
mod identity;
mod pairing;
mod stream;
mod tcp;
mod tls;
mod video;

pub use endpoint::{
    ALPN, ClientEndpoint, Connection, HostEndpoint, LinkStats, PenChannel, TabletListener,
    UsbmuxListener,
};
pub use framing::{Control, ControlReceiver, ControlSender};
pub use identity::{Fingerprint, Identity};
pub use pairing::{PairingOffer, PairingOfferError, PairingSecret};
pub use video::{VideoReceiver, VideoSender};

/// Errors from the transport layer.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("TLS configuration: {0}")]
    Tls(#[from] rustls::Error),
    #[error("certificate generation: {0}")]
    Certificate(#[from] rcgen::Error),
    #[error("QUIC connect: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("QUIC connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("stream write: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("stream read: {0}")]
    Read(#[from] quinn::ReadExactError),
    #[error("datagram: {0}")]
    Datagram(#[from] quinn::SendDatagramError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol decode: {0}")]
    Decode(#[from] ib_protocol::DecodeError),
    #[error("protocol encode: {0}")]
    Encode(#[from] ib_protocol::EncodeError),
    #[error("peer sent no client certificate")]
    NoPeerCertificate,
    #[error("message length {0} exceeds limit")]
    TooLong(usize),
    #[error("connection closed")]
    Closed,
    #[error("timed out")]
    TimedOut,
    #[error("TCP connection: {0}")]
    Tcp(String),
}

impl TransportError {
    /// The peer closed the connection on purpose (for example a tablet
    /// dropping the QUIC attempt that lost the race against TCP).
    pub fn closed_by_peer(&self) -> bool {
        matches!(
            self,
            Self::Connection(quinn::ConnectionError::ApplicationClosed(_)) | Self::Closed
        )
    }

    /// How the TLS handshake failed, if that is what failed (QUIC or TLS
    /// over TCP). `None` for anything else: no answer, a reset, a timeout.
    pub fn handshake_failure(&self) -> Option<HandshakeFailure> {
        use rustls::AlertDescription::AccessDenied;
        let tls = match self {
            Self::Tls(e) => Some(e),
            Self::Io(e) => e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()),
            _ => None,
        };
        if let Some(tls) = tls {
            return Some(match tls {
                rustls::Error::AlertReceived(AccessDenied) => HandshakeFailure::CertificateRefused,
                other => HandshakeFailure::Other(other.to_string()),
            });
        }
        // QUIC carries TLS alerts as "crypto" error codes (0x100 + alert).
        let refused = quinn::TransportErrorCode::crypto(u8::from(AccessDenied));
        let crypto = |code: quinn::TransportErrorCode| (0x100..0x200).contains(&u64::from(code));
        match self {
            Self::Connection(quinn::ConnectionError::ConnectionClosed(close))
                if close.error_code == refused =>
            {
                Some(HandshakeFailure::CertificateRefused)
            }
            Self::Connection(quinn::ConnectionError::ConnectionClosed(close))
                if crypto(close.error_code) =>
            {
                Some(HandshakeFailure::Other(close.to_string()))
            }
            Self::Connection(quinn::ConnectionError::TransportError(e)) if crypto(e.code) => {
                Some(HandshakeFailure::Other(e.to_string()))
            }
            _ => None,
        }
    }
}

/// Why a TLS handshake failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeFailure {
    /// The peer refused this side's certificate (TLS alert
    /// `access_denied`): a tablet that waits for another computer answers
    /// so.
    CertificateRefused,
    /// Any other failure, as text.
    Other(String),
}

impl std::fmt::Display for HandshakeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CertificateRefused => f.write_str("the peer refused this certificate"),
            Self::Other(why) => f.write_str(why),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TLS alerts reach the host as rustls errors over TCP and as crypto
    /// error codes over QUIC; both say when a tablet refused the host.
    #[test]
    fn handshake_failures_are_told_apart() {
        let alert = |d| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                rustls::Error::AlertReceived(d),
            ))
        };
        assert_eq!(
            alert(rustls::AlertDescription::AccessDenied).handshake_failure(),
            Some(HandshakeFailure::CertificateRefused)
        );
        assert!(matches!(
            alert(rustls::AlertDescription::BadCertificate).handshake_failure(),
            Some(HandshakeFailure::Other(_))
        ));
        let closed = |code| {
            TransportError::Connection(quinn::ConnectionError::ConnectionClosed(
                quinn::ConnectionClose {
                    error_code: code,
                    frame_type: None,
                    reason: bytes::Bytes::new(),
                },
            ))
        };
        assert_eq!(
            closed(quinn::TransportErrorCode::crypto(49)).handshake_failure(),
            Some(HandshakeFailure::CertificateRefused)
        );
        assert!(matches!(
            closed(quinn::TransportErrorCode::crypto(42)).handshake_failure(),
            Some(HandshakeFailure::Other(_))
        ));
        assert_eq!(TransportError::TimedOut.handshake_failure(), None);
        assert_eq!(
            TransportError::Io(std::io::ErrorKind::ConnectionReset.into()).handshake_failure(),
            None
        );
    }
}
