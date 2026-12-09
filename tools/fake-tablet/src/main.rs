//! `fake-tablet "<pairing code>" [--state-dir DIR] [--video SECONDS]`
//!
//! Pairs with a host (first run) or reconnects (later runs), measures clock
//! offset/RTT, then draws a spiral with a pressure ramp and tilt at 240 Hz,
//! the way a real stylus would report it.
//!
//! With `--video SECONDS` it draws nothing: it takes the picture for that
//! long as a tablet would and reports the frames, the gaps between them
//! and the keyframes after the first (each one a restarted encoder or a
//! decoder's request), to test the host's video without a tablet.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use ib_clock::{ClockSync, Exchange};
use ib_protocol::{
    Capabilities, ClientHello, ControlMessage, FrameKind, PROTOCOL_VERSION, PenBatch, PenFeatures,
    PenSample, PenState, Tool, VideoCodec,
};
use ib_session::client_handshake;
use ib_transport::{ClientEndpoint, Connection, Control, Identity, PairingOffer};

const SAMPLE_HZ: u64 = 240;
const SAMPLES_PER_BATCH: usize = 4;

fn now_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn load_identity(dir: &PathBuf) -> anyhow::Result<Identity> {
    let (c, k) = (dir.join("cert.der"), dir.join("key.der"));
    if let (Ok(c), Ok(k)) = (std::fs::read(&c), std::fs::read(&k)) {
        return Ok(Identity::from_der(c, k));
    }
    let id = Identity::generate()?;
    std::fs::create_dir_all(dir)?;
    std::fs::write(c, id.cert_der())?;
    std::fs::write(k, id.to_pkcs8_der())?;
    Ok(id)
}

async fn connect_any(client: &ClientEndpoint, offer: &PairingOffer) -> anyhow::Result<Connection> {
    for addr in &offer.addrs {
        match tokio::time::timeout(
            Duration::from_secs(3),
            client.connect(*addr, offer.fingerprint),
        )
        .await
        {
            Ok(Ok(c)) => {
                println!("connected to {addr}");
                return Ok(c);
            }
            Ok(Err(e)) => println!("{addr}: {e}"),
            Err(_) => println!("{addr}: timed out"),
        }
    }
    anyhow::bail!("could not reach the host on any advertised address")
}

async fn sync_clock(ctl: &mut Control, start: Instant) -> anyhow::Result<ClockSync> {
    let mut sync = ClockSync::new(8);
    for _ in 0..8 {
        let t0 = now_us(start);
        ctl.send(&ControlMessage::Ping { t0_us: t0 }).await?;
        if let ControlMessage::Pong {
            t0_us,
            t1_us,
            t2_us,
        } = ctl.recv().await?
        {
            sync.add(Exchange {
                t0: t0_us,
                t1: t1_us,
                t2: t2_us,
                t3: now_us(start),
            });
        }
    }
    Ok(sync)
}

/// Spiral stroke: hover in, press with rising then falling pressure, lift, leave.
fn stroke(start: Instant) -> Vec<PenSample> {
    let n = 480; // 2 s of contact at 240 Hz
    let mut v = Vec::with_capacity(n + 40);
    let t0 = now_us(start);
    let period = 1_000_000 / SAMPLE_HZ;
    let mut push = |i: usize, state: PenState, pressure: f32| {
        let f = i as f32 / n as f32;
        let angle = f * std::f32::consts::TAU * 3.0;
        let r = 0.05 + 0.3 * f;
        v.push(PenSample {
            t_us: t0 + i as u64 * period,
            x: 0.5 + r * angle.cos() * 0.625, // 16:10 aspect correction
            y: 0.5 + r * angle.sin(),
            pressure,
            tilt_x: 30.0 * angle.cos(),
            tilt_y: 30.0 * angle.sin(),
            rotation: 0.0,
            state,
            tool: Tool::Pen,
            buttons: ib_protocol::Buttons::default(),
        });
    };
    for i in 0..20 {
        push(i, PenState::Hover, 0.0);
    }
    for i in 20..n {
        let f = (i - 20) as f32 / (n - 20) as f32;
        push(i, PenState::Contact, (f * std::f32::consts::PI).sin()); // 0 → 1 → 0
    }
    for i in n..n + 20 {
        push(i, PenState::Hover, 0.0);
    }
    push(n + 20, PenState::OutOfRange, 0.0);
    v
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let code = args
        .next()
        .context("usage: fake-tablet \"<pairing code>\" [--state-dir DIR] [--video SECONDS]")?;
    let mut state_dir = std::env::temp_dir().join("inkbridge-fake-tablet");
    let mut video_secs = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--state-dir" => state_dir = PathBuf::from(args.next().context("--state-dir DIR")?),
            "--video" => video_secs = Some(args.next().context("--video SECONDS")?.parse::<u64>()?),
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let offer = PairingOffer::parse(&code)?;
    let identity = load_identity(&state_dir)?;
    let paired_marker = state_dir.join(format!("paired-{}", offer.fingerprint.to_hex()));

    let client = ClientEndpoint::new(identity)?;
    let conn = connect_any(&client, &offer).await?;
    let mut ctl = conn.open_control().await?;

    let hello = ClientHello {
        version: PROTOCOL_VERSION,
        device_name: "fake-tablet".into(),
        caps: Capabilities {
            video_codecs: if video_secs.is_some() {
                vec![VideoCodec::H264]
            } else {
                vec![]
            },
            max_width: 2560,
            max_height: 1600,
            max_fps: if video_secs.is_some() { 60 } else { 0 },
            pen: PenFeatures {
                pressure: true,
                tilt: true,
                rotation: false,
                hover: true,
                eraser: true,
                barrel_button: false,
            },
        },
        screen_width: 2560,
        screen_height: 1600,
    };
    let pair = (!paired_marker.exists()).then(|| (offer.secret.0, "fake-tablet".to_owned()));
    // Started by hand: like a tap on the computer, it takes over.
    let host = client_handshake(&mut ctl, hello, pair, true).await?;
    std::fs::write(&paired_marker, b"")?;
    println!(
        "session with {} (region {:?}, pen {:?})",
        host.host_name, host.region, host.caps.pen
    );

    let start = Instant::now();
    let sync = sync_clock(&mut ctl, start).await?;
    println!(
        "clock offset {} µs, min RTT {} µs (QUIC RTT {:?})",
        sync.offset_us().unwrap_or_default(),
        sync.min_rtt_us().unwrap_or_default(),
        conn.rtt()
    );

    if let Some(secs) = video_secs {
        return watch_video(&conn, ctl, Duration::from_secs(secs)).await;
    }

    // Real-time playback: one batch every SAMPLES_PER_BATCH samples.
    let samples = stroke(start);
    let pen = conn.pen();
    let mut last_state = None;
    let mut ticker = tokio::time::interval(Duration::from_micros(
        1_000_000 / SAMPLE_HZ * SAMPLES_PER_BATCH as u64,
    ));
    for (seq, chunk) in samples.chunks(SAMPLES_PER_BATCH).enumerate() {
        ticker.tick().await;
        pen.send(&PenBatch {
            seq: u32::try_from(seq + 1)?,
            samples: chunk.to_vec(),
        })?;
        for s in chunk {
            if last_state != Some(s.state) {
                ctl.send(&ControlMessage::PenTransition(*s)).await?;
                last_state = Some(s.state);
            }
        }
    }
    ctl.send(&ControlMessage::Goodbye).await?;
    ctl.close_send().await;
    conn.close("done");
    println!("stroke sent ({} samples)", samples.len());
    Ok(())
}

/// `--video`: takes the picture for `length` and reports on it.
async fn watch_video(conn: &Connection, ctl: Control, length: Duration) -> anyhow::Result<()> {
    let (mut tx, mut rx) = ctl.split();
    tx.send(&ControlMessage::Viewport {
        width: 1920,
        height: 1200,
    })
    .await?;
    // Control messages are read and dropped; a ping a second keeps the
    // session alive, as the tablet app's clock sync does.
    tokio::spawn(async move { while rx.recv().await.is_ok() {} });
    let pinger = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if tx.send(&ControlMessage::Ping { t0_us: 0 }).await.is_err() {
                break;
            }
        }
    });
    let mut video = conn.accept_video().await?;
    let start = Instant::now();
    let mut last: Option<Instant> = None;
    let mut gaps: Vec<Duration> = Vec::new();
    let (mut frames, mut keys, mut bytes) = (0u64, 0u64, 0usize);
    while let Some(left) = length.checked_sub(start.elapsed()) {
        let Ok(chunk) = tokio::time::timeout(left, video.recv()).await else {
            break;
        };
        let chunk = chunk?;
        let now = Instant::now();
        if let Some(before) = last {
            let gap = now - before;
            if gap > Duration::from_millis(200) {
                println!(
                    "{:7.1} s: no frame for {} ms",
                    start.elapsed().as_secs_f64(),
                    gap.as_millis()
                );
            }
            gaps.push(gap);
        }
        if chunk.kind == FrameKind::Key {
            keys += 1;
            if keys > 1 {
                println!(
                    "{:7.1} s: keyframe {} (frame {})",
                    start.elapsed().as_secs_f64(),
                    keys,
                    chunk.frame_no
                );
            }
        }
        last = Some(now);
        frames += 1;
        bytes += chunk.payload.len();
    }
    pinger.abort();
    conn.close("done");
    gaps.sort();
    let at = |q: f64| {
        gaps.get(((gaps.len() as f64 - 1.0) * q).round() as usize)
            .map_or(0, Duration::as_millis)
    };
    let secs = length.as_secs_f64();
    println!(
        "{frames} frames in {secs:.0} s ({:.1}/s, {:.0} kbit/s), keyframes {keys}, gap median {} ms, p99 {} ms, max {} ms, gaps over 100 ms: {}",
        frames as f64 / secs,
        bytes as f64 * 8.0 / secs / 1000.0,
        at(0.5),
        at(0.99),
        gaps.last().map_or(0, Duration::as_millis),
        gaps.iter()
            .filter(|g| **g > Duration::from_millis(100))
            .count()
    );
    Ok(())
}
