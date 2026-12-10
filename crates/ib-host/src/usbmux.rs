//! The `usbmuxd` protocol (iPads on a USB cable); the link that uses it is
//! [`crate::links::UsbmuxLink`].
//!
//! `usbmuxd` is the system service that carries connections to iPhones and
//! iPads over USB: built into macOS, part of Apple's free "Apple Devices"
//! app on Windows, and the `usbmuxd` package on Linux. It lets the
//! computer open a TCP connection to a port on the device, never the other
//! way round. So while the Inkbridge app on the iPad waits for a USB
//! session it listens on [`IPAD_PORT`], and this host dials it: three
//! connections (control, video, pen), each relayed into the host's own TLS
//! listener on `127.0.0.1`. The session is then an ordinary TCP-fallback
//! session from loopback, which the host already counts as USB.
//!
//! Protocol: a 16-byte little-endian header (length, version 1, message
//! type 8 = property list, tag) and an XML property list. `ListDevices`
//! lists the devices; `Connect` with a device id and a port (in network
//! byte order) turns the socket into a raw stream to that port.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use plist::{Dictionary, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The port the iPad app listens on for USB sessions.
pub const IPAD_PORT: u16 = 27840;

/// Where `usbmuxd` listens. `USBMUXD_SOCKET_ADDRESS` overrides it, as for
/// libimobiledevice: `UNIX:/path` or `host:port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxAddress {
    Unix(std::path::PathBuf),
    Tcp(SocketAddr),
}

impl MuxAddress {
    pub fn system() -> Self {
        if let Ok(custom) = std::env::var("USBMUXD_SOCKET_ADDRESS") {
            if let Some(path) = custom.strip_prefix("UNIX:") {
                return Self::Unix(path.into());
            }
            if let Ok(addr) = custom.parse() {
                return Self::Tcp(addr);
            }
        }
        if cfg!(windows) {
            Self::Tcp(SocketAddr::from(([127, 0, 0, 1], 27015)))
        } else {
            Self::Unix("/var/run/usbmuxd".into())
        }
    }
}

/// A connection to `usbmuxd`: its messages, then, after `Connect`, the
/// raw stream to the device. Concrete, so a relay splits it into owned
/// halves without a lock ([`Stream::relay`]).
enum Stream {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    Tcp(tokio::net::TcpStream),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MuxError {
    #[error("usbmuxd isn't running or reachable: {0}")]
    Unavailable(std::io::Error),
    #[error("usbmuxd connection: {0}")]
    Io(#[from] std::io::Error),
    #[error("usbmuxd sent something unexpected: {0}")]
    Protocol(String),
    /// The device refused the connection: nothing listens on the port.
    #[error("the device refused the connection")]
    Refused,
}

async fn open(address: &MuxAddress) -> Result<Stream, MuxError> {
    match address {
        #[cfg(unix)]
        MuxAddress::Unix(path) => Ok(Stream::Unix(
            tokio::net::UnixStream::connect(path)
                .await
                .map_err(MuxError::Unavailable)?,
        )),
        #[cfg(not(unix))]
        MuxAddress::Unix(path) => Err(MuxError::Unavailable(std::io::Error::other(format!(
            "no Unix sockets here ({})",
            path.display()
        )))),
        MuxAddress::Tcp(addr) => Ok(Stream::Tcp(
            tokio::net::TcpStream::connect(addr)
                .await
                .map_err(MuxError::Unavailable)?,
        )),
    }
}

const HEADER: usize = 16;
const VERSION_PLIST: u32 = 1;
const MESSAGE_PLIST: u32 = 8;
/// Replies larger than this are not from usbmuxd.
const MAX_REPLY: usize = 1 << 20;

/// One request in usbmuxd's framing.
fn frame(tag: u32, mut message: Dictionary) -> Result<Vec<u8>, MuxError> {
    message.insert("ClientVersionString".into(), "inkbridge".into());
    message.insert("ProgName".into(), "inkbridge".into());
    let mut body = Vec::new();
    Value::Dictionary(message)
        .to_writer_xml(&mut body)
        .map_err(|e| MuxError::Protocol(e.to_string()))?;
    let len =
        u32::try_from(HEADER + body.len()).map_err(|_| MuxError::Protocol("too long".into()))?;
    let mut out = Vec::with_capacity(HEADER + body.len());
    for word in [len, VERSION_PLIST, MESSAGE_PLIST, tag] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&body);
    Ok(out)
}

async fn read_reply(stream: &mut Stream) -> Result<Dictionary, MuxError> {
    let mut header = [0u8; HEADER];
    stream.read_exact(&mut header).await?;
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(HEADER..=MAX_REPLY).contains(&len) {
        return Err(MuxError::Protocol(format!("reply of {len} bytes")));
    }
    let mut body = vec![0u8; len - HEADER];
    stream.read_exact(&mut body).await?;
    Value::from_reader(std::io::Cursor::new(body))
        .map_err(|e| MuxError::Protocol(e.to_string()))?
        .into_dictionary()
        .ok_or_else(|| MuxError::Protocol("reply is not a dictionary".into()))
}

async fn request(stream: &mut Stream, message: Dictionary) -> Result<Dictionary, MuxError> {
    stream.write_all(&frame(1, message)?).await?;
    stream.flush().await?;
    read_reply(stream).await
}

fn message(kind: &str) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("MessageType".into(), kind.into());
    d
}

/// An Apple device on the USB cable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: u64,
    pub serial: String,
}

/// The devices attached over USB (not over Wi-Fi sync).
fn usb_devices(reply: &Dictionary) -> Vec<Device> {
    let Some(list) = reply.get("DeviceList").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(Value::as_dictionary)
        .filter_map(|d| {
            let props = d.get("Properties")?.as_dictionary()?;
            if props.get("ConnectionType")?.as_string()? != "USB" {
                return None;
            }
            Some(Device {
                id: props
                    .get("DeviceID")
                    .or_else(|| d.get("DeviceID"))?
                    .as_unsigned_integer()?,
                serial: props
                    .get("SerialNumber")
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_owned(),
            })
        })
        .collect()
}

pub async fn list_devices(address: &MuxAddress) -> Result<Vec<Device>, MuxError> {
    let mut stream = open(address).await?;
    let reply = request(&mut stream, message("ListDevices")).await?;
    Ok(usb_devices(&reply))
}

/// A raw stream to `port` on the device.
async fn connect(address: &MuxAddress, device: u64, port: u16) -> Result<Stream, MuxError> {
    let mut stream = open(address).await?;
    let mut m = message("Connect");
    m.insert("DeviceID".into(), Value::from(device));
    // The port goes in network byte order.
    m.insert(
        "PortNumber".into(),
        Value::from(u64::from(port.swap_bytes())),
    );
    let reply = request(&mut stream, m).await?;
    match reply.get("Number").and_then(Value::as_unsigned_integer) {
        Some(0) => Ok(stream),
        Some(3) => Err(MuxError::Refused),
        other => Err(MuxError::Protocol(format!("Connect answered {other:?}"))),
    }
}

/// The connections a session needs: control, video, pen.
const CHANNELS: usize = 3;

/// Opens a session's connections to the device and relays them; returns
/// the count of relays still running.
pub(crate) async fn dial(
    address: &MuxAddress,
    device: &Device,
    port: u16,
    local: SocketAddr,
) -> Result<Relays, MuxError> {
    let mut pairs = Vec::with_capacity(CHANNELS);
    let mut from = Vec::with_capacity(CHANNELS);
    for _ in 0..CHANNELS {
        let to_device = connect(address, device.id, port).await?;
        let to_host = tokio::net::TcpStream::connect(local).await?;
        to_host.set_nodelay(true)?;
        from.push(to_host.local_addr()?);
        pairs.push((to_device, to_host));
    }
    let live = Arc::new(AtomicUsize::new(pairs.len()));
    for (to_device, to_host) in pairs {
        let live = live.clone();
        tokio::spawn(async move {
            to_device.relay(to_host).await;
            live.fetch_sub(1, Ordering::AcqRel);
        });
    }
    Ok(Relays { live, from })
}

impl Stream {
    /// Relays the device's stream to and from `host` until the host's side
    /// closes. The host always closes in the end (a session ends, a
    /// handshake times out), including once the device has closed; a
    /// suspended iPad may never close its side. Each side splits into owned
    /// halves: no lock on the way of the video.
    async fn relay(self, host: tokio::net::TcpStream) {
        let (from_host, to_host) = host.into_split();
        match self {
            #[cfg(unix)]
            Self::Unix(device) => {
                let (from_device, to_device) = device.into_split();
                relay(from_device, to_device, from_host, to_host).await;
            }
            Self::Tcp(device) => {
                let (from_device, to_device) = device.into_split();
                relay(from_device, to_device, from_host, to_host).await;
            }
        }
    }
}

/// See [`Stream::relay`]: copies both ways, done once the host's side is.
async fn relay(
    mut from_device: impl AsyncRead + Unpin,
    mut to_device: impl AsyncWrite + Unpin,
    mut from_host: impl AsyncRead + Unpin,
    mut to_host: impl AsyncWrite + Unpin,
) {
    let down = async {
        let _ = tokio::io::copy(&mut from_host, &mut to_device).await;
        let _ = to_device.shutdown().await;
    };
    let up = async {
        let _ = tokio::io::copy(&mut from_device, &mut to_host).await;
        let _ = to_host.shutdown().await;
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = down => {}
        () = up => {}
    }
}

/// The relays of one dial.
#[derive(Debug)]
pub(crate) struct Relays {
    /// How many are still open.
    pub live: Arc<AtomicUsize>,
    /// Where each comes from, as the host's listener sees it: the host
    /// says by this address why a handshake failed.
    pub from: Vec<SocketAddr>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A stand-in for usbmuxd on a Unix socket: lists one USB device (id 7)
    /// and one over Wi-Fi, and connects port `p` to `127.0.0.1:p`. A socket
    /// file left at `path` by an earlier test run (a process that had the
    /// same id) is replaced.
    #[cfg(unix)]
    pub(crate) fn fake_usbmuxd(path: &std::path::Path) -> MuxAddress {
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut socket = Stream::Unix(socket);
                    let Ok(m) = read_reply(&mut socket).await else {
                        return;
                    };
                    let kind = m
                        .get("MessageType")
                        .and_then(Value::as_string)
                        .unwrap_or_default()
                        .to_owned();
                    let mut reply = Dictionary::new();
                    if kind == "ListDevices" {
                        let device = |id: u64, kind: &str| {
                            let mut props = Dictionary::new();
                            props.insert("ConnectionType".into(), kind.into());
                            props.insert("DeviceID".into(), Value::from(id));
                            props.insert("SerialNumber".into(), format!("SERIAL{id}").into());
                            let mut d = Dictionary::new();
                            d.insert("DeviceID".into(), Value::from(id));
                            d.insert("Properties".into(), Value::Dictionary(props));
                            Value::Dictionary(d)
                        };
                        reply.insert(
                            "DeviceList".into(),
                            Value::Array(vec![device(7, "USB"), device(8, "Network")]),
                        );
                        let _ = socket.write_all(&frame(1, reply).unwrap()).await;
                        return;
                    }
                    let port = m
                        .get("PortNumber")
                        .and_then(Value::as_unsigned_integer)
                        .and_then(|p| u16::try_from(p).ok())
                        .map(u16::swap_bytes);
                    let target = match port {
                        Some(p) => tokio::net::TcpStream::connect(("127.0.0.1", p)).await.ok(),
                        None => None,
                    };
                    reply.insert("MessageType".into(), "Result".into());
                    reply.insert(
                        "Number".into(),
                        Value::from(if target.is_some() { 0u64 } else { 3 }),
                    );
                    let _ = socket.write_all(&frame(1, reply).unwrap()).await;
                    if let Some(mut target) = target {
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut target).await;
                    }
                });
            }
        });
        MuxAddress::Unix(path.to_owned())
    }

    #[test]
    fn requests_are_framed_with_a_little_endian_header() {
        let bytes = frame(5, message("ListDevices")).unwrap();
        assert_eq!(
            u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize,
            bytes.len()
        );
        assert_eq!(&bytes[4..16], &[1, 0, 0, 0, 8, 0, 0, 0, 5, 0, 0, 0]);
        let text = String::from_utf8_lossy(&bytes[16..]);
        assert!(text.contains("<string>ListDevices</string>"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_devices_on_the_usb_cable_are_listed() {
        let dir = std::env::temp_dir().join(format!("ib-mux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let address = fake_usbmuxd(&dir.join("list.sock"));
        let devices = list_devices(&address).await.unwrap();
        assert_eq!(
            devices,
            [Device {
                id: 7,
                serial: "SERIAL7".into()
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The socket file of an earlier run doesn't keep the stand-in from
    /// starting: test directories are named by process id, which the OS
    /// hands out again.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_stand_in_replaces_a_stale_socket_file() {
        let dir = std::env::temp_dir().join(format!("ib-mux-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stale.sock");
        drop(std::os::unix::net::UnixListener::bind(&path));
        assert!(path.exists(), "a closed listener leaves its socket file");
        let address = fake_usbmuxd(&path);
        assert_eq!(list_devices(&address).await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_port_nobody_listens_on_is_refused() {
        let dir = std::env::temp_dir().join(format!("ib-mux-r-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let address = fake_usbmuxd(&dir.join("refuse.sock"));
        // Find a free port, then close it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(matches!(
            connect(&address, 7, port).await,
            Err(MuxError::Refused)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A suspended iPad keeps its side of the connections open. Once the
    /// host has closed its side, the relay is over: kept, it would count as
    /// a session in progress and the iPad would never be dialled again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_relay_ends_when_the_host_closes_its_side() {
        let dir = std::env::temp_dir().join(format!("ib-mux-end-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let address = fake_usbmuxd(&dir.join("end.sock"));
        let tablet = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tablet.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = tablet.accept().await {
                held.push(socket);
            }
        });
        let host = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = host.local_addr().unwrap();
        tokio::spawn(async move { while host.accept().await.is_ok() {} });
        let device = Device {
            id: 7,
            serial: "SERIAL7".into(),
        };
        let relays = dial(&address, &device, port, local).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while relays.live.load(Ordering::Acquire) > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the relays end with the host's side");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real usbmuxd answers (macOS has it built in). Lists what's
    /// plugged in and connects to each device's always-open lockdown port. Run: `cargo test -p ib-host --lib usbmuxd_lists -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "talks to the system's usbmuxd"]
    async fn usbmuxd_lists_the_attached_devices() {
        let address = MuxAddress::system();
        let devices = list_devices(&address).await.unwrap();
        println!("{devices:?}");
        // Every iOS device listens on 62078 (lockdownd): Connect works and
        // the port's byte order is right. Nothing listens on ours yet
        // unless the Inkbridge app waits for USB.
        for d in &devices {
            let lockdown = connect(&address, d.id, 62078).await.map(|_| ());
            let ours = connect(&address, d.id, IPAD_PORT).await.map(|_| ());
            println!("{}: 62078 {lockdown:?}, {IPAD_PORT} {ours:?}", d.serial);
            assert!(lockdown.is_ok());
        }
    }
}
