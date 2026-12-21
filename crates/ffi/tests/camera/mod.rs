//! A synthetic RTSP camera on a local socket, for tests that play a stream
//! through the C API. It replays the capture fixtures of the `stream` crate
//! (a real encoder's H.264 RTP packets, 20 pictures 100 ms apart, an IDR
//! picture every 10) the way that crate's own tests do.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Pictures in the capture and the time between them.
pub const PICTURES: usize = 20;
pub const PICTURE_US: i64 = 100_000;

/// What the camera does with one connection, after the RTSP handshake.
#[derive(Clone, Copy, Debug)]
pub enum Plan {
    /// Plays the capture once, then hangs up.
    Burst,
    /// Plays the capture over and over, with the sequence numbers and
    /// timestamps continuing, until the client leaves.
    Endless,
    /// Plays the capture once, then holds the connection for two seconds
    /// (longer than the capture lasts) before it hangs up, so that the camera
    /// has not run ahead of the clock when the client connects again.
    #[allow(dead_code)] // Only tests/recording.rs plays it.
    Stall,
    /// Plays the H.265 capture once, then hangs up: a camera that changed its
    /// codec parameters between two connections.
    #[allow(dead_code)] // Only tests/recording.rs plays it.
    BurstH265,
    /// Accepts the connection and never answers.
    Silent,
}

/// The camera. It is gone when dropped.
pub struct Camera {
    pub url: String,
    connections: Arc<AtomicUsize>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Camera {
    /// A camera whose n-th connection follows `plans[n]`, and the last plan
    /// again after that. With `basic`, it wants that user name and password.
    pub fn start(plans: &[Plan], basic: Option<(&str, &str)>) -> Self {
        let plans = plans.to_vec();
        let expected = basic.map(|(user, password)| {
            format!("Basic {}", STANDARD.encode(format!("{user}:{password}")))
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("rtsp://{}/camera", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let (shutdown, stop) = oneshot::channel();
        let thread = thread::spawn({
            let connections = Arc::clone(&connections);
            move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let listener = TcpListener::from_std(listener).unwrap();
                    tokio::select! {
                        () = accept(listener, plans, expected, connections) => {}
                        _ = stop => {}
                    }
                });
            }
        });
        Self {
            url,
            connections,
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }

    /// How many connections the camera has accepted.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        let _ = self.shutdown.take().map(|shutdown| shutdown.send(()));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn accept(
    listener: TcpListener,
    plans: Vec<Plan>,
    expected: Option<String>,
    connections: Arc<AtomicUsize>,
) {
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        let index = connections.fetch_add(1, Ordering::SeqCst);
        let plan = plans[index.min(plans.len() - 1)];
        let expected = expected.clone();
        tokio::spawn(async move { serve(socket, plan, expected).await });
    }
}

fn capture(name: &str) -> Vec<u8> {
    let path: PathBuf = [
        env!("CARGO_MANIFEST_DIR"),
        "..",
        "stream",
        "tests",
        "fixtures",
        name,
    ]
    .iter()
    .collect();
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The RTP packets of the capture: each is a 16-bit length and the packet.
fn packets(name: &str) -> Vec<Vec<u8>> {
    let bytes = capture(name);
    let mut rest = &bytes[..];
    let mut packets = Vec::new();
    while let [high, low, tail @ ..] = rest {
        let (packet, after) = tail.split_at(usize::from(u16::from_be_bytes([*high, *low])));
        packets.push(packet.to_vec());
        rest = after;
    }
    packets
}

fn interleaved(packet: &[u8]) -> Vec<u8> {
    let mut frame = vec![b'$', 0];
    frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
    frame.extend_from_slice(packet);
    frame
}

/// The packets of the n-th replay of the capture, continuing the previous
/// one: 20 pictures at 100 ms are 180 000 ticks of the 90 kHz clock.
fn lap(packets: &[Vec<u8>], lap: u32) -> Vec<Vec<u8>> {
    packets
        .iter()
        .map(|packet| {
            let mut packet = packet.clone();
            let sequence = u16::from_be_bytes([packet[2], packet[3]])
                .wrapping_add((lap as usize * packets.len()) as u16);
            let timestamp = u32::from_be_bytes(packet[4..8].try_into().unwrap())
                .wrapping_add(lap.wrapping_mul(180_000));
            packet[2..4].copy_from_slice(&sequence.to_be_bytes());
            packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
            packet
        })
        .collect()
}

async fn serve(mut socket: TcpStream, plan: Plan, expected: Option<String>) {
    if matches!(plan, Plan::Silent) {
        // Hold the connection until the client leaves.
        let mut sink = [0; 256];
        while matches!(socket.read(&mut sink).await, Ok(n) if n > 0) {}
        return;
    }
    let name = if matches!(plan, Plan::BurstH265) {
        "h265-idr"
    } else {
        "h264-idr"
    };
    let sdp = String::from_utf8(capture(&format!("{name}.sdp"))).unwrap();
    let mut buffer = Vec::new();
    loop {
        let end = loop {
            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
            let mut chunk = [0; 1024];
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            }
        };
        let request = String::from_utf8_lossy(&buffer[..end]).into_owned();
        buffer.drain(..end);
        let method = request.split(' ').next().unwrap();
        let header = |name: &str| {
            request
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
        };
        let cseq = header("CSeq:").unwrap_or("0");
        if let Some(expected) = &expected
            && header("Authorization:") != Some(expected.as_str())
        {
            let response = format!(
                "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\n\
                 WWW-Authenticate: Basic realm=\"camera\"\r\nContent-Length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            continue;
        }
        let (headers, body) = match method {
            "DESCRIBE" => ("Content-Type: application/sdp\r\n", sdp.as_str()),
            "SETUP" => (
                "Session: camera;timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
                "",
            ),
            "PLAY" => ("Session: camera\r\n", ""),
            "TEARDOWN" => return,
            _ => ("", ""),
        };
        let response = format!(
            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        if socket.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        if method == "PLAY" {
            play(&mut socket, plan, name).await;
            return;
        }
    }
}

async fn play(socket: &mut TcpStream, plan: Plan, name: &str) {
    let packets = packets(&format!("{name}.rtp"));
    match plan {
        Plan::Burst | Plan::BurstH265 => {
            for packet in &packets {
                if socket.write_all(&interleaved(packet)).await.is_err() {
                    return;
                }
            }
        }
        Plan::Endless => {
            for lap_number in 0.. {
                for packet in lap(&packets, lap_number) {
                    if socket.write_all(&interleaved(&packet)).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
        Plan::Stall => {
            for packet in &packets {
                if socket.write_all(&interleaved(packet)).await.is_err() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Plan::Silent => unreachable!("a silent camera never plays"),
    }
}
