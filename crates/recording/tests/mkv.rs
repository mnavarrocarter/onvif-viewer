//! Muxes the capture fixtures of the `stream` crate into Matroska and checks
//! the file: its EBML structure here, and with FFmpeg when it is installed.
//! The fixtures are replayed through `stream` itself, as a frontend would feed
//! the muxer.

use std::{
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use recording::mkv::{AudioConfig, Muxer, VideoCodec, VideoConfig};
use stream::{AccessUnit, Codec, Options, VideoStream};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../stream/tests/fixtures");

// ---- Frames from the fixtures ----

fn fixture(name: &str) -> Vec<u8> {
    let path: PathBuf = [FIXTURES, name].iter().collect();
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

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

/// A camera that serves `sdp` and sends `packets` once playing.
async fn camera(sdp: String, packets: Vec<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        while let Some(end) = request_end(&mut socket, &mut buffer).await {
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

/// The pictures of a capture, as the `stream` crate depacketizes them.
async fn pictures(name: &str) -> (VideoCodec, Vec<AccessUnit>) {
    let sdp = String::from_utf8(fixture(&format!("{name}.sdp"))).unwrap();
    let uri = camera(sdp, packets(name)).await;
    let mut stream = VideoStream::connect(&uri, Options::default())
        .await
        .unwrap();
    let codec = match stream.codec() {
        Codec::H264 => VideoCodec::H264,
        Codec::H265 => VideoCodec::H265,
    };
    let mut frames = Vec::new();
    while let Some(frame) = stream.next_frame().await.unwrap() {
        frames.push(frame);
    }
    (codec, frames)
}

/// The configuration a frontend builds from the first keyframe.
fn config(codec: VideoCodec, frames: &[AccessUnit]) -> VideoConfig {
    let parameters = frames[0].parameters.clone().unwrap();
    let from_parameters =
        VideoConfig::new(codec, parameters.vps, parameters.sps, parameters.pps).unwrap();
    // The in-band parameter sets give the same configuration.
    assert_eq!(
        VideoConfig::from_annex_b(codec, &frames[0].data).unwrap(),
        from_parameters
    );
    from_parameters
}

fn mux_video(codec: VideoCodec, frames: &[AccessUnit]) -> Vec<u8> {
    let mut muxer = Muxer::new(Cursor::new(Vec::new()), Some(config(codec, frames)), None).unwrap();
    for frame in frames {
        muxer
            .write_video(frame.pts, frame.keyframe, &frame.data)
            .unwrap();
    }
    muxer.finish().unwrap().into_inner()
}

// ---- A small EBML reader ----

#[derive(Debug)]
struct Element {
    id: u32,
    /// Offset of the element's ID in the file.
    start: usize,
    /// Offset of the first byte of the payload.
    data: usize,
    /// `None` for the unknown size.
    size: Option<usize>,
    end: usize,
    children: Vec<Element>,
}

const MASTERS: [u32; 12] = [
    0x1A45_DFA3, // EBML header
    0x1853_8067, // Segment
    0x114D_9B74, // SeekHead
    0x4DBB,      // Seek
    0x1549_A966, // Info
    0x1654_AE6B, // Tracks
    0xAE,        // TrackEntry
    0xE0,        // Video
    0xE1,        // Audio
    0x1F43_B675, // Cluster
    0x1C53_BB6B, // Cues
    0xBB,        // CuePoint
];
const CUE_TRACK_POSITIONS: u32 = 0xB7;

fn read_id(bytes: &[u8], at: usize) -> (u32, usize) {
    let length = bytes[at].leading_zeros() as usize + 1;
    assert!(length <= 4, "bad ID at {at}");
    let id = bytes[at..at + length]
        .iter()
        .fold(0u32, |id, byte| (id << 8) | u32::from(*byte));
    (id, length)
}

fn read_size(bytes: &[u8], at: usize) -> (Option<usize>, usize) {
    let length = bytes[at].leading_zeros() as usize + 1;
    assert!(length <= 8, "bad size at {at}");
    let mut value = u64::from(bytes[at]) & ((1 << (8 - length)) - 1);
    let mut all_ones = value == (1 << (8 - length)) - 1;
    for byte in &bytes[at + 1..at + length] {
        value = (value << 8) | u64::from(*byte);
        all_ones &= *byte == 0xFF;
    }
    (if all_ones { None } else { Some(value as usize) }, length)
}

/// The elements in `bytes[from..to]`, with the children of masters. An
/// element of unknown size runs to `to`.
fn parse(bytes: &[u8], from: usize, to: usize) -> Vec<Element> {
    let mut elements = Vec::new();
    let mut at = from;
    while at < to {
        let (id, id_length) = read_id(bytes, at);
        let (size, size_length) = read_size(bytes, at + id_length);
        let data = at + id_length + size_length;
        let end = size.map_or(to, |size| data + size);
        assert!(end <= to, "element {id:#x} at {at} runs past its parent");
        let children = if MASTERS.contains(&id) || id == CUE_TRACK_POSITIONS {
            parse(bytes, data, end)
        } else {
            Vec::new()
        };
        elements.push(Element {
            id,
            start: at,
            data,
            size,
            end,
            children,
        });
        at = end;
    }
    elements
}

impl Element {
    fn child(&self, id: u32) -> &Element {
        self.children
            .iter()
            .find(|child| child.id == id)
            .unwrap_or_else(|| panic!("no {id:#x} in {:#x}", self.id))
    }

    fn all(&self, id: u32) -> Vec<&Element> {
        self.children
            .iter()
            .filter(|child| child.id == id)
            .collect()
    }

    fn bytes<'a>(&self, file: &'a [u8]) -> &'a [u8] {
        &file[self.data..self.end]
    }

    fn uint(&self, file: &[u8]) -> u64 {
        self.bytes(file)
            .iter()
            .fold(0, |value, byte| (value << 8) | u64::from(*byte))
    }
}

struct File {
    bytes: Vec<u8>,
    top: Vec<Element>,
}

impl File {
    fn new(bytes: Vec<u8>) -> Self {
        let top = parse(&bytes, 0, bytes.len());
        Self { bytes, top }
    }

    fn segment(&self) -> &Element {
        &self.top[1]
    }

    fn clusters(&self) -> Vec<&Element> {
        self.segment().all(0x1F43_B675)
    }

    fn tracks(&self) -> Vec<&Element> {
        self.segment().child(0x1654_AE6B).all(0xAE)
    }

    /// The blocks of a track as (absolute time ms, keyframe, payload), in file
    /// order, and the cluster timestamps.
    fn blocks(&self, track: u64) -> Vec<(i64, bool, &[u8])> {
        let mut blocks = Vec::new();
        for cluster in self.clusters() {
            let timecode = cluster.child(0xE7).uint(&self.bytes) as i64;
            // Blocks are not parsed as children, so walk the payload.
            let mut at = cluster.data;
            while at < cluster.end {
                let (id, id_length) = read_id(&self.bytes, at);
                let (size, size_length) = read_size(&self.bytes, at + id_length);
                let data = at + id_length + size_length;
                let end = data + size.unwrap();
                if id == 0xA3 {
                    let block = &self.bytes[data..end];
                    assert_eq!(block[0] & 0x80, 0x80, "one-byte track number");
                    if u64::from(block[0] & 0x7F) == track {
                        let offset = i64::from(i16::from_be_bytes([block[1], block[2]]));
                        blocks.push((timecode + offset, block[3] & 0x80 != 0, &block[4..]));
                    }
                }
                at = end;
            }
        }
        blocks
    }
}

/// Checks what every file this writer finishes has, and returns it.
fn check_structure(bytes: Vec<u8>) -> File {
    let file = File::new(bytes);
    // The EBML header, then one Segment that fills the file.
    assert_eq!(file.top.len(), 2);
    let header = &file.top[0];
    assert_eq!(header.id, 0x1A45_DFA3);
    assert_eq!(header.child_text(&file.bytes, 0x4282), "matroska");
    let segment = file.segment();
    assert_eq!(segment.id, 0x1853_8067);
    assert_eq!(segment.end, file.bytes.len());
    assert!(segment.size.is_some(), "the segment size is patched");

    // The SeekHead points at the elements it names.
    let seeks = segment.child(0x114D_9B74).all(0x4DBB);
    assert!(!seeks.is_empty());
    for seek in seeks {
        let target = seek.child(0x53AB).bytes(&file.bytes).to_vec();
        let position = segment.data + seek.child(0x53AC).uint(&file.bytes) as usize;
        let (id, length) = read_id(&file.bytes, position);
        assert_eq!(file.bytes[position..position + length], target[..]);
        assert!([0x1549_A966, 0x1654_AE6B, 0x1C53_BB6B].contains(&id));
    }

    // Info: a one millisecond timescale and a real duration.
    let info = segment.child(0x1549_A966);
    assert_eq!(info.child(0x2A_D7B1).uint(&file.bytes), 1_000_000);
    let duration = f64::from_be_bytes(info.child(0x4489).bytes(&file.bytes).try_into().unwrap());
    let last = file
        .tracks()
        .iter()
        .flat_map(|track| file.blocks(track.child(0xD7).uint(&file.bytes)))
        .map(|block| block.0)
        .max()
        .unwrap();
    assert_eq!(duration, last as f64);

    // Cluster timestamps never decrease, and each cue point is a cluster.
    let clusters = file.clusters();
    let timecodes: Vec<_> = clusters
        .iter()
        .map(|cluster| cluster.child(0xE7).uint(&file.bytes))
        .collect();
    assert!(timecodes.windows(2).all(|pair| pair[0] <= pair[1]));
    let cues = segment.child(0x1C53_BB6B);
    for point in cues.all(0xBB) {
        let positions = point.child(CUE_TRACK_POSITIONS);
        let at = segment.data + positions.child(0xF1).uint(&file.bytes) as usize;
        assert!(clusters.iter().any(|cluster| cluster.start == at));
    }
    // The SeekHead names the Cues where they are.
    assert!(
        segment
            .child(0x114D_9B74)
            .all(0x4DBB)
            .iter()
            .any(|seek| segment.data + seek.child(0x53AC).uint(&file.bytes) as usize == cues.start)
    );
    file
}

impl Element {
    fn child_text<'a>(&self, file: &'a [u8], id: u32) -> &'a str {
        std::str::from_utf8(self.child(id).bytes(file)).unwrap()
    }
}

/// The NAL units of a block of 4-byte length prefixes.
fn length_prefixed(mut block: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    while !block.is_empty() {
        let length = u32::from_be_bytes(block[..4].try_into().unwrap()) as usize;
        nals.push(&block[4..4 + length]);
        block = &block[4 + length..];
    }
    nals
}

/// The NAL units of an Annex-B picture, without access unit delimiters.
fn annex_b_nals(data: &[u8], codec: VideoCodec) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    for index in 0..data.len().saturating_sub(2) {
        if data[index..index + 3] == [0, 0, 1] {
            starts.push(index + 3);
        }
    }
    let mut nals = Vec::new();
    for (position, start) in starts.iter().enumerate() {
        let mut end = starts.get(position + 1).map_or(data.len(), |next| next - 3);
        while data[end - 1] == 0 {
            end -= 1;
        }
        let nal = &data[*start..end];
        let delimiter = match codec {
            VideoCodec::H264 => nal[0] & 0x1F == 9,
            VideoCodec::H265 => (nal[0] >> 1) & 0x3F == 35,
        };
        if !delimiter {
            nals.push(nal);
        }
    }
    nals
}

fn ms(time: Duration) -> i64 {
    ((time.as_nanos() + 500_000) / 1_000_000) as i64
}

// ---- Tests ----

const CAPTURES: [&str; 4] = ["h264-idr", "h264-refresh", "h265-idr", "h265-cra"];

#[tokio::test]
async fn muxes_every_capture_into_a_well_formed_file() {
    for name in CAPTURES {
        let (codec, frames) = pictures(name).await;
        assert_eq!(frames.len(), 20, "{name}");
        let file = check_structure(mux_video(codec, &frames));

        let tracks = file.tracks();
        assert_eq!(tracks.len(), 1);
        let track = tracks[0];
        let expected = match codec {
            VideoCodec::H264 => ("V_MPEG4/ISO/AVC", 1u8, 0u8),
            VideoCodec::H265 => ("V_MPEGH/ISO/HEVC", 1, 0),
        };
        assert_eq!(track.child_text(&file.bytes, 0x86), expected.0);
        let private = track.child(0x63A2).bytes(&file.bytes);
        assert_eq!(private[0], expected.1, "{name}: record version");
        // 4-byte NAL lengths in both records.
        let length_size_at = if codec == VideoCodec::H264 { 4 } else { 21 };
        assert_eq!(private[length_size_at] & 3, 3, "{name}");
        let video = track.child(0xE0);
        assert_eq!(video.child(0xB0).uint(&file.bytes), 160, "{name}");
        assert_eq!(video.child(0xBA).uint(&file.bytes), 120, "{name}");

        // Every picture is a block, in the order it was written, at its time,
        // with the same NAL units as the Annex-B picture.
        let blocks = file.blocks(1);
        assert_eq!(blocks.len(), frames.len(), "{name}");
        for (index, ((time, keyframe, payload), frame)) in blocks.iter().zip(&frames).enumerate() {
            assert_eq!(*time, ms(frame.pts), "{name} {index}");
            assert_eq!(*keyframe, frame.keyframe, "{name} {index}");
            assert_eq!(
                length_prefixed(payload),
                annex_b_nals(&frame.data, codec),
                "{name} {index}"
            );
        }
        // Every IDR or CRA cluster has its keyframe first, and a cue point.
        let clusters = file.clusters();
        let keyframes = frames.iter().filter(|frame| frame.keyframe).count();
        assert_eq!(clusters.len(), keyframes, "{name}");
        let cues = file.segment().child(0x1C53_BB6B).all(0xBB);
        assert_eq!(cues.len(), keyframes, "{name}");
    }
}

#[tokio::test]
async fn leading_pictures_go_back_in_time_inside_the_cluster_of_their_keyframe() {
    // CRA keyframes are followed by RASL pictures that precede them.
    let (codec, frames) = pictures("h265-cra").await;
    let file = check_structure(mux_video(codec, &frames));
    let mut reordered = 0;
    for cluster in file.clusters() {
        let timecode = cluster.child(0xE7).uint(&file.bytes) as i64;
        let mut at = cluster.data;
        let mut first = true;
        while at < cluster.end {
            let (id, id_length) = read_id(&file.bytes, at);
            let (size, size_length) = read_size(&file.bytes, at + id_length);
            let data = at + id_length + size_length;
            if id == 0xA3 {
                let block = &file.bytes[data..];
                let offset = i64::from(i16::from_be_bytes([block[1], block[2]]));
                if first {
                    assert_eq!((offset, block[3] & 0x80), (0, 0x80), "keyframe first");
                    first = false;
                } else if offset < 0 {
                    reordered += 1;
                }
                assert!(timecode + offset >= 0);
            }
            at = data + size.unwrap();
        }
    }
    let times: Vec<_> = frames.iter().map(|frame| frame.pts).collect();
    let goes_back = times.windows(2).any(|pair| pair[1] < pair[0]);
    // The capture has B pictures after its keyframes, so some block time goes
    // back, and the file keeps that.
    assert!(goes_back, "the capture has no reordering");
    assert!(reordered > 0);
}

fn audio_frames(count: u64, bytes: &[u8], step_ms: u64) -> Vec<(Duration, Vec<u8>)> {
    (0..count)
        .map(|index| (Duration::from_millis(index * step_ms), bytes.to_vec()))
        .collect()
}

/// Muxes video and audio, interleaved by time as a camera would send them.
fn mux_both(
    codec: VideoCodec,
    frames: &[AccessUnit],
    audio: AudioConfig,
    sound: &[(Duration, Vec<u8>)],
) -> Vec<u8> {
    let mut muxer = Muxer::new(
        Cursor::new(Vec::new()),
        Some(config(codec, frames)),
        Some(audio),
    )
    .unwrap();
    let mut sound = sound.iter().peekable();
    for frame in frames {
        while let Some((pts, data)) = sound.next_if(|(pts, _)| *pts <= frame.pts) {
            muxer.write_audio(*pts, data).unwrap();
        }
        muxer
            .write_video(frame.pts, frame.keyframe, &frame.data)
            .unwrap();
    }
    for (pts, data) in sound {
        muxer.write_audio(*pts, data).unwrap();
    }
    muxer.finish().unwrap().into_inner()
}

/// One silent 20 ms frame of each codec.
const ALAW_SILENCE: u8 = 0xD5;
const MULAW_SILENCE: u8 = 0xFF;
const OPUS_SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];
/// An AAC-LC silent frame for stereo.
const AAC_SILENCE: [u8; 6] = [0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];

struct AudioCase {
    config: AudioConfig,
    codec_id: &'static str,
    frame: Vec<u8>,
    step_ms: u64,
    private_prefix: Vec<u8>,
}

fn audio_cases() -> Vec<AudioCase> {
    vec![
        AudioCase {
            config: AudioConfig::aac_from_fmtp("streamtype=5; mode=AAC-hbr; config=1190").unwrap(),
            codec_id: "A_AAC",
            frame: AAC_SILENCE.to_vec(),
            step_ms: 21,
            private_prefix: vec![0x11, 0x90],
        },
        AudioCase {
            config: AudioConfig::opus(2).unwrap(),
            codec_id: "A_OPUS",
            frame: OPUS_SILENCE.to_vec(),
            step_ms: 20,
            private_prefix: b"OpusHead".to_vec(),
        },
        AudioCase {
            config: AudioConfig::pcma(8000, 1).unwrap(),
            codec_id: "A_MS/ACM",
            frame: vec![ALAW_SILENCE; 160],
            step_ms: 20,
            private_prefix: vec![6, 0, 1, 0],
        },
        AudioCase {
            config: AudioConfig::pcmu(8000, 1).unwrap(),
            codec_id: "A_MS/ACM",
            frame: vec![MULAW_SILENCE; 160],
            step_ms: 20,
            private_prefix: vec![7, 0, 1, 0],
        },
    ]
}

#[tokio::test]
async fn muxes_each_audio_codec_beside_video() {
    let (codec, frames) = pictures("h264-idr").await;
    for case in audio_cases() {
        let sound = audio_frames(100, &case.frame, case.step_ms);
        let file = check_structure(mux_both(codec, &frames, case.config.clone(), &sound));
        let tracks = file.tracks();
        assert_eq!(tracks.len(), 2);
        let track = tracks[1];
        assert_eq!(track.child(0xD7).uint(&file.bytes), 2);
        assert_eq!(track.child(0x83).uint(&file.bytes), 2);
        assert_eq!(track.child_text(&file.bytes, 0x86), case.codec_id);
        assert!(
            track
                .child(0x63A2)
                .bytes(&file.bytes)
                .starts_with(&case.private_prefix)
        );
        let audio = track.child(0xE1);
        let rate = f64::from_be_bytes(audio.child(0xB5).bytes(&file.bytes).try_into().unwrap());
        assert_eq!(rate, f64::from(case.config.sample_rate()));
        assert_eq!(
            audio.child(0x9F).uint(&file.bytes),
            u64::from(case.config.channels())
        );
        if case.codec_id == "A_OPUS" {
            assert_eq!(track.child(0x56BB).uint(&file.bytes), 80_000_000);
        }
        let blocks = file.blocks(2);
        assert_eq!(blocks.len(), 100);
        assert!(
            blocks
                .iter()
                .all(|(_, key, data)| *key && *data == case.frame)
        );
        // The video still has one cluster per keyframe.
        assert_eq!(file.clusters().len(), 2);
    }
}

#[test]
fn audio_only_files_cut_clusters_by_time_and_have_cues() {
    let case = &audio_cases()[2];
    let mut muxer = Muxer::new(Cursor::new(Vec::new()), None, Some(case.config.clone())).unwrap();
    // 12 seconds of audio, and a time that goes back, which is raised.
    for (index, (pts, data)) in audio_frames(600, &case.frame, 20).iter().enumerate() {
        let pts = if index == 300 { Duration::ZERO } else { *pts };
        muxer.write_audio(pts, data).unwrap();
    }
    let file = check_structure(muxer.finish().unwrap().into_inner());
    assert_eq!(file.clusters().len(), 3);
    let times: Vec<_> = file.blocks(1).iter().map(|block| block.0).collect();
    assert!(times.windows(2).all(|pair| pair[0] <= pair[1]));
    assert_eq!(file.segment().child(0x1C53_BB6B).all(0xBB).len(), 3);
}

#[tokio::test]
async fn refuses_what_cannot_be_written() {
    let (codec, frames) = pictures("h264-idr").await;
    let mut muxer =
        Muxer::new(Cursor::new(Vec::new()), Some(config(codec, &frames)), None).unwrap();
    // A first picture that is not a keyframe, audio without a track.
    assert!(
        muxer
            .write_video(Duration::ZERO, false, &frames[1].data)
            .is_err()
    );
    assert!(muxer.write_audio(Duration::ZERO, &[1]).is_err());
    assert!(muxer.write_video(Duration::ZERO, true, &[1, 2, 3]).is_err());
    assert!(Muxer::new(Cursor::new(Vec::new()), None, None).is_err());
    // A time that cannot sit in any cluster near the last one.
    muxer
        .write_video(Duration::ZERO, true, &frames[0].data)
        .unwrap();
    muxer
        .write_video(Duration::from_secs(1), false, &frames[1].data)
        .unwrap();
    assert!(
        muxer
            .write_video(Duration::from_secs(100_000_000), false, &frames[1].data)
            .is_ok(),
        "a far time starts a cluster"
    );
}

#[tokio::test]
async fn an_unfinished_file_keeps_its_closed_clusters() {
    let (codec, frames) = pictures("h264-idr").await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.mkv");
    let mut muxer = Muxer::new(
        std::fs::File::create(&path).unwrap(),
        Some(config(codec, &frames)),
        Some(audio_cases()[2].config.clone()),
    )
    .unwrap();
    // Pictures 0 to 10 close the first cluster (at the second keyframe) and
    // start the second, which is still being collected.
    let case = &audio_cases()[2];
    for (index, frame) in frames[..=10].iter().enumerate() {
        if index < 10 {
            muxer.write_audio(frame.pts, &case.frame).unwrap();
        }
        muxer
            .write_video(frame.pts, frame.keyframe, &frame.data)
            .unwrap();
    }
    // The process dies here: what is on disk now is what a crash leaves.
    let crashed = std::fs::read(&path).unwrap();
    drop(muxer);

    let file = File::new(crashed);
    let segment = file.segment();
    assert_eq!(segment.size, None, "the segment size is unknown");
    assert_eq!(file.clusters().len(), 1);
    assert_eq!(file.blocks(1).len(), 10);
    assert_eq!(file.blocks(2).len(), 10);
    assert!(segment.children.iter().all(|child| child.id != 0x1C53_BB6B));
    assert_eq!(segment.end, file.bytes.len());

    if let Some(ffmpeg) = ffmpeg() {
        std::fs::write(&path, &file.bytes).unwrap();
        assert_eq!(decoded_frames(ffmpeg, &path), 10);
        assert!(decoded_count(&path, "a:0") > 0);
    }
}

// ---- FFmpeg ----

fn ffmpeg() -> Option<&'static str> {
    let found = Command::new("ffprobe")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
        && Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|output| output.status.success());
    if !found {
        eprintln!("skipped: ffmpeg and ffprobe are not installed");
    }
    found.then_some("ffmpeg")
}

/// Decodes every stream of the file end to end, which must not report
/// anything, and returns how many video pictures came out.
fn decoded_frames(ffmpeg: &str, path: &Path) -> usize {
    let output = Command::new(ffmpeg)
        .args(["-v", "warning", "-xerror", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "ffmpeg failed: {stderr}");
    // FFmpeg notes that it chose a layout for mono G.711, which is not a fault.
    let faults: Vec<_> = stderr
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.contains("Guessed Channel Layout"))
        .collect();
    assert!(faults.is_empty(), "ffmpeg reported: {faults:?}");
    decoded_count(path, "v:0")
}

/// How many frames or packets ffprobe reads from the selected stream.
fn decoded_count(path: &Path, stream: &str) -> usize {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-select_streams", stream])
        .args(["-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("ffprobe: {}", String::from_utf8_lossy(&output.stderr)))
}

fn probe(path: &Path, entries: &str) -> String {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "ffprobe: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[tokio::test]
async fn ffmpeg_decodes_every_capture() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let dir = tempfile::tempdir().unwrap();
    for name in CAPTURES {
        let (codec, frames) = pictures(name).await;
        let path = dir.path().join(format!("{name}.mkv"));
        std::fs::write(&path, mux_video(codec, &frames)).unwrap();
        let (decoder, size) = match codec {
            VideoCodec::H264 => ("h264", "h264,160,120"),
            VideoCodec::H265 => ("hevc", "hevc,160,120"),
        };
        assert_eq!(
            probe(&path, "stream=codec_name,width,height"),
            size,
            "{name} ({decoder})"
        );
        let decoded = decoded_frames(ffmpeg, &path);
        // Leading pictures of a stream that starts at a CRA cannot be decoded,
        // and a decoder drops them.
        let expected = if name == "h265-cra" { 19..=20 } else { 20..=20 };
        assert!(expected.contains(&decoded), "{name}: {decoded} pictures");
        // Seeking by the cues lands on a keyframe, in the middle of the file.
        let output = Command::new(ffmpeg)
            .args(["-v", "error", "-xerror", "-ss", "1.0", "-i"])
            .arg(&path)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: seek");
    }
}

#[tokio::test]
async fn ffmpeg_decodes_audio_beside_video() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (codec, frames) = pictures("h264-idr").await;
    for case in audio_cases() {
        let sound = audio_frames(100, &case.frame, case.step_ms);
        let path = dir
            .path()
            .join(format!("{}.mkv", case.codec_id.replace('/', "_")));
        std::fs::write(&path, mux_both(codec, &frames, case.config.clone(), &sound)).unwrap();
        let audio = probe(&path, "stream=codec_type,codec_name,sample_rate,channels");
        assert!(audio.contains("audio,"), "{}: {audio}", case.codec_id);
        assert_eq!(decoded_frames(ffmpeg, &path), 20, "{}", case.codec_id);
        assert!(decoded_count(&path, "a:0") > 0, "{}", case.codec_id);
    }
}

#[tokio::test]
async fn codec_private_holds_the_parameter_sets() {
    for (name, codec) in [
        ("h264-idr", VideoCodec::H264),
        ("h265-idr", VideoCodec::H265),
    ] {
        let (_, frames) = pictures(name).await;
        let parameters = frames[0].parameters.clone().unwrap();
        let file = check_structure(mux_video(codec, &frames));
        let private = file.tracks()[0].child(0x63A2).bytes(&file.bytes).to_vec();
        let contains = |nal: &[u8]| private.windows(nal.len()).any(|window| window == nal);
        assert!(
            contains(&parameters.sps) && contains(&parameters.pps),
            "{name}"
        );
        if codec == VideoCodec::H264 {
            // avcC: version, then the profile, compatibility and level bytes
            // of the SPS, one SPS and one PPS, each with a 16-bit length.
            assert_eq!(
                private[..4],
                [1, parameters.sps[1], parameters.sps[2], parameters.sps[3]]
            );
            assert_eq!(private[4], 0xFF);
            assert_eq!(private[5], 0xE1);
            let sps_end = 8 + parameters.sps.len();
            assert_eq!(private[6..8], (parameters.sps.len() as u16).to_be_bytes());
            assert_eq!(private[8..sps_end], parameters.sps[..]);
            assert_eq!(private[sps_end], 1);
            assert_eq!(private[sps_end + 3..], parameters.pps[..]);
        } else {
            // hvcC: version, then 3 arrays (VPS, SPS, PPS) at the end.
            assert_eq!(private[22], 3);
            let vps = parameters.vps.unwrap();
            assert!(contains(&vps));
            let tail = [
                [0x80 | 32, 0, 1].to_vec(),
                (vps.len() as u16).to_be_bytes().to_vec(),
                vps,
                [0x80 | 33, 0, 1].to_vec(),
                (parameters.sps.len() as u16).to_be_bytes().to_vec(),
                parameters.sps,
                [0x80 | 34, 0, 1].to_vec(),
                (parameters.pps.len() as u16).to_be_bytes().to_vec(),
                parameters.pps,
            ]
            .concat();
            assert_eq!(private[23..], tail[..]);
        }
    }
}

#[tokio::test]
async fn malformed_parameter_sets_are_errors_and_never_panics() {
    for (name, codec) in [
        ("h264-idr", VideoCodec::H264),
        ("h265-idr", VideoCodec::H265),
    ] {
        let (_, frames) = pictures(name).await;
        let parameters = frames[0].parameters.clone().unwrap();
        let build = |vps: Option<Vec<u8>>, sps: Vec<u8>| {
            let _ = VideoConfig::new(codec, vps, sps, parameters.pps.clone());
        };
        for length in 0..parameters.sps.len() {
            build(parameters.vps.clone(), parameters.sps[..length].to_vec());
        }
        // Every byte of the SPS set to each of a few values, which reaches
        // huge Exp-Golomb codes and bit depths.
        for index in 0..parameters.sps.len() {
            for value in [0x00, 0x01, 0x7F, 0x80, 0xFF] {
                let mut sps = parameters.sps.clone();
                sps[index] = value;
                build(parameters.vps.clone(), sps);
            }
        }
        let mut sps = parameters.sps.clone();
        sps.truncate(4);
        sps.extend([0xFF; 16]);
        build(parameters.vps.clone(), sps);
    }
    assert!(AudioConfig::pcma(u32::MAX, 2).is_err());
}

#[tokio::test]
async fn a_stream_without_keyframes_gets_clusters_every_five_seconds() {
    let (codec, frames) = pictures("h264-idr").await;
    let mut muxer =
        Muxer::new(Cursor::new(Vec::new()), Some(config(codec, &frames)), None).unwrap();
    muxer
        .write_video(Duration::ZERO, true, &frames[0].data)
        .unwrap();
    for second in 1..=12 {
        muxer
            .write_video(Duration::from_secs(second), false, &frames[1].data)
            .unwrap();
    }
    let file = check_structure(muxer.finish().unwrap().into_inner());
    let timecodes: Vec<_> = file
        .clusters()
        .iter()
        .map(|cluster| cluster.child(0xE7).uint(&file.bytes))
        .collect();
    assert_eq!(timecodes, [0, 6000, 12000]);
    // Only the cluster of the keyframe has a cue point.
    assert_eq!(file.segment().child(0x1C53_BB6B).all(0xBB).len(), 1);
}

#[tokio::test]
async fn a_time_far_before_its_cluster_is_an_error_that_keeps_the_file_valid() {
    let (codec, frames) = pictures("h264-idr").await;
    let mut muxer =
        Muxer::new(Cursor::new(Vec::new()), Some(config(codec, &frames)), None).unwrap();
    muxer
        .write_video(Duration::from_secs(100), true, &frames[0].data)
        .unwrap();
    assert!(
        muxer
            .write_video(Duration::ZERO, false, &frames[1].data)
            .is_err()
    );
    // Cue times stay sorted when a keyframe's time goes back by less.
    muxer
        .write_video(Duration::from_secs(99), true, &frames[0].data)
        .unwrap();
    let file = check_structure(muxer.finish().unwrap().into_inner());
    assert_eq!(file.clusters().len(), 2, "no empty cluster is left behind");
    let times: Vec<_> = file
        .segment()
        .child(0x1C53_BB6B)
        .all(0xBB)
        .iter()
        .map(|point| point.child(0xB3).uint(&file.bytes))
        .collect();
    assert_eq!(times, [100_000, 100_000]);
}

#[tokio::test]
async fn finishing_without_frames_is_an_error() {
    let (codec, frames) = pictures("h264-idr").await;
    let muxer = Muxer::new(Cursor::new(Vec::new()), Some(config(codec, &frames)), None).unwrap();
    assert!(muxer.finish().is_err());
}
