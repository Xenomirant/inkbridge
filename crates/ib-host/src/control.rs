//! The running host's local control endpoint (ADR-0016).
//!
//! Whoever runs the host (the app, a terminal, the background host) serves
//! it; binding it is the check that only one host runs for the user. The
//! command line, and agents through it, ask the running host for its
//! status, a pairing code, to forget a tablet, to take new settings or to
//! stop. One JSON request and one JSON reply per connection, each a line:
//!
//! ```text
//! → {"v":1,"cmd":"status"}
//! ← {"ok":true,"data":{"runner":"background","tablets":[…],…}}
//! ```
//!
//! The endpoint is the user's own: a Unix socket only they can open
//! (macOS, Linux), or a named pipe with the user's name that takes no
//! remote clients (Windows).

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::Runner;
use crate::service::ServiceHandle;

/// The protocol's version; a request of another version is refused.
pub const VERSION: u32 = 1;

/// The longest request line read.
const MAX_REQUEST: u64 = 64 * 1024;

/// How long a client may take to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the command line waits for the host's answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// What a client asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    /// [`StatusView`].
    Status,
    /// Opens pairing: [`PairView`].
    Pair,
    /// Closes pairing (the code stops working).
    ClosePairing,
    /// The paired tablets: a list of [`PairedView`].
    Paired,
    /// Unpairs tablet `which`: its number in [`Request::Paired`] (from 1),
    /// its fingerprint, or `all`.
    Forget { which: String },
    /// Dials the tablet that shows this code because it can't reach the
    /// computer (ADR-0017); its session or pairing then goes on as usual.
    /// Pairing must be open for a tablet not yet paired.
    TabletCode { code: String },
    /// Re-reads the settings and restarts the host with them.
    Reload,
    /// Stops the host.
    Stop,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    v: u32,
    #[serde(flatten)]
    request: Request,
}

/// The host's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}

impl Reply {
    pub fn done() -> Self {
        Self {
            ok: true,
            error: None,
            data: Value::Null,
        }
    }

    pub fn with(data: impl Serialize) -> Self {
        match serde_json::to_value(data) {
            Ok(data) => Self {
                ok: true,
                error: None,
                data,
            },
            Err(e) => Self::failed(e),
        }
    }

    pub fn failed(error: impl std::fmt::Display) -> Self {
        Self {
            ok: false,
            error: Some(error.to_string()),
            data: Value::Null,
        }
    }

    /// The data as `T`, or the host's error.
    pub fn into_data<T: serde::de::DeserializeOwned>(self) -> anyhow::Result<T> {
        if !self.ok {
            anyhow::bail!("{}", self.error.unwrap_or_else(|| "failed".into()));
        }
        Ok(serde_json::from_value(self.data)?)
    }
}

/// The running host, for [`Request::Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusView {
    /// The host's version.
    pub version: String,
    /// `app`, `terminal` or `background`.
    pub runner: String,
    pub pid: u32,
    /// This computer's name as tablets show it.
    pub computer: String,
    /// The port tablets connect to.
    pub port: u16,
    /// Where the identity, pairings, settings and log are.
    pub config_dir: String,
    pub pairing_open: bool,
    /// How many tablets are paired.
    pub paired: usize,
    /// The tablets in session.
    pub tablets: Vec<TabletView>,
    /// What keeps the host from working fully, with fixes.
    pub problems: Vec<ProblemView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabletView {
    pub name: String,
    pub fingerprint: String,
    /// `usb` or `wifi`.
    pub link: String,
    /// `quic` or `tcp`.
    pub transport: String,
    /// The display it shows, by name; absent while it shows the one it
    /// started on (the main display).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// Whether its keyboard reaches this computer.
    #[serde(default)]
    pub keyboard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProblemView {
    /// E.g. `ScreenRecording`, `SoftwareEncoder`.
    pub kind: String,
    pub summary: String,
    pub fix: String,
}

/// An open pairing code, for [`Request::Pair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairView {
    /// What the QR code shows; the tablet app also takes it pasted.
    pub code: String,
    /// How long it works, once.
    pub expires_in_s: u64,
    /// Whether the firewall blocks tablets from connecting to this host
    /// (unknown where it can't be read): a tablet that can't connect then
    /// shows a code to type here (ADR-0017).
    #[serde(default)]
    pub incoming_blocked: Option<bool>,
}

/// A paired tablet, for [`Request::Paired`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedView {
    /// Its number for [`Request::Forget`], from 1.
    pub number: usize,
    pub name: String,
    pub fingerprint: String,
    /// Unix seconds of its last connection or pairing.
    pub last_used: u64,
}

/// How a runner is named in [`StatusView::runner`].
pub fn runner_name(runner: Runner) -> &'static str {
    match runner {
        Runner::App => "app",
        Runner::Cli => "terminal",
        Runner::Background => "background",
    }
}

/// The view of `status` for [`Request::Status`].
pub fn status_view(
    status: &crate::HostStatus,
    runner: Runner,
    computer: &str,
    port: u16,
    config_dir: &std::path::Path,
    paired: usize,
) -> StatusView {
    StatusView {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        runner: runner_name(runner).to_owned(),
        pid: std::process::id(),
        computer: computer.to_owned(),
        port,
        config_dir: config_dir.display().to_string(),
        pairing_open: status.pairing_open,
        paired,
        tablets: status
            .tablets
            .iter()
            .map(|t| TabletView {
                name: t.name.clone(),
                fingerprint: t.fingerprint.to_hex(),
                link: if t.usb { "usb" } else { "wifi" }.to_owned(),
                transport: if t.tcp { "tcp" } else { "quic" }.to_owned(),
                display: t.display.clone(),
                keyboard: t.keyboard,
            })
            .collect(),
        problems: status
            .problems
            .iter()
            .map(|p| ProblemView {
                kind: format!("{:?}", p.kind),
                summary: p.summary.clone(),
                fix: p.fix.clone(),
            })
            .collect(),
    }
}

/// The paired tablets, numbered.
pub fn paired_views(devices: &[ib_session::PairedDevice]) -> Vec<PairedView> {
    devices
        .iter()
        .enumerate()
        .map(|(i, d)| PairedView {
            number: i + 1,
            name: d.name.clone(),
            fingerprint: d.fingerprint.to_hex(),
            last_used: d.last_used,
        })
        .collect()
}

/// The tablets `which` names among `devices`: a number from 1, a
/// fingerprint, or `all`.
pub fn which_tablets(
    devices: &[ib_session::PairedDevice],
    which: &str,
) -> Result<Vec<ib_session::PairedDevice>, String> {
    if which == "all" {
        return Ok(devices.to_vec());
    }
    let found = which
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| devices.get(i))
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.fingerprint.to_hex().eq_ignore_ascii_case(which))
        });
    found
        .cloned()
        .map(|d| vec![d])
        .ok_or_else(|| format!("no paired tablet {which}; see --list-paired"))
}

/// Answers the requests any runner answers the same way, given its running
/// `service`; `None` for [`Request::Reload`] and [`Request::Stop`], which
/// the runner handles itself.
pub async fn answer(service: &ServiceHandle, runner: Runner, request: &Request) -> Option<Reply> {
    let host = service.host();
    Some(match request {
        Request::Status => {
            let status = host.status().borrow().clone();
            let port = host.local_addr().map_or(0, |a| a.port());
            Reply::with(status_view(
                &status,
                runner,
                service.name(),
                port,
                service.config_dir(),
                host.paired_count().await,
            ))
        }
        Request::Pair => match host.open_pairing().await {
            Ok(offer) => Reply::with(PairView {
                code: offer.to_uri(),
                expires_in_s: crate::server::PAIRING_VALID.as_secs(),
                incoming_blocked: crate::firewall::incoming_blocked_now().await,
            }),
            Err(e) => Reply::failed(format!("{e:#}")),
        },
        Request::ClosePairing => {
            host.close_pairing().await;
            Reply::done()
        }
        Request::Paired => Reply::with(paired_views(&host.paired_devices().await)),
        Request::TabletCode { code } => match host.dial_tablet_code(code).await {
            Ok(()) => Reply::done(),
            Err(e) => Reply::failed(format!("{e:#}")),
        },
        Request::Forget { which } => match which_tablets(&host.paired_devices().await, which) {
            Ok(devices) => {
                for d in &devices {
                    if let Err(e) = host.forget(d.fingerprint).await {
                        return Some(Reply::failed(format!("{e:#}")));
                    }
                }
                Reply::with(devices.iter().map(|d| d.name.clone()).collect::<Vec<_>>())
            }
            Err(e) => Reply::failed(e),
        },
        Request::Reload | Request::Stop => return None,
    })
}

/// Where the user's host listens for control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    #[cfg(unix)]
    path: std::path::PathBuf,
    #[cfg(windows)]
    name: String,
}

impl Endpoint {
    /// The user's endpoint.
    pub fn for_user() -> Self {
        #[cfg(unix)]
        {
            // Linux: the session's runtime folder, which only the user can
            // open and which goes away when they log out.
            let dir = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|_| cfg!(target_os = "linux"))
                .map_or_else(crate::storage::config_dir, std::path::PathBuf::from);
            Self {
                path: dir.join("inkbridge.sock"),
            }
        }
        #[cfg(windows)]
        {
            let user = std::env::var("USERNAME").unwrap_or_default();
            Self::named(&format!("user-{}", pipe_safe(&user)))
        }
    }

    /// An endpoint of its own for `tag` (tests, and a second host for
    /// development).
    pub fn named(tag: &str) -> Self {
        #[cfg(unix)]
        {
            Self {
                path: std::env::temp_dir().join(format!("inkbridge-{}.sock", pipe_safe(tag))),
            }
        }
        #[cfg(windows)]
        {
            Self {
                name: format!(r"\\.\pipe\inkbridge-control-{}", pipe_safe(tag)),
            }
        }
    }

    /// For messages: the socket's path or the pipe's name.
    pub fn describe(&self) -> String {
        #[cfg(unix)]
        {
            self.path.display().to_string()
        }
        #[cfg(windows)]
        {
            self.name.clone()
        }
    }
}

/// `s` with only letters, digits, `-` and `_`.
fn pipe_safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A request that arrived, to answer with [`Incoming::answer`].
#[derive(Debug)]
pub struct Incoming {
    pub request: Request,
    reply: oneshot::Sender<Reply>,
}

impl Incoming {
    pub fn answer(self, reply: Reply) {
        let _ = self.reply.send(reply);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// Another host serves the endpoint: a host already runs.
    #[error("Inkbridge is already running")]
    AlreadyRunning,
    #[error("the control endpoint: {0}")]
    Io(#[from] std::io::Error),
}

/// Serves an endpoint: requests arrive through [`Server::next`]. Stops
/// serving when dropped.
#[derive(Debug)]
pub struct Server {
    requests: mpsc::Receiver<Incoming>,
    task: tokio::task::JoinHandle<()>,
    #[cfg(unix)]
    path: std::path::PathBuf,
}

impl Server {
    /// The next request; `None` once the endpoint fails.
    pub async fn next(&mut self) -> Option<Incoming> {
        self.requests.recv().await
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Starts serving `endpoint`, unless a host already does. Call inside a
/// Tokio runtime.
#[cfg_attr(
    windows,
    allow(clippy::unused_async, reason = "Unix checks a socket left behind")
)]
pub async fn serve(endpoint: &Endpoint) -> Result<Server, ServeError> {
    let (tx, requests) = mpsc::channel(8);
    #[cfg(unix)]
    {
        let listener = bind_unix(&endpoint.path).await?;
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        tokio::spawn(handle(stream, tx.clone()));
                    }
                    Err(e) => {
                        tracing::warn!("control endpoint: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
        Ok(Server {
            requests,
            task,
            path: endpoint.path.clone(),
        })
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ServerOptions;
        let name = endpoint.name.clone();
        let mut pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)
            .map_err(|e| {
                // Another process has the first instance.
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    ServeError::AlreadyRunning
                } else {
                    ServeError::Io(e)
                }
            })?;
        let task = tokio::spawn(async move {
            loop {
                if let Err(e) = pipe.connect().await {
                    tracing::warn!("control endpoint: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                // The next instance before handing this one over, so a
                // client never finds no pipe.
                // Never give up here: a host without its endpoint looks
                // stopped, and the next one to start would take its extra
                // screen for a leftover. The client waits meanwhile.
                let mut wait = Duration::from_millis(50);
                let next = loop {
                    match ServerOptions::new()
                        .reject_remote_clients(true)
                        .create(&name)
                    {
                        Ok(next) => break next,
                        Err(e) => {
                            if wait == Duration::from_millis(50) {
                                tracing::warn!("control endpoint: {e}; trying again");
                            }
                            tokio::time::sleep(wait).await;
                            wait = (wait * 2).min(Duration::from_secs(1));
                        }
                    }
                };
                let connected = std::mem::replace(&mut pipe, next);
                tokio::spawn(handle(connected, tx.clone()));
            }
        });
        Ok(Server { requests, task })
    }
}

/// Binds the socket at `path`, unless a host answers there; a socket left
/// by a host that ended without removing it is replaced.
#[cfg(unix)]
async fn bind_unix(path: &std::path::Path) -> Result<tokio::net::UnixListener, ServeError> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let listener = match tokio::net::UnixListener::bind(path) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if tokio::net::UnixStream::connect(path).await.is_ok() {
                return Err(ServeError::AlreadyRunning);
            }
            std::fs::remove_file(path)?;
            tokio::net::UnixListener::bind(path)?
        }
        Err(e) => return Err(e.into()),
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Reads one request from `stream`, passes it on and writes the answer.
async fn handle(stream: impl AsyncRead + AsyncWrite + Send + 'static, tx: mpsc::Sender<Incoming>) {
    let (read, mut write) = tokio::io::split(stream);
    let mut line = String::new();
    let mut reader = BufReader::new(read.take(MAX_REQUEST));
    let reply = match tokio::time::timeout(READ_TIMEOUT, reader.read_line(&mut line)).await {
        Ok(Ok(_)) => match parse_request(&line) {
            Ok(request) => {
                let (reply_tx, reply_rx) = oneshot::channel();
                let sent = tx
                    .send(Incoming {
                        request,
                        reply: reply_tx,
                    })
                    .await;
                match sent {
                    Ok(()) => reply_rx
                        .await
                        .unwrap_or_else(|_| Reply::failed("the host stopped")),
                    Err(_) => Reply::failed("the host is stopping"),
                }
            }
            Err(e) => Reply::failed(e),
        },
        Ok(Err(e)) => Reply::failed(e),
        Err(_) => return,
    };
    if let Ok(mut text) = serde_json::to_string(&reply) {
        text.push('\n');
        let _ = write.write_all(text.as_bytes()).await;
        let _ = write.shutdown().await;
    }
}

fn parse_request(line: &str) -> Result<Request, String> {
    let value: Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {e}"))?;
    match value.get("v").and_then(Value::as_u64) {
        Some(v) if v == u64::from(VERSION) => {}
        Some(v) => {
            return Err(format!(
                "control protocol version {v} isn't supported; this host speaks {VERSION}"
            ));
        }
        None => return Err("the request has no version (\"v\")".into()),
    }
    let envelope: Envelope =
        serde_json::from_value(value).map_err(|e| format!("not a request: {e}"))?;
    Ok(envelope.request)
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("Inkbridge isn't running")]
    NotRunning,
    #[error("no answer from Inkbridge in time")]
    Timeout,
    #[error("talking to Inkbridge: {0}")]
    Io(#[from] std::io::Error),
    #[error("Inkbridge's answer isn't understood: {0}")]
    Garbled(String),
}

/// Sends `request` to the host serving `endpoint` and waits for its reply.
pub async fn send(endpoint: &Endpoint, request: Request) -> Result<Reply, SendError> {
    tokio::time::timeout(REPLY_TIMEOUT, send_now(endpoint, request))
        .await
        .map_err(|_| SendError::Timeout)?
}

async fn send_now(endpoint: &Endpoint, request: Request) -> Result<Reply, SendError> {
    let text = serde_json::to_string(&Envelope {
        v: VERSION,
        request,
    })
    .map_err(|e| SendError::Garbled(e.to_string()))?;
    #[cfg(unix)]
    let stream = tokio::net::UnixStream::connect(&endpoint.path)
        .await
        .map_err(not_running)?;
    #[cfg(windows)]
    let stream = open_pipe(&endpoint.name).await?;
    exchange(stream, &text).await
}

#[cfg(unix)]
fn not_running(e: std::io::Error) -> SendError {
    match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            SendError::NotRunning
        }
        _ => SendError::Io(e),
    }
}

/// Opens the pipe; while every instance is busy, waits for one.
#[cfg(windows)]
async fn open_pipe(
    name: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, SendError> {
    use tokio::net::windows::named_pipe::ClientOptions;
    /// `ERROR_PIPE_BUSY`.
    const PIPE_BUSY: i32 = 231;
    for _ in 0..50 {
        match ClientOptions::new().open(name) {
            Ok(client) => return Ok(client),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(SendError::NotRunning);
            }
            Err(e) if e.raw_os_error() == Some(PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(SendError::Timeout)
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Send,
    request: &str,
) -> Result<Reply, SendError> {
    let (read, mut write) = tokio::io::split(stream);
    write.write_all(request.as_bytes()).await?;
    write.write_all(b"\n").await?;
    write.flush().await?;
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await?;
    serde_json::from_str(&line).map_err(|e| SendError::Garbled(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(tag: &str) -> Endpoint {
        Endpoint::named(&format!("test-{tag}-{}", std::process::id()))
    }

    /// Answers every request on `server` with its own debug text.
    fn echo(mut server: Server) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(incoming) = server.next().await {
                let text = format!("{:?}", incoming.request);
                incoming.answer(Reply::with(text));
            }
        })
    }

    #[tokio::test]
    async fn a_request_reaches_the_host_and_its_answer_comes_back() {
        let at = endpoint("echo");
        let server = serve(&at).await.unwrap();
        let task = echo(server);
        let reply = send(&at, Request::Status).await.unwrap();
        assert_eq!(reply.into_data::<String>().unwrap(), "Status");
        let reply = send(
            &at,
            Request::Forget {
                which: "all".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            reply.into_data::<String>().unwrap(),
            r#"Forget { which: "all" }"#
        );
        task.abort();
    }

    /// Serving is the single-instance check: a second host finds the first.
    #[tokio::test]
    async fn only_one_host_serves_an_endpoint() {
        let at = endpoint("one");
        let first = serve(&at).await.unwrap();
        assert!(matches!(serve(&at).await, Err(ServeError::AlreadyRunning)));
        drop(first);
        // Once the first is gone, the endpoint is free again.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let again = serve(&at).await.unwrap();
        drop(again);
    }

    #[tokio::test]
    async fn without_a_host_the_client_says_it_isnt_running() {
        let at = endpoint("none");
        assert!(matches!(
            send(&at, Request::Status).await,
            Err(SendError::NotRunning)
        ));
    }

    /// A host that ended without removing its socket doesn't block the next.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_socket_left_behind_is_replaced() {
        let at = endpoint("stale");
        let _ = std::fs::remove_file(&at.path);
        drop(std::os::unix::net::UnixListener::bind(&at.path).unwrap());
        assert!(at.path.exists());
        let server = serve(&at).await.unwrap();
        let task = echo(server);
        assert!(send(&at, Request::Status).await.unwrap().ok);
        task.abort();
    }

    #[test]
    fn requests_are_versioned_json() {
        assert_eq!(
            parse_request(r#"{"v":1,"cmd":"forget","which":"2"}"#),
            Ok(Request::Forget { which: "2".into() })
        );
        assert_eq!(
            parse_request(r#"{"v":1,"cmd":"close-pairing"}"#),
            Ok(Request::ClosePairing)
        );
        assert!(parse_request(r#"{"cmd":"status"}"#).is_err());
        assert!(
            parse_request(r#"{"v":2,"cmd":"status"}"#)
                .unwrap_err()
                .contains("version 2")
        );
        assert!(parse_request(r#"{"v":1,"cmd":"format-disk"}"#).is_err());
        assert!(parse_request("status").is_err());
        let wire = serde_json::to_string(&Envelope {
            v: VERSION,
            request: Request::Pair,
        })
        .unwrap();
        assert_eq!(wire, r#"{"v":1,"cmd":"pair"}"#);
    }

    #[tokio::test]
    async fn a_bad_request_gets_an_error_reply() {
        let at = endpoint("bad");
        let server = serve(&at).await.unwrap();
        let task = echo(server);
        #[cfg(unix)]
        let stream = tokio::net::UnixStream::connect(&at.path).await.unwrap();
        #[cfg(windows)]
        let stream = open_pipe(&at.name).await.unwrap();
        let reply = exchange(stream, "hello").await.unwrap();
        assert!(!reply.ok);
        assert!(reply.error.unwrap().contains("not JSON"));
        task.abort();
    }

    fn device(name: &str, byte: u8) -> ib_session::PairedDevice {
        ib_session::PairedDevice {
            fingerprint: ib_transport::Fingerprint([byte; 32]),
            name: name.into(),
            last_used: 0,
        }
    }

    #[test]
    fn a_tablet_is_named_by_number_fingerprint_or_all() {
        let devices = [device("Pad", 1), device("iPad", 0xab)];
        let names = |w: &str| {
            which_tablets(&devices, w).map(|d| d.into_iter().map(|d| d.name).collect::<Vec<_>>())
        };
        assert_eq!(names("2").unwrap(), ["iPad"]);
        assert_eq!(names(&"AB".repeat(32)).unwrap(), ["iPad"]);
        assert_eq!(names("all").unwrap(), ["Pad", "iPad"]);
        assert!(names("3").is_err());
        assert!(names("0").is_err());
        assert_eq!(paired_views(&devices)[1].number, 2);
    }

    #[test]
    fn the_status_names_the_runner_and_the_links() {
        let status = crate::HostStatus {
            tablets: vec![crate::TabletStatus {
                name: "Pad".into(),
                fingerprint: ib_transport::Fingerprint([1; 32]),
                usb: true,
                tcp: false,
                display: None,
                keyboard: false,
            }],
            pairing_open: false,
            problems: vec![],
        };
        let view = status_view(
            &status,
            Runner::Background,
            "pc",
            47_000,
            std::path::Path::new("/x"),
            1,
        );
        assert_eq!(view.runner, "background");
        assert_eq!(view.tablets[0].link, "usb");
        assert_eq!(view.tablets[0].transport, "quic");
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["tablets"][0]["name"], "Pad");
    }
}
