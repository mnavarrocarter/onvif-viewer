//! Replays RTP captures of real encoders through a camera stand-in, an RTSP
//! server that plays the packets, and reads them back as encoded frames.
//! `tests/fixtures/README.md` says how the captures were made.

use std::path::PathBuf;
use stream::{AccessUnit, Codec, Options, VideoStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const START_CODE: [u8; 3] = [0, 0, 1];

fn fixture(name: &str) -> Vec<u8> {
    let path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "fixtures", name]
        .iter()
        .collect();
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The RTP packets of a capture: each is a 16-bit length and the packet.
fn packets(name: &str) -> Vec<Vec<u8>> {
    let bytes = fixture(&format!("{name}.rtp"));
    let mut rest = &bytes[..];
    let mut packets = Vec::new();
    while let [high, low, tail @ ..] = rest {
        let (packet, after) = tail.split_at(usize::from(u16::from_be_bytes([*high, *low])));
        packets.push(packet.to_vec());
        rest = after;
    }
    packets
}

fn timestamp(packet: &[u8]) -> u32 {
    u32::from_be_bytes(packet[4..8].try_into().unwrap())
}

/// The NAL units of an Annex-B stream, without their start codes, which are
/// three or four bytes long.
fn nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start = None;
    let mut index = 0;
    while index + 3 <= data.len() {
        if data[index..index + 3] == START_CODE {
            if let Some(start) = start {
                nals.push(trim_zeros(&data[start..index]));
            }
            start = Some(index + 3);
            index += 3;
        } else {
            index += 1;
        }
    }
    if let Some(start) = start {
        nals.push(trim_zeros(&data[start..]));
    }
    nals
}

/// A NAL unit never ends in a zero byte, so one is the start of a longer
/// start code.
fn trim_zeros(mut nal: &[u8]) -> &[u8] {
    while let [rest @ .., 0] = nal {
        nal = rest;
    }
    nal
}

/// The types of a frame's NAL units.
fn types(unit: &AccessUnit, codec: Codec) -> Vec<u8> {
    nals(&unit.data)
        .iter()
        .map(|nal| match codec {
            Codec::H264 => nal[0] & 0x1f,
            Codec::H265 => (nal[0] >> 1) & 0x3f,
        })
        .collect()
}

/// A camera that serves `sdp` and, once playing, sends `packets` and hangs up.
async fn camera(sdp: String, packets: Vec<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        loop {
            let Some(end) = request_end(&mut socket, &mut buffer).await else {
                return;
            };
            let request = String::from_utf8_lossy(&buffer[..end]).into_owned();
            buffer.drain(..end);
            let method = request.split(' ').next().unwrap();
            let cseq = request
                .lines()
                .find_map(|line| line.strip_prefix("CSeq: "))
                .unwrap_or("0");
            let (headers, body) = match method {
                "DESCRIBE" => ("Content-Type: application/sdp\r\n", sdp.as_str()),
                "SETUP" => (
                    "Session: capture;timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
                    "",
                ),
                "PLAY" => ("Session: capture\r\n", ""),
                _ => ("", ""),
            };
            let response = format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            if method == "PLAY" {
                for packet in &packets {
                    let mut frame = vec![b'$', 0];
                    frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
                    frame.extend_from_slice(packet);
                    socket.write_all(&frame).await.unwrap();
                }
                return;
            }
        }
    });
    format!("rtsp://{address}/capture")
}

async fn request_end(socket: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<usize> {
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            return Some(end + 4);
        }
        let mut chunk = [0; 1024];
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
}

/// Plays the packets of a capture, as `rtsp://` would, and collects the
/// frames until the camera hangs up.
async fn replay(name: &str, packets: Vec<Vec<u8>>) -> (VideoStream, Vec<AccessUnit>) {
    let sdp = String::from_utf8(fixture(&format!("{name}.sdp"))).unwrap();
    let uri = camera(sdp, packets).await;
    let mut stream = VideoStream::connect(&uri, Options::default())
        .await
        .unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = stream.next_frame().await.unwrap() {
        frames.push(frame);
    }
    (stream, frames)
}

/// The packets from the first one of the picture that is `skip` pictures in.
fn from_picture(packets: &[Vec<u8>], skip: usize) -> Vec<Vec<u8>> {
    let mut stamps: Vec<u32> = packets.iter().map(|packet| timestamp(packet)).collect();
    stamps.dedup();
    let first = stamps[skip];
    packets
        .iter()
        .skip_while(|packet| timestamp(packet) != first)
        .cloned()
        .collect()
}

fn joined(frames: &[AccessUnit]) -> Vec<u8> {
    frames.iter().flat_map(|frame| frame.data.clone()).collect()
}

/// Asserts that the frames are the last pictures of the encoder's stream, in
/// the same NAL units.
fn assert_ends_the_stream(frames: &[AccessUnit], golden: &str) {
    let golden = fixture(golden);
    let (golden, frames) = (nals(&golden), joined(frames));
    let frames = nals(&frames);
    assert!(frames.len() <= golden.len());
    assert_eq!(frames, golden[golden.len() - frames.len()..]);
}

const FRAME: std::time::Duration = std::time::Duration::from_millis(100);

#[tokio::test]
async fn h264_idr_capture_gives_the_encoders_stream() {
    let (stream, frames) = replay("h264-idr", packets("h264-idr")).await;
    assert_eq!(stream.codec(), Codec::H264);
    assert_eq!(stream.track().encoding, "H264");
    let parameters = stream.parameters().unwrap();
    assert_eq!((parameters.codec, &parameters.vps), (Codec::H264, &None));
    assert_eq!(frames.len(), 20);
    // The same pictures the encoder wrote, with the same NAL units.
    assert_ends_the_stream(&frames, "h264-idr.h264");
    assert_eq!(frames.len(), 20);
    for (index, frame) in frames.iter().enumerate() {
        assert_eq!(frame.pts, FRAME * index as u32);
        assert_eq!(frame.keyframe, index % 10 == 0, "frame {index}");
        assert_eq!(frame.parameters.is_some(), frame.keyframe);
        assert!(!frame.discontinuity);
    }
    assert_eq!(frames[0].parameters, Some(parameters));
    assert_eq!(types(&frames[0], Codec::H264), [7, 8, 6, 5]);
}

#[tokio::test]
async fn h264_capture_joined_mid_gop_starts_at_the_next_keyframe() {
    let packets = from_picture(&packets("h264-idr"), 4);
    let (_, frames) = replay("h264-idr", packets).await;
    assert_eq!(frames.len(), 10);
    assert!(frames[0].keyframe && frames[0].pts == std::time::Duration::ZERO);
    assert!(!frames[0].discontinuity);
    assert_ends_the_stream(&frames, "h264-idr.h264");
}

#[tokio::test]
async fn h264_capture_with_a_lost_packet_flags_the_next_frame() {
    let mut packets = packets("h264-idr");
    // The middle of the first fragmented picture after the first keyframe.
    let lost = packets
        .iter()
        .position(|packet| packet[12] & 0x1f == 28 && timestamp(packet) != timestamp(&packets[0]))
        .unwrap()
        + 1;
    packets.remove(lost);
    let (_, frames) = replay("h264-idr", packets).await;
    assert_eq!(frames.len(), 19);
    let flagged: Vec<_> = frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| frame.discontinuity)
        .collect();
    assert_eq!(flagged.len(), 1);
    // Time still counts the dropped picture.
    let (index, frame) = flagged[0];
    assert!(frame.pts > FRAME * index as u32);
}

#[tokio::test]
async fn h264_gradual_refresh_capture_has_recovery_points_instead_of_idr_pictures() {
    let all = packets("h264-refresh");
    let (_, frames) = replay("h264-refresh", all.clone()).await;
    assert_eq!(frames.len(), 20);
    assert_ends_the_stream(&frames, "h264-refresh.h264");
    assert_eq!(frames.len(), 20);
    let keyframes: Vec<_> = (0..frames.len()).filter(|&i| frames[i].keyframe).collect();
    // The IDR picture at the start, then one recovery point per refresh.
    assert_eq!(keyframes, [0, 10]);
    assert_eq!(types(&frames[10], Codec::H264), [7, 8, 6, 1]);

    // A viewer that joins in the middle of a refresh starts at the next
    // recovery point, which an IDR-only depacketizer would never find.
    let (_, frames) = replay("h264-refresh", from_picture(&all, 3)).await;
    assert_eq!(frames.len(), 10);
    assert!(frames[0].keyframe && frames[0].parameters.is_some());
}

#[tokio::test]
async fn h265_idr_capture_gives_the_encoders_stream() {
    let (stream, frames) = replay("h265-idr", packets("h265-idr")).await;
    assert_eq!(stream.codec(), Codec::H265);
    let parameters = stream.parameters().unwrap();
    assert_eq!(parameters.codec, Codec::H265);
    assert!(parameters.vps.is_some());
    assert_eq!(frames.len(), 20);
    assert_ends_the_stream(&frames, "h265-idr.h265");
    assert_eq!(frames.len(), 20);
    for (index, frame) in frames.iter().enumerate() {
        assert_eq!(frame.pts, FRAME * index as u32);
        assert_eq!(frame.keyframe, index % 10 == 0, "frame {index}");
        assert!(!frame.discontinuity);
    }
    assert_eq!(frames[0].parameters, Some(parameters));
    assert_eq!(types(&frames[0], Codec::H265), [32, 33, 34, 39, 20]);
}

#[tokio::test]
async fn h265_capture_joined_mid_gop_starts_at_the_next_keyframe() {
    let (_, frames) = replay("h265-idr", from_picture(&packets("h265-idr"), 4)).await;
    assert_eq!(frames.len(), 10);
    assert!(frames[0].keyframe);
    assert_ends_the_stream(&frames, "h265-idr.h265");
}

#[tokio::test]
async fn h265_open_gop_capture_keeps_leading_pictures_it_can_decode() {
    let (_, frames) = replay("h265-cra", packets("h265-cra")).await;
    assert_ends_the_stream(&frames, "h265-cra.h265");
    assert_eq!(frames.len(), 20);
    let kinds: Vec<_> = frames.iter().map(|f| types(f, Codec::H265)).collect();
    let cra = kinds.iter().position(|kinds| kinds.contains(&21)).unwrap();
    assert!(frames[cra].keyframe);
    // The RASL picture of a CRA mid-stream refers to pictures that were
    // received, so it stays.
    assert!(kinds[cra + 1..].iter().any(|kinds| kinds.contains(&8)));
}

#[tokio::test]
async fn h265_open_gop_capture_joined_at_a_cra_drops_its_undecodable_pictures() {
    let all = packets("h265-cra");
    let (_, whole) = replay("h265-cra", all.clone()).await;
    let cra = whole
        .iter()
        .position(|frame| types(frame, Codec::H265).contains(&21))
        .unwrap();
    let (_, frames) = replay("h265-cra", from_picture(&all, cra)).await;
    assert!(frames[0].keyframe && types(&frames[0], Codec::H265).contains(&21));
    assert!(
        frames.iter().all(|frame| !types(frame, Codec::H265)
            .iter()
            .any(|kind| (8..=9).contains(kind))),
        "RASL pictures need the pictures before the CRA"
    );
    // Only the RASL picture is gone.
    assert_eq!(frames.len(), whole.len() - cra - 1);
    assert!(frames.iter().all(|frame| !frame.discontinuity));
}

#[tokio::test]
async fn a_camera_without_h264_or_h265_video_is_unsupported() {
    let sdp = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
        m=video 0 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\n"
        .to_owned();
    let uri = camera(sdp, Vec::new()).await;
    let error = VideoStream::connect(&uri, Options::default())
        .await
        .unwrap_err();
    assert!(error.is_unsupported());
}
