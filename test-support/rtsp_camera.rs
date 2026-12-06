//! A minimal RTSP camera for tests that read cameras through rtspsrc. It lists
//! an H.264 video track and a PCMA audio track and streams them interleaved
//! over the RTSP connection, which is how the app asks for media. Crates
//! include this file in their tests with `#[path]`.
//!
//! It answers just enough of RTSP for rtspsrc. A real RTSP server library
//! would add a native build dependency to every build of the workspace.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use gst::prelude::*;
use gstreamer as gst;

const VIDEO: &str = "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=15 ! rtph264pay pt=96 config-interval=-1 mtu=1400 ! fakesink name=out sync=false";
const AUDIO: &str = "audiotestsrc is-live=true ! audioconvert ! audio/x-raw,rate=8000,channels=1 ! alawenc ! rtppcmapay pt=8 ! fakesink name=out sync=false";
const SDP: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Camera\r\nc=IN IP4 0.0.0.0\r\nt=0 0\r\na=control:*\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\na=control:video\r\nm=audio 0 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=control:audio\r\n";

/// Serves one client on a new port and returns the stream's URI. The audio
/// track sends only when `audio_sends` is set, like the many cameras that
/// list an audio track they never send.
pub fn serve(audio_sends: bool) -> String {
    gst::init().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            run(stream, address, audio_sends);
        }
    });
    format!("rtsp://{address}/stream")
}

/// A request from the client.
struct Request {
    method: String,
    url: String,
    head: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

/// Takes the next whole message the client sent off `buffer`. Interleaved
/// frames from the client, such as RTCP reports, come back as `Some(None)`.
fn next_message(buffer: &mut Vec<u8>) -> Option<Option<Request>> {
    if buffer.first() == Some(&b'$') {
        let size = 4 + usize::from(u16::from_be_bytes([*buffer.get(2)?, *buffer.get(3)?]));
        if buffer.len() < size {
            return None;
        }
        buffer.drain(..size);
        return Some(None);
    }
    let end = buffer.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut request = Request {
        method: String::new(),
        url: String::new(),
        head,
    };
    let body: usize = request
        .header("Content-Length")
        .map_or(0, |length| length.parse().unwrap());
    if buffer.len() < end + body {
        return None;
    }
    buffer.drain(..end + body);
    let mut line = request.head.split_whitespace();
    request.method = line.next().unwrap_or_default().to_owned();
    request.url = line.next().unwrap_or_default().to_owned();
    Some(Some(request))
}

/// Starts sending a track's RTP packets on its interleaved channel.
fn stream_track(description: &str, channel: u8, writer: &Arc<Mutex<TcpStream>>) -> gst::Pipeline {
    let pipeline = gst::parse::launch(description)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let writer = Arc::clone(writer);
    pipeline
        .by_name("out")
        .unwrap()
        .static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(packet) = info.buffer().and_then(|b| b.map_readable().ok()) {
                let mut frame = vec![b'$', channel];
                frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
                frame.extend_from_slice(&packet);
                let _ = writer.lock().unwrap().write_all(&frame);
            }
            gst::PadProbeReturn::Ok
        });
    pipeline.set_state(gst::State::Playing).unwrap();
    pipeline
}

fn run(stream: TcpStream, address: SocketAddr, audio_sends: bool) {
    let mut reader = stream.try_clone().unwrap();
    let writer = Arc::new(Mutex::new(stream));
    // The tracks set up so far, with their interleaved RTP channels.
    let mut tracks: Vec<(&str, u8)> = Vec::new();
    let mut media: Vec<gst::Pipeline> = Vec::new();
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    'connection: loop {
        while let Some(message) = next_message(&mut buffer) {
            let Some(request) = message else { continue };
            let mut headers = String::new();
            let mut body = "";
            match request.method.as_str() {
                "OPTIONS" => headers.push_str(
                    "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER\r\n",
                ),
                "DESCRIBE" => {
                    body = SDP;
                    headers = format!(
                        "Content-Base: rtsp://{address}/stream/\r\nContent-Type: application/sdp\r\n"
                    );
                }
                "SETUP" => {
                    let channel = request
                        .header("Transport")
                        .unwrap_or_default()
                        .split(';')
                        .find_map(|part| part.strip_prefix("interleaved="))
                        .and_then(|range| range.split('-').next())
                        .and_then(|first| first.parse().ok())
                        .unwrap_or(tracks.len() as u8 * 2);
                    let track = if request.url.ends_with("audio") {
                        "audio"
                    } else {
                        "video"
                    };
                    tracks.push((track, channel));
                    headers = format!(
                        "Session: 12345678;timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved={channel}-{}\r\n",
                        channel + 1
                    );
                }
                _ => headers.push_str("Session: 12345678\r\n"),
            }
            let reply = format!(
                "RTSP/1.0 200 OK\r\nCSeq: {}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                request.header("CSeq").unwrap_or_default(),
                body.len()
            );
            if writer.lock().unwrap().write_all(reply.as_bytes()).is_err() {
                break 'connection;
            }
            match request.method.as_str() {
                // Media starts only once PLAY was answered.
                "PLAY" if media.is_empty() => {
                    for &(track, channel) in &tracks {
                        match track {
                            "video" => media.push(stream_track(VIDEO, channel, &writer)),
                            _ if audio_sends => media.push(stream_track(AUDIO, channel, &writer)),
                            _ => {}
                        }
                    }
                }
                "TEARDOWN" => break 'connection,
                _ => {}
            }
        }
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    for pipeline in media {
        let _ = pipeline.set_state(gst::State::Null);
    }
    let _ = writer.lock().unwrap().shutdown(std::net::Shutdown::Both);
}
