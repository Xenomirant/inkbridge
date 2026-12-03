//! iPads on a USB cable, through `usbmuxd`.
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

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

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

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Stream = Box<dyn Io>;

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
        MuxAddress::Unix(path) => Ok(Box::new(
            tokio::net::UnixStream::connect(path)
                .await
                .map_err(MuxError::Unavailable)?,
        )),
        #[cfg(not(unix))]
        MuxAddress::Unix(path) => Err(MuxError::Unavailable(std::io::Error::other(format!(
            "no Unix sockets here ({})",
            path.display()
        )))),
        MuxAddress::Tcp(addr) => Ok(Box::new(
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
/// How often attached devices are looked at.
const POLL: Duration = Duration::from_secs(1);

/// Dials every iPad on USB whose Inkbridge app is waiting, for as long as
/// the host runs, and relays each connection to the host's TLS listener at
/// `local`. `port` is the app's port on the device ([`IPAD_PORT`]). Quiet
/// where usbmuxd doesn't exist.
pub fn keep_dialing(address: MuxAddress, port: u16, local: SocketAddr) {
    tokio::spawn(async move {
        // Live relays per device: a device is dialled again once its
        // session's connections are all closed.
        let mut live: HashMap<u64, Arc<AtomicUsize>> = HashMap::new();
        let mut said_unavailable = false;
        loop {
            tokio::time::sleep(POLL).await;
            let devices = match list_devices(&address).await {
                Ok(d) => d,
                Err(e) => {
                    if !said_unavailable {
                        tracing::debug!("iPads over USB: {e}");
                        said_unavailable = true;
                    }
                    continue;
                }
            };
            live.retain(|id, n| {
                devices.iter().any(|d| d.id == *id) && n.load(Ordering::Acquire) > 0
            });
            for device in devices {
                if live.contains_key(&device.id) {
                    continue;
                }
                match dial(&address, &device, port, local).await {
                    Ok(relays) => {
                        tracing::info!(serial = %device.serial, "iPad on USB: connecting over the cable");
                        live.insert(device.id, relays);
                    }
                    // The app isn't waiting for a USB session.
                    Err(MuxError::Refused) => {}
                    Err(e) => tracing::debug!(serial = %device.serial, "iPad on USB: {e}"),
                }
            }
        }
    });
}

/// Opens a session's connections to the device and relays them; returns
/// the count of relays still running.
async fn dial(
    address: &MuxAddress,
    device: &Device,
    port: u16,
    local: SocketAddr,
) -> Result<Arc<AtomicUsize>, MuxError> {
    let mut pairs = Vec::with_capacity(CHANNELS);
    for _ in 0..CHANNELS {
        let to_device = connect(address, device.id, port).await?;
        let to_host = tokio::net::TcpStream::connect(local).await?;
        to_host.set_nodelay(true)?;
        pairs.push((to_device, to_host));
    }
    let live = Arc::new(AtomicUsize::new(pairs.len()));
    for (mut to_device, mut to_host) in pairs {
        let live = live.clone();
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut to_device, &mut to_host).await;
            live.fetch_sub(1, Ordering::AcqRel);
        });
    }
    Ok(live)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A stand-in for usbmuxd on a Unix socket: lists one USB device (id 7)
    /// and one over Wi-Fi, and connects port `p` to `127.0.0.1:p`.
    #[cfg(unix)]
    pub(crate) fn fake_usbmuxd(path: &std::path::Path) -> MuxAddress {
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut socket: Stream = Box::new(socket);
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
