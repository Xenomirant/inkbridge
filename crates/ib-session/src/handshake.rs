//! Pairing + hello exchange on the control stream (see `docs/protocol.md`).

use ib_protocol::{
    Capabilities, ClientHello, ControlMessage, HostHello, PAIRING_SECRET_LEN, PROTOCOL_VERSION,
    ProtocolVersion, Region, Reject, RejectReason, TransportKind,
};
use ib_transport::{Control, Fingerprint, PairingSecret, TransportError};
use tokio::sync::Mutex;

use crate::PairingStore;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("peer rejected the session: {0:?}")]
    Rejected(RejectReason),
    /// The computer's protocol major version differs from this client's.
    #[error("the computer speaks protocol {host}, this tablet {PROTOCOL_VERSION}")]
    Incompatible { host: ProtocolVersion },
    /// Another tablet, `by`, is in session, and this connection wasn't
    /// asked for by the user, so it doesn't take over.
    #[error("the computer is in use by {by}")]
    InUse { by: String },
    #[error("unexpected message during handshake: {0}")]
    Unexpected(&'static str),
    #[error("could not save paired device: {0}")]
    Store(#[from] std::io::Error),
}

/// What the host offers to every session.
#[derive(Debug, Clone)]
pub struct HostSettings {
    pub host_name: String,
    pub caps: Capabilities,
    pub region: Region,
    pub transport: TransportKind,
}

/// Host side, first part: authenticates the peer. `host_name` is told to a
/// tablet that pairs; `pending_secret` is the secret currently shown in the
/// QR code, if pairing mode is open. Returns the client's hello and whether
/// it used that secret (the caller must then retire it); on failure the
/// client has already been told why.
///
/// `store` is locked only around its own reads and writes, never while
/// waiting on the network, so a slow or silent peer can't keep the paired
/// tablets from anyone else. Nothing here times out: the caller bounds the
/// whole exchange.
pub async fn host_authenticate(
    ctl: &mut Control,
    peer: Fingerprint,
    host_name: &str,
    store: &Mutex<PairingStore>,
    pending_secret: Option<PairingSecret>,
) -> Result<(ClientHello, bool), SessionError> {
    let mut msg = ctl.recv().await?;
    let mut used_secret = false;

    if let ControlMessage::PairRequest {
        secret,
        device_name,
    } = &msg
    {
        if !pending_secret.is_some_and(|s| s.matches(secret)) {
            reject(ctl, RejectReason::BadPairingSecret).await?;
            return Err(SessionError::Rejected(RejectReason::BadPairingSecret));
        }
        let known = {
            let mut store = store.lock().await;
            let known = store.is_paired(peer);
            store.add(peer, device_name)?;
            known
        };
        used_secret = true;
        if known {
            tracing::info!(device = %device_name, fingerprint = ?peer, "known device paired again");
        } else {
            tracing::info!(device = %device_name, fingerprint = ?peer, "paired new device");
        }
        ctl.send(&ControlMessage::PairAccepted {
            host_name: host_name.to_owned(),
        })
        .await?;
        msg = ctl.recv().await?;
    }

    let ControlMessage::ClientHello(hello) = msg else {
        return Err(SessionError::Unexpected("expected ClientHello"));
    };
    let paired = {
        let mut store = store.lock().await;
        let paired = store.is_paired(peer);
        if paired && let Err(e) = store.mark_used(peer) {
            tracing::warn!("could not save when the tablet was last used: {e}");
        }
        paired
    };
    if !paired {
        reject(ctl, RejectReason::NotPaired).await?;
        return Err(SessionError::Rejected(RejectReason::NotPaired));
    }
    if !hello.version.is_compatible_with(PROTOCOL_VERSION) {
        reject(ctl, RejectReason::IncompatibleVersion).await?;
        return Err(SessionError::Rejected(RejectReason::IncompatibleVersion));
    }
    Ok((hello, used_secret))
}

/// Host side, second part: answers an authenticated client's hello with
/// what this host offers.
pub async fn host_hello(
    ctl: &mut Control,
    hello: &ClientHello,
    settings: &HostSettings,
) -> Result<(), SessionError> {
    let mut caps = settings.caps.clone();
    caps.pen = caps.pen.intersect(hello.caps.pen);
    ctl.send(&ControlMessage::HostHello(HostHello {
        version: PROTOCOL_VERSION,
        host_name: settings.host_name.clone(),
        codec: settings.caps.negotiate_codec(&hello.caps),
        caps,
        region: settings.region,
        display: settings.region,
        transport: settings.transport,
    }))
    .await?;
    Ok(())
}

/// Host side, both parts: [`host_authenticate`], then [`host_hello`].
pub async fn host_handshake(
    ctl: &mut Control,
    peer: Fingerprint,
    settings: &HostSettings,
    store: &Mutex<PairingStore>,
    pending_secret: Option<PairingSecret>,
) -> Result<(ClientHello, bool), SessionError> {
    let (hello, used_secret) =
        host_authenticate(ctl, peer, &settings.host_name, store, pending_secret).await?;
    host_hello(ctl, &hello, settings).await?;
    Ok((hello, used_secret))
}

/// Host side, for a client of protocol 0.6 or later that authenticated
/// while the tablet `by` is in session: asks whether it takes over.
/// `Ok(true)` if it answered `TakeOver`, `Ok(false)` if it declined
/// (`Goodbye`, or it closed). Nothing here times out: the caller bounds it.
pub async fn host_ask_take_over(ctl: &mut Control, by: &str) -> Result<bool, SessionError> {
    ctl.send(&ControlMessage::InUse { by: by.to_owned() })
        .await?;
    match ctl.recv().await {
        Ok(ControlMessage::TakeOver) => Ok(true),
        Ok(ControlMessage::Goodbye) => Ok(false),
        Err(e) if e.closed_by_peer() => Ok(false),
        Err(e) => Err(e.into()),
        Ok(_) => Err(SessionError::Unexpected("expected TakeOver or Goodbye")),
    }
}

/// Host side: turns an authenticated client away with `reason` (for
/// clients before protocol 0.6, `Busy` while another tablet is in session).
pub async fn host_reject(ctl: &mut Control, reason: RejectReason) -> Result<(), SessionError> {
    Ok(reject(ctl, reason).await?)
}

async fn reject(ctl: &mut Control, reason: RejectReason) -> Result<(), TransportError> {
    ctl.send(&ControlMessage::Reject(Reject {
        reason,
        host_version: PROTOCOL_VERSION,
    }))
    .await?;
    // The caller drops the connection next; make sure the reason arrives.
    ctl.close_send().await;
    Ok(())
}

/// Client side. Pass `pair_secret` (from the QR code) on first contact.
/// `take_over`: the user asked for this connection (tapped the computer,
/// scanned its code), so if another tablet is in session this one takes
/// the computer over; connections the app makes on its own pass `false`
/// and get [`SessionError::InUse`] instead.
pub async fn client_handshake(
    ctl: &mut Control,
    hello: ClientHello,
    pair_secret: Option<([u8; PAIRING_SECRET_LEN], String)>,
    take_over: bool,
) -> Result<HostHello, SessionError> {
    if let Some((secret, device_name)) = pair_secret {
        ctl.send(&ControlMessage::PairRequest {
            secret,
            device_name,
        })
        .await?;
        match ctl.recv().await? {
            ControlMessage::PairAccepted { .. } => {}
            ControlMessage::Reject(r) => return Err(rejected(&r)),
            _ => return Err(SessionError::Unexpected("expected PairAccepted")),
        }
    }
    ctl.send(&ControlMessage::ClientHello(hello)).await?;
    let mut asked = false;
    loop {
        match ctl.recv().await? {
            ControlMessage::HostHello(h) => return Ok(h),
            ControlMessage::Reject(r) => return Err(rejected(&r)),
            // Hosts of 0.6 or later ask; older ones make the tablet wait.
            ControlMessage::InUse { by } if take_over && !asked => {
                tracing::info!(tablet = %by, "taking the computer over");
                ctl.send(&ControlMessage::TakeOver).await?;
                asked = true;
            }
            ControlMessage::InUse { by } => {
                let _ = ctl.send(&ControlMessage::Goodbye).await;
                ctl.close_send().await;
                return Err(SessionError::InUse { by });
            }
            _ => return Err(SessionError::Unexpected("expected HostHello")),
        }
    }
}

/// The error for a host's rejection.
fn rejected(r: &Reject) -> SessionError {
    match r.reason {
        RejectReason::IncompatibleVersion => SessionError::Incompatible {
            host: r.host_version,
        },
        reason => SessionError::Rejected(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_protocol::{PenFeatures, VideoCodec};
    use ib_transport::{ClientEndpoint, HostEndpoint, Identity};

    /// Bounds every network wait, so a regression fails instead of hanging.
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    fn caps(pen: PenFeatures) -> Capabilities {
        Capabilities {
            video_codecs: vec![VideoCodec::H264],
            max_width: 2560,
            max_height: 1600,
            max_fps: 60,
            pen,
        }
    }

    fn settings() -> HostSettings {
        HostSettings {
            host_name: "PC".into(),
            caps: caps(PenFeatures {
                pressure: true,
                tilt: true,
                eraser: true,
                ..Default::default()
            }),
            region: Region {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            transport: TransportKind::Wifi,
        }
    }

    fn hello() -> ClientHello {
        ClientHello {
            version: PROTOCOL_VERSION,
            device_name: "Tablet".into(),
            caps: caps(PenFeatures {
                pressure: true,
                hover: true,
                eraser: true,
                ..Default::default()
            }),
            screen_width: 2560,
            screen_height: 1600,
        }
    }

    /// Runs one host handshake against one client handshake over real QUIC.
    async fn run(
        store: PairingStore,
        pending: Option<PairingSecret>,
        client_secret: Option<[u8; PAIRING_SECRET_LEN]>,
    ) -> (
        Result<ClientHello, SessionError>,
        Result<HostHello, SessionError>,
        PairingStore,
    ) {
        let host_id = Identity::generate().unwrap();
        let host = HostEndpoint::bind(&host_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = host.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let store = Mutex::new(store);
            let conn = host.accept().await.unwrap().unwrap();
            let mut ctl = conn.accept_control().await.unwrap();
            let r = host_handshake(
                &mut ctl,
                conn.peer_fingerprint(),
                &settings(),
                &store,
                pending,
            )
            .await
            .map(|(hello, _)| hello);
            // Keep the connection open until the client is done reading.
            conn.closed().await;
            (r, store.into_inner())
        });
        let client = ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = client.connect(addr, host_id.fingerprint()).await.unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        let c = client_handshake(
            &mut ctl,
            hello(),
            client_secret.map(|s| (s, "Tablet".into())),
            false,
        )
        .await;
        conn.close("test done");
        let (h, store) = server.await.unwrap();
        (h, c, store)
    }

    #[tokio::test]
    async fn pairing_then_hello_succeeds_and_negotiates() {
        let secret = PairingSecret::random();
        let (h, c, store) = run(PairingStore::in_memory(), Some(secret), Some(secret.0)).await;
        assert_eq!(h.unwrap().device_name, "Tablet");
        let hh = c.unwrap();
        assert_eq!(hh.codec, Some(VideoCodec::H264));
        assert_eq!(
            hh.caps.pen,
            PenFeatures {
                pressure: true,
                eraser: true,
                ..Default::default()
            }
        );
        assert_eq!(store.devices().len(), 1);
    }

    #[tokio::test]
    async fn wrong_secret_is_rejected_and_nothing_is_stored() {
        let (h, c, store) = run(
            PairingStore::in_memory(),
            Some(PairingSecret::random()),
            Some([0; 16]),
        )
        .await;
        assert!(matches!(
            h,
            Err(SessionError::Rejected(RejectReason::BadPairingSecret))
        ));
        assert!(matches!(
            c,
            Err(SessionError::Rejected(RejectReason::BadPairingSecret))
        ));
        assert_eq!(store.devices(), &[]);
    }

    #[tokio::test]
    async fn pairing_closed_rejects_any_secret() {
        let (_, c, _) = run(PairingStore::in_memory(), None, Some([0; 16])).await;
        assert!(matches!(
            c,
            Err(SessionError::Rejected(RejectReason::BadPairingSecret))
        ));
    }

    /// A tablet that paired and then says nothing must not keep the
    /// paired-device list locked: the host reads and writes it only
    /// between messages.
    #[tokio::test]
    async fn the_store_is_not_locked_while_waiting_for_the_peer() {
        let host_id = Identity::generate().unwrap();
        let host = HostEndpoint::bind(&host_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = host.local_addr().unwrap();
        let secret = PairingSecret::random();
        let store = std::sync::Arc::new(Mutex::new(PairingStore::in_memory()));
        let server = tokio::spawn({
            let store = store.clone();
            async move {
                let conn = host.accept().await.unwrap().unwrap();
                let mut ctl = conn.accept_control().await.unwrap();
                host_authenticate(
                    &mut ctl,
                    conn.peer_fingerprint(),
                    "PC",
                    &store,
                    Some(secret),
                )
                .await
                .map(|(hello, _)| hello)
            }
        });
        let client = ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = tokio::time::timeout(TIMEOUT, client.connect(addr, host_id.fingerprint()))
            .await
            .unwrap()
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        ctl.send(&ControlMessage::PairRequest {
            secret: secret.0,
            device_name: "Tablet".into(),
        })
        .await
        .unwrap();
        let accepted = tokio::time::timeout(TIMEOUT, ctl.recv()).await.unwrap();
        assert_eq!(
            accepted.unwrap(),
            ControlMessage::PairAccepted {
                host_name: "PC".into()
            }
        );
        // The host now waits for a hello that doesn't come.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let paired = store
            .try_lock()
            .expect("the store is locked while the host waits for the tablet")
            .devices()
            .len();
        assert_eq!(paired, 1);
        assert!(!server.is_finished());
        conn.close("gone");
        let r = tokio::time::timeout(TIMEOUT, server)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(r, Err(SessionError::Transport(_))), "{r:?}");
    }

    /// A host that answers the client's hello with `host`, and the
    /// client's handshake against it (`take_over` as given), over real QUIC.
    async fn against<T>(
        take_over: bool,
        version: ProtocolVersion,
        host: impl AsyncFnOnce(&mut Control, ClientHello) -> T,
    ) -> (T, Result<HostHello, SessionError>) {
        let host_id = Identity::generate().unwrap();
        let endpoint = HostEndpoint::bind(&host_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let server = async {
            let conn = endpoint.accept().await.unwrap().unwrap();
            let mut ctl = conn.accept_control().await.unwrap();
            let ControlMessage::ClientHello(hello) = ctl.recv().await.unwrap() else {
                panic!("expected the client's hello");
            };
            let out = host(&mut ctl, hello).await;
            conn.closed().await;
            out
        };
        let tablet = async {
            let client = ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
            let conn = client.connect(addr, host_id.fingerprint()).await.unwrap();
            let mut ctl = conn.open_control().await.unwrap();
            let mut ours = hello();
            ours.version = version;
            let c = client_handshake(&mut ctl, ours, None, take_over).await;
            conn.close("test done");
            c
        };
        tokio::time::timeout(TIMEOUT, async { tokio::join!(server, tablet) })
            .await
            .unwrap()
    }

    /// The user asked for this connection: told that another tablet is in
    /// session, the client takes over and the handshake goes on.
    #[tokio::test]
    async fn a_client_the_user_asked_for_takes_over() {
        let (asked, c) = against(true, PROTOCOL_VERSION, async |ctl, hello| {
            let yes = host_ask_take_over(ctl, "Other tablet").await.unwrap();
            if yes {
                host_hello(ctl, &hello, &settings()).await.unwrap();
            }
            yes
        })
        .await;
        assert!(asked);
        assert_eq!(c.unwrap().host_name, "PC");
    }

    /// A connection the app made on its own declines and reports who is
    /// in session.
    #[tokio::test]
    async fn an_automatic_connection_reports_who_is_in_session() {
        let (asked, c) = against(false, PROTOCOL_VERSION, async |ctl, _| {
            host_ask_take_over(ctl, "Other tablet").await.unwrap()
        })
        .await;
        assert!(!asked);
        assert!(
            matches!(&c, Err(SessionError::InUse { by }) if by == "Other tablet"),
            "{c:?}"
        );
    }

    /// A 0.5 host never asks: a 0.6 client that would take over sends it
    /// nothing it doesn't know, and the session starts as before.
    #[tokio::test]
    async fn a_client_that_would_take_over_sends_an_older_host_nothing_new() {
        let (next, c) = against(true, PROTOCOL_VERSION, async |ctl, hello| {
            host_hello(ctl, &hello, &settings()).await.unwrap();
            ctl.recv().await
        })
        .await;
        c.unwrap();
        // The client closed after its handshake: no TakeOver came first.
        assert!(next.is_err(), "{next:?}");
    }

    /// A host of another major version: the client learns which.
    #[tokio::test]
    async fn an_incompatible_host_names_its_version() {
        let old = ProtocolVersion {
            major: PROTOCOL_VERSION.major + 1,
            minor: 0,
        };
        let ((), c) = against(false, old, async |ctl, hello| {
            assert!(!hello.version.is_compatible_with(PROTOCOL_VERSION));
            ctl.send(&ControlMessage::Reject(Reject {
                reason: RejectReason::IncompatibleVersion,
                host_version: PROTOCOL_VERSION,
            }))
            .await
            .unwrap();
            ctl.close_send().await;
        })
        .await;
        assert!(
            matches!(c, Err(SessionError::Incompatible { host }) if host == PROTOCOL_VERSION),
            "{c:?}"
        );
    }

    #[tokio::test]
    async fn unpaired_client_without_secret_is_rejected() {
        let (_, c, _) = run(PairingStore::in_memory(), None, None).await;
        assert!(matches!(
            c,
            Err(SessionError::Rejected(RejectReason::NotPaired))
        ));
    }
}
