//! Length-prefixed messages on the reliable control stream.
//!
//! Frame: `u32` big-endian payload length, then a postcard-encoded
//! [`ControlMessage`]. Lengths above [`MAX_MESSAGE_LEN`] abort the stream
//! before any allocation.
//!
//! [`Control`] can be [`split`](Control::split) into independent halves so
//! one task can send while another receives.
//!
//! Receiving is cancel-safe: the bytes of a frame read so far stay in the
//! receiver, so a `recv` that loses a `select!` loses nothing.

use ib_protocol::{ControlMessage, MAX_MESSAGE_LEN, decode, encode};

use crate::TransportError;
use crate::stream::{RecvHalf, SendHalf};

/// The bidirectional control stream of a session.
#[derive(Debug)]
pub struct Control {
    tx: ControlSender,
    rx: ControlReceiver,
}

/// Sending half of the control stream.
#[derive(Debug)]
pub struct ControlSender {
    send: SendHalf,
}

/// Receiving half of the control stream.
#[derive(Debug)]
pub struct ControlReceiver {
    recv: RecvHalf,
    /// Bytes read from the stream: the first `filled` are the start of the
    /// next frame (or more), the rest is room for the next read.
    buf: Vec<u8>,
    filled: usize,
}

/// Room for each read at least: most control messages are far smaller, so
/// one read takes a whole frame.
const READ_CHUNK: usize = 4096;

/// A buffer grown past this for a large message is let go once empty.
const KEEP_BUF: usize = 64 * 1024;

impl Control {
    pub(crate) fn new(send: SendHalf, recv: RecvHalf) -> Self {
        Self {
            tx: ControlSender { send },
            rx: ControlReceiver {
                recv,
                buf: Vec::new(),
                filled: 0,
            },
        }
    }

    pub async fn send(&mut self, msg: &ControlMessage) -> Result<(), TransportError> {
        self.tx.send(msg).await
    }

    /// The next message. Cancel-safe, see [`ControlReceiver::recv`].
    pub async fn recv(&mut self) -> Result<ControlMessage, TransportError> {
        self.rx.recv().await
    }

    /// Writes `bytes` as they are, such as part of a frame (tests).
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub async fn send_raw(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        self.tx.send.write_all(bytes).await
    }

    /// Flushes and closes the sending half.
    pub async fn finish(mut self) -> Result<(), TransportError> {
        self.close_send().await;
        Ok(())
    }

    /// See [`ControlSender::close_send`].
    pub async fn close_send(&mut self) {
        self.tx.close_send().await;
    }

    /// Splits into independently usable halves.
    pub fn split(self) -> (ControlSender, ControlReceiver) {
        (self.tx, self.rx)
    }
}

impl ControlSender {
    pub async fn send(&mut self, msg: &ControlMessage) -> Result<(), TransportError> {
        let body = encode(msg)?;
        let len = u32::try_from(body.len()).map_err(|_| TransportError::TooLong(body.len()))?;
        // One write call per frame keeps header and body in the same packet.
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&body);
        self.send.write_all(&frame).await?;
        Ok(())
    }

    /// Finishes the sending half and waits until the peer has received
    /// everything (or gone away). Call before closing a connection right
    /// after a final message, such as a rejection, so it isn't lost.
    pub async fn close_send(&mut self) {
        self.send.finish().await;
    }
}

impl ControlReceiver {
    /// The next message.
    ///
    /// Cancel-safe: dropping the future before it is ready (another branch
    /// of a `select!` won) loses no data, the next call goes on with the
    /// same frame.
    pub async fn recv(&mut self) -> Result<ControlMessage, TransportError> {
        loop {
            if let Some(msg) = self.take()? {
                return Ok(msg);
            }
            let frame = self
                .body_len()
                .map_or(4, |len| 4 + len.min(MAX_MESSAGE_LEN));
            let room = self.filled + READ_CHUNK.max(frame.saturating_sub(self.filled));
            if self.buf.len() < room {
                self.buf.resize(room, 0);
            }
            // The only await. A read either returns what it took, which is
            // kept at once, or takes nothing: cancelling here loses nothing.
            let n = self.recv.read(&mut self.buf[self.filled..]).await?;
            self.filled += n;
        }
    }

    /// The body length in the header of the frame begun in the buffer, once
    /// the header is all there.
    fn body_len(&self) -> Option<usize> {
        self.buf[..self.filled]
            .first_chunk::<4>()
            .map(|head| u32::from_be_bytes(*head) as usize)
    }

    /// Takes the first message out of the bytes read, if they hold a whole
    /// frame.
    fn take(&mut self) -> Result<Option<ControlMessage>, TransportError> {
        let Some(len) = self.body_len() else {
            return Ok(None);
        };
        if len > MAX_MESSAGE_LEN {
            return Err(TransportError::TooLong(len));
        }
        let end = 4 + len;
        if self.filled < end {
            return Ok(None);
        }
        let msg = decode(&self.buf[4..end]);
        self.buf.copy_within(end..self.filled, 0);
        self.filled -= end;
        if self.filled == 0 && self.buf.len() > KEEP_BUF {
            self.buf = Vec::new();
        }
        Ok(Some(msg?))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ib_protocol::ControlMessage;

    use crate::{ClientEndpoint, Control, HostEndpoint, Identity};

    /// A frame of `msg` as it goes on the stream.
    fn frame(msg: &ControlMessage) -> Vec<u8> {
        let body = ib_protocol::encode(msg).unwrap();
        let mut frame = u32::try_from(body.len()).unwrap().to_be_bytes().to_vec();
        frame.extend_from_slice(&body);
        frame
    }

    /// Sends three messages in pieces that split frames, the header too,
    /// and lets the receiver's `recv` lose a race against a timer while
    /// a frame is half there: every message arrives whole.
    async fn split_frames_survive_a_cancelled_recv(tcp: bool) {
        let host_id = Identity::generate().unwrap();
        let host = HostEndpoint::bind(&host_id, "127.0.0.1:0".parse().unwrap()).unwrap();
        let client = ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let (quic, tcp_addr) = (host.local_addr().unwrap(), host.tcp_addr());
        let server = tokio::spawn(async move {
            let conn = host.accept().await.unwrap().unwrap();
            let mut ctl = conn.accept_control().await.unwrap();
            let mut got = Vec::new();
            while got.len() < 3 {
                // Lets the cancelled reads happen between the pieces.
                if let Ok(msg) = tokio::time::timeout(Duration::from_millis(20), ctl.recv()).await {
                    got.push(msg.unwrap());
                }
            }
            got
        });
        let conn = if tcp {
            client
                .connect_tcp(tcp_addr.unwrap(), host_id.fingerprint())
                .await
        } else {
            client.connect(quic, host_id.fingerprint()).await
        }
        .unwrap();
        let mut ctl: Control = conn.open_control().await.unwrap();
        let sent = [
            ControlMessage::Ping { t0_us: 7 },
            ControlMessage::Text("a longer message, to split its body".into()),
            ControlMessage::Ping { t0_us: 9 },
        ];
        let bytes: Vec<u8> = sent.iter().flat_map(frame).collect();
        for piece in [&bytes[..2], &bytes[2..9], &bytes[9..30], &bytes[30..]] {
            ctl.send_raw(piece).await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        let got = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, sent);
    }

    #[tokio::test]
    async fn split_frames_survive_a_cancelled_recv_on_quic() {
        split_frames_survive_a_cancelled_recv(false).await;
    }

    #[tokio::test]
    async fn split_frames_survive_a_cancelled_recv_on_tcp() {
        split_frames_survive_a_cancelled_recv(true).await;
    }
}
