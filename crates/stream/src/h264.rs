//! H.264 depacketization (RFC 6184): RTP packets in, access units out.
//!
//! An [`AccessUnit`] is one encoded picture in **Annex-B** form: NAL units
//! separated by `00 00 00 01` start codes. Annex-B is self-describing, which
//! suits both consumers this crate feeds. Decoders (GStreamer's `h264parse`,
//! VA-API, NVDEC, Android's `MediaCodec`) take it as it is, and muxers convert
//! it to length-prefixed samples in one pass over the start codes, building
//! their `avcC` box from [`Depacketizer::parameters`].
//!
//! Every keyframe carries its SPS and PPS in-band, so each one starts a
//! decodable stream by itself, wherever a decoder or a recording joins.
//!
//! # Starting and losing packets
//!
//! No access unit is emitted before the first IDR picture whose SPS and PPS
//! are known, from the camera's `sprop-parameter-sets` or from the stream
//! itself. That matches what a recording needs, since earlier pictures refer
//! to pictures that were never received.
//!
//! The session reads RTP interleaved on the RTSP connection, which is
//! ordered and reliable, so reordering does not occur. Duplicate and late
//! packets are dropped all the same. When a packet is missing, the picture
//! it may have belonged to, which is the one being assembled and the one the
//! next packet starts, is dropped rather than emitted incomplete. The next
//! access unit is flagged [`discontinuity`](AccessUnit::discontinuity): what
//! follows may refer to pictures that were lost, so a consumer that cannot
//! conceal that waits for the next [`keyframe`](AccessUnit::keyframe).
//!
//! A picture is complete once its marker packet arrives, or once a packet of
//! a later picture does, so a camera that never sets the marker delays each
//! picture by one; [`Depacketizer::flush`] ends the last one when the
//! stream ends. Only IDR pictures count as keyframes: a camera that refreshes
//! with recovery points alone never starts.

use crate::{Error, ErrorKind, MediaKind, Packet, Track};
use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use std::time::Duration;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// NAL unit types, from RFC 6184 and H.264 table 7-1.
const NAL_SLICE: u8 = 1;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;
const NAL_STAP_A: u8 = 24;
const NAL_FU_A: u8 = 28;

/// How far behind the expected sequence number a packet is still taken for a
/// late or duplicate one. Farther back is a camera that restarted its count.
const LATE: u16 = 512;

/// The most NAL units of a picture, bounding what a hostile camera can make
/// the depacketizer hold.
const MAX_NALS: usize = 4096;

/// The largest picture to assemble. A bigger one means the stream is broken.
const MAX_ACCESS_UNIT: usize = 16 * 1024 * 1024;

/// One encoded picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessUnit {
    /// When to present the picture, since the first one this depacketizer
    /// emitted. It is built from the RTP timestamp, which wraps every 13
    /// hours, so it keeps counting past that.
    pub pts: Duration,
    /// The picture's NAL units in Annex-B form. A keyframe begins with its
    /// SPS and PPS.
    pub data: Vec<u8>,
    /// Whether it is an IDR picture, which a decoder can start from.
    pub keyframe: bool,
    /// Whether data may have been lost since the previous access unit: a
    /// missing packet, a dropped picture or a restarted stream.
    pub discontinuity: bool,
}

/// The parameter sets that configure the decoder, as raw NAL units without
/// start codes. They are the latest SPS and PPS the camera announced, in its
/// description or in a whole picture. A stream that uses several of either
/// carries them all in-band in its keyframes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameters {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

/// Turns the RTP packets of one H.264 track into access units.
#[derive(Debug)]
pub struct Depacketizer {
    track: usize,
    payload_type: u8,
    clock_rate: u32,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// The SSRC and next sequence number expected.
    expected: Option<(u32, u16)>,
    /// The picture being assembled.
    current: Picture,
    /// The fragmented NAL unit being assembled, with its header byte first.
    fragment: Option<Vec<u8>>,
    /// Packets were lost since the last emitted access unit.
    lost: bool,
    /// An IDR picture with parameters has been emitted.
    started: bool,
    time: Clock,
}

#[derive(Debug, Default)]
struct Picture {
    timestamp: u32,
    nals: Vec<Vec<u8>>,
    size: usize,
    damaged: bool,
}

impl Picture {
    fn is_empty(&self) -> bool {
        self.nals.is_empty() && !self.damaged
    }
}

impl Depacketizer {
    /// A depacketizer for `track`, which must be H.264 video. Its
    /// `sprop-parameter-sets` give the parameter sets before the stream does.
    pub fn new(track: &Track) -> Result<Self, Error> {
        if track.kind != MediaKind::Video || !track.is_encoding("H264") {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "The track does not carry H.264 video.",
            ));
        }
        let mut depacketizer = Self {
            track: track.index,
            payload_type: track.payload_type,
            clock_rate: track.clock_rate,
            sps: None,
            pps: None,
            expected: None,
            current: Picture::default(),
            fragment: None,
            lost: false,
            started: false,
            time: Clock::default(),
        };
        for nal in track
            .fmtp
            .iter()
            .flat_map(|fmtp| sprop_parameter_sets(fmtp))
        {
            depacketizer.learn(&nal);
        }
        Ok(depacketizer)
    }

    /// The parameter sets known so far, once both an SPS and a PPS are.
    pub fn parameters(&self) -> Option<Parameters> {
        Some(Parameters {
            sps: self.sps.clone()?,
            pps: self.pps.clone()?,
        })
    }

    /// Takes the next RTP packet of the track, returning the access units it
    /// completes. Packets of other tracks are ignored.
    pub fn push(&mut self, packet: &Packet) -> Vec<AccessUnit> {
        let mut out = Vec::new();
        if packet.track != self.track || packet.payload_type != self.payload_type {
            return out;
        }
        let mut gap = false;
        if let Some((ssrc, next)) = self.expected {
            if ssrc != packet.ssrc {
                // A new stream: what came before is over, with its own clock.
                self.lose();
                self.finish(&mut out);
                self.time.rebase();
            } else if (1..=LATE).contains(&next.wrapping_sub(packet.sequence_number)) {
                return out;
            } else if packet.sequence_number != next {
                // Anything else is a loss, however far the number jumped.
                self.lose();
                gap = true;
            }
        }
        self.expected = Some((packet.ssrc, packet.sequence_number.wrapping_add(1)));

        let assembling = self.fragment.is_some() || !self.current.is_empty();
        if assembling && packet.timestamp != self.current.timestamp {
            // The marker packet never came, or a lost packet hid it.
            self.finish(&mut out);
        }
        self.current.timestamp = packet.timestamp;
        if gap {
            // The lost packets may have held the start of this picture.
            self.current.damaged = true;
        }
        self.nal_units(&packet.payload);
        if packet.marker {
            self.finish(&mut out);
        }
        out
    }

    /// Ends the picture being assembled, for when the stream ends and no
    /// later packet will. It is emitted unless it is known to be damaged.
    pub fn flush(&mut self) -> Vec<AccessUnit> {
        let mut out = Vec::new();
        self.finish(&mut out);
        out
    }

    /// Records that a packet is missing: whatever is being assembled cannot
    /// be completed.
    fn lose(&mut self) {
        self.lost = true;
        self.fragment = None;
        if !self.current.nals.is_empty() {
            self.current.damaged = true;
        }
    }

    fn nal_units(&mut self, payload: &[u8]) {
        let Some(&header) = payload.first() else {
            return;
        };
        match header & 0x1f {
            1..=23 => {
                // A fragment in progress was interrupted by a whole NAL unit.
                self.abandon_fragment();
                self.add(payload.to_vec());
            }
            NAL_STAP_A => {
                self.abandon_fragment();
                let mut rest = &payload[1..];
                while let [high, low, tail @ ..] = rest {
                    let size = usize::from(u16::from_be_bytes([*high, *low]));
                    if size == 0 || size > tail.len() {
                        self.current.damaged = true;
                        return;
                    }
                    let (nal, after) = tail.split_at(size);
                    self.add(nal.to_vec());
                    rest = after;
                }
                if !rest.is_empty() {
                    self.current.damaged = true;
                }
            }
            NAL_FU_A => self.fragment(header, &payload[1..]),
            // STAP-B, MTAPs and FU-B need interleaved packetization, which
            // cameras do not use over RTSP.
            _ => self.current.damaged = true,
        }
    }

    fn fragment(&mut self, indicator: u8, rest: &[u8]) {
        let Some((&fu, data)) = rest.split_first() else {
            self.current.damaged = true;
            return;
        };
        let (start, end) = (fu & 0x80 != 0, fu & 0x40 != 0);
        if start {
            self.abandon_fragment();
            let mut nal = Vec::with_capacity(data.len() + 1);
            nal.push((indicator & 0xe0) | (fu & 0x1f));
            nal.extend_from_slice(data);
            self.fragment = Some(nal);
        } else if let Some(nal) = &mut self.fragment {
            nal.extend_from_slice(data);
            if self.current.size + nal.len() > MAX_ACCESS_UNIT {
                self.fragment = None;
                self.current.damaged = true;
            }
        } else {
            // The start of the fragmented NAL unit was never received.
            self.current.damaged = true;
        }
        if end && let Some(nal) = self.fragment.take() {
            self.add(nal);
        }
    }

    fn abandon_fragment(&mut self) {
        if self.fragment.take().is_some() {
            self.current.damaged = true;
        }
    }

    fn add(&mut self, nal: Vec<u8>) {
        let kind = nal[0] & 0x1f;
        // Packetization types and the forbidden bit never belong in a NAL
        // unit of a picture.
        let invalid = nal[0] & 0x80 != 0 || kind == 0 || kind >= NAL_STAP_A;
        if invalid
            || self.current.nals.len() >= MAX_NALS
            || self.current.size + nal.len() > MAX_ACCESS_UNIT
        {
            self.current.damaged = true;
            return;
        }
        self.current.size += nal.len() + START_CODE.len();
        self.current.nals.push(nal);
    }

    /// Remembers a parameter set announced in the stream.
    fn learn(&mut self, nal: &[u8]) {
        match nal.first().map(|header| header & 0x1f) {
            Some(NAL_SPS) => self.sps = Some(nal.to_vec()),
            Some(NAL_PPS) => self.pps = Some(nal.to_vec()),
            _ => {}
        }
    }

    /// Ends the picture being assembled, emitting it when it is whole and the
    /// stream has begun.
    fn finish(&mut self, out: &mut Vec<AccessUnit>) {
        let picture = std::mem::take(&mut self.current);
        let is_type = |nal: &Vec<u8>, kind: u8| nal[0] & 0x1f == kind;
        let has_picture = picture
            .nals
            .iter()
            .any(|nal| is_type(nal, NAL_SLICE) || is_type(nal, NAL_IDR));
        if self.fragment.is_some() {
            // Its end has not arrived, yet the picture is over.
            self.fragment = None;
            self.lost = true;
            return;
        }
        if picture.damaged {
            self.lost = true;
            return;
        }
        for nal in &picture.nals {
            self.learn(nal);
        }
        if !has_picture {
            return;
        }
        let keyframe = picture.nals.iter().any(|nal| is_type(nal, NAL_IDR));
        if !self.started && !(keyframe && begins_whole(&picture.nals)) {
            return;
        }
        let mut data = Vec::with_capacity(picture.size + 2 * START_CODE.len());
        let mut nals = picture.nals.iter().peekable();
        while let Some(nal) = nals.next_if(|nal| is_type(nal, NAL_AUD)) {
            push_nal(&mut data, nal);
        }
        if keyframe {
            // Parameter sets first, in order, with what the picture lacks
            // filled in, so it stands alone.
            let of = |kind| picture.nals.iter().filter(move |nal| is_type(nal, kind));
            let (sps, pps) = (self.sps.as_deref(), self.pps.as_deref());
            let (Some(sps), Some(pps)) = (sps, pps) else {
                return;
            };
            for (kind, stored) in [(NAL_SPS, sps), (NAL_PPS, pps)] {
                match of(kind).count() {
                    0 => push_nal(&mut data, stored),
                    _ => of(kind).for_each(|nal| push_nal(&mut data, nal)),
                }
            }
        }
        for nal in nals {
            if !keyframe || !(is_type(nal, NAL_SPS) || is_type(nal, NAL_PPS)) {
                push_nal(&mut data, nal);
            }
        }
        self.started = true;
        out.push(AccessUnit {
            pts: self.time.pts(picture.timestamp, self.clock_rate),
            data,
            keyframe,
            discontinuity: std::mem::take(&mut self.lost),
        });
    }
}

/// Whether the NAL units can be all of a picture, for one joined mid-stream:
/// it begins with something other than a later slice. A slice starts at the
/// first macroblock when the first bit of its `first_mb_in_slice` is set.
fn begins_whole(nals: &[Vec<u8>]) -> bool {
    match nals.first() {
        Some(nal) if matches!(nal[0] & 0x1f, NAL_SLICE | NAL_IDR) => {
            nal.get(1).is_some_and(|byte| byte & 0x80 != 0)
        }
        Some(_) => true,
        None => false,
    }
}

fn push_nal(data: &mut Vec<u8>, nal: &[u8]) {
    data.extend_from_slice(&START_CODE);
    data.extend_from_slice(nal);
}

/// Extends the 32-bit RTP timestamp past its wrap-around, counting from the
/// first one.
#[derive(Debug, Default)]
struct Clock {
    /// Ticks since the first timestamp, and the last timestamp seen. `None`
    /// until the first timestamp, and again after a [`rebase`](Self::rebase).
    extended: i64,
    last: Option<u32>,
}

impl Clock {
    /// Prepares for a next timestamp from an unrelated clock, as after the
    /// camera restarts its stream. It lands one tick after the last one, so
    /// that time keeps moving forward.
    fn rebase(&mut self) {
        self.extended += 1;
        self.last = None;
    }

    fn pts(&mut self, timestamp: u32, clock_rate: u32) -> Duration {
        let last = self.last.unwrap_or(timestamp);
        // A signed difference, so a timestamp slightly before the last one
        // (a picture shown out of decoding order) does not jump forward.
        self.extended += i64::from(timestamp.wrapping_sub(last) as i32);
        self.last = Some(timestamp);
        let ticks = u64::try_from(self.extended).unwrap_or(0);
        let rate = u64::from(clock_rate);
        Duration::new(ticks / rate, ((ticks % rate) * 1_000_000_000 / rate) as u32)
    }
}

/// Cameras differ on the padding and trailing bits of `sprop-parameter-sets`.
const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// The NAL units of a `sprop-parameter-sets` parameter in an `a=fmtp` value.
fn sprop_parameter_sets(fmtp: &str) -> Vec<Vec<u8>> {
    let Some(value) = fmtp.split(';').find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("sprop-parameter-sets")
            .then_some(value)
    }) else {
        return Vec::new();
    };
    value
        .split(',')
        .filter_map(|set| {
            let nal = LENIENT_BASE64.decode(set.trim()).ok()?;
            (!nal.is_empty()).then_some(nal)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x42, 0x00, 0x1f, 0x95, 0xa8, 0x14, 0x01, 0x6e, 0x81];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10, 0xff, 0xfe, 0xf6];
    const P: &[u8] = &[0x41, 0x9a, 0x24, 0x6c, 0x41, 0xff];
    const SDP_FMTP: &str = "packetization-mode=1;profile-level-id=42001f;\
        sprop-parameter-sets=Z0IAH5WoFAFugQ==,aM48gA==";

    fn track(fmtp: Option<&str>) -> Track {
        Track {
            index: 0,
            kind: MediaKind::Video,
            payload_type: 96,
            encoding: "H264".into(),
            clock_rate: 90_000,
            channels: None,
            fmtp: fmtp.map(str::to_owned),
            control: String::new(),
        }
    }

    /// Builds the packets of a stream with consecutive sequence numbers.
    struct Source {
        sequence: u16,
        track: usize,
    }

    impl Source {
        fn new(sequence: u16) -> Self {
            Self { sequence, track: 0 }
        }

        fn packet(&mut self, timestamp: u32, marker: bool, payload: Vec<u8>) -> Packet {
            let sequence_number = self.sequence;
            self.sequence = self.sequence.wrapping_add(1);
            Packet {
                track: self.track,
                payload_type: 96,
                sequence_number,
                timestamp,
                ssrc: 7,
                marker,
                payload,
            }
        }

        fn single(&mut self, timestamp: u32, nal: &[u8]) -> Packet {
            self.packet(timestamp, true, nal.to_vec())
        }

        /// A NAL unit split into fragments of `size` bytes.
        fn fragments(&mut self, timestamp: u32, nal: &[u8], size: usize) -> Vec<Packet> {
            let chunks: Vec<_> = nal[1..].chunks(size).collect();
            let last = chunks.len() - 1;
            chunks
                .iter()
                .enumerate()
                .map(|(index, chunk)| {
                    let indicator = (nal[0] & 0xe0) | NAL_FU_A;
                    let header = (nal[0] & 0x1f)
                        | if index == 0 { 0x80 } else { 0 }
                        | if index == last { 0x40 } else { 0 };
                    let mut payload = vec![indicator, header];
                    payload.extend_from_slice(chunk);
                    self.packet(timestamp, index == last, payload)
                })
                .collect()
        }
    }

    fn stap(nals: &[&[u8]]) -> Vec<u8> {
        let mut payload = vec![NAL_STAP_A];
        for nal in nals {
            payload.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            payload.extend_from_slice(nal);
        }
        payload
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|nal| [&START_CODE[..], nal].concat())
            .collect()
    }

    fn push_all(depacketizer: &mut Depacketizer, packets: &[Packet]) -> Vec<AccessUnit> {
        packets
            .iter()
            .flat_map(|packet| depacketizer.push(packet))
            .collect()
    }

    #[test]
    fn reads_parameter_sets_from_the_description() {
        let depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let parameters = depacketizer.parameters().unwrap();
        assert_eq!(parameters.sps[0] & 0x1f, NAL_SPS);
        assert_eq!(parameters.pps[0] & 0x1f, NAL_PPS);
        assert!(
            Depacketizer::new(&track(None))
                .unwrap()
                .parameters()
                .is_none()
        );
    }

    #[test]
    fn rejects_other_tracks() {
        let mut other = track(None);
        other.encoding = "H265".into();
        assert!(Depacketizer::new(&other).unwrap_err().is_unsupported());
        let mut audio = track(None);
        audio.kind = MediaKind::Audio;
        assert!(Depacketizer::new(&audio).is_err());
    }

    #[test]
    fn emits_single_nal_pictures_in_annex_b_with_timestamps() {
        let mut depacketizer = Depacketizer::new(&track(None)).unwrap();
        let mut source = Source::new(65534);
        let packets = [
            source.packet(9000, false, SPS.to_vec()),
            source.packet(9000, false, PPS.to_vec()),
            source.single(9000, IDR),
            source.single(12000, P),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].data, annex_b(&[SPS, PPS, IDR]));
        assert!(units[0].keyframe && !units[0].discontinuity);
        assert_eq!(units[0].pts, Duration::ZERO);
        assert_eq!(units[1].data, annex_b(&[P]));
        assert!(!units[1].keyframe);
        assert_eq!(units[1].pts, Duration::from_nanos(33_333_333));
        assert_eq!(depacketizer.parameters().unwrap().sps, SPS);
    }

    #[test]
    fn splits_aggregated_and_fragmented_nal_units() {
        let mut depacketizer = Depacketizer::new(&track(None)).unwrap();
        let mut source = Source::new(1);
        let mut packets = vec![source.packet(0, false, stap(&[SPS, PPS]))];
        packets.extend(source.fragments(0, IDR, 3));
        packets.extend(source.fragments(3000, P, 2));
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].data, annex_b(&[SPS, PPS, IDR]));
        assert_eq!(units[1].data, annex_b(&[P]));
    }

    #[test]
    fn keyframes_carry_the_description_parameters() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let parameters = depacketizer.parameters().unwrap();
        let mut source = Source::new(0);
        let units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        assert_eq!(
            units[0].data,
            annex_b(&[&parameters.sps, &parameters.pps, IDR])
        );
        // A stream that announces only one of them gets the other.
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let packets = [source.packet(0, false, SPS.to_vec()), source.single(0, IDR)];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units[0].data, annex_b(&[SPS, &parameters.pps, IDR]));
    }

    #[test]
    fn waits_for_the_first_keyframe_with_parameters() {
        let mut depacketizer = Depacketizer::new(&track(None)).unwrap();
        let mut source = Source::new(0);
        // Delta pictures and a keyframe the stream gave no parameters for.
        let early = [source.single(0, P), source.single(3000, IDR)];
        assert!(push_all(&mut depacketizer, &early).is_empty());
        let later = [
            source.packet(6000, false, stap(&[SPS, PPS])),
            source.single(6000, IDR),
            source.single(9000, P),
        ];
        let units = push_all(&mut depacketizer, &later);
        assert_eq!(units.len(), 2);
        assert!(units[0].keyframe && !units[1].keyframe);
        assert_eq!(units[0].pts, Duration::ZERO);
    }

    #[test]
    fn emits_a_picture_whose_marker_is_missing_at_the_next_timestamp() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let packets = [
            source.packet(0, false, IDR.to_vec()),
            source.packet(3000, false, P.to_vec()),
            source.packet(6000, false, P.to_vec()),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 2);
        assert!(!units[1].discontinuity);
    }

    #[test]
    fn a_lost_fragment_drops_its_picture_and_flags_the_next() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let mut units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        let mut fragments = source.fragments(3000, P, 2);
        assert_eq!(fragments.len(), 3);
        fragments.remove(1);
        units.extend(push_all(&mut depacketizer, &fragments));
        assert_eq!(units.len(), 1);
        let after = [source.single(6000, P)];
        let next = push_all(&mut depacketizer, &after);
        assert_eq!(next.len(), 1);
        assert!(next[0].discontinuity);
        let last = push_all(&mut depacketizer, &[source.single(9000, P)]);
        assert!(!last[0].discontinuity);
    }

    #[test]
    fn whole_lost_pictures_are_a_discontinuity() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(10);
        let mut units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        source.single(3000, P);
        // Whether the lost packets were all of one picture or began the next
        // cannot be told, so the picture after a gap is dropped too.
        let after = [source.single(6000, P), source.single(9000, P)];
        units.extend(push_all(&mut depacketizer, &after));
        assert_eq!(units.len(), 2);
        assert!(units[1].discontinuity);
        assert_eq!(units[1].pts, Duration::from_secs_f64(9000.0 / 90_000.0));
    }

    #[test]
    fn drops_duplicate_and_late_packets() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(100);
        let first = source.single(0, IDR);
        let second = source.single(3000, P);
        let mut units = push_all(&mut depacketizer, &[first.clone(), second.clone()]);
        units.extend(push_all(&mut depacketizer, &[second, first]));
        assert_eq!(units.len(), 2);
        assert!(units.iter().all(|unit| !unit.discontinuity));
    }

    #[test]
    fn a_new_ssrc_is_a_discontinuity() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(5);
        let mut units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        let mut restarted = Source::new(900).single(3000, P);
        restarted.ssrc = 8;
        units.extend(depacketizer.push(&restarted));
        assert_eq!(units.len(), 2);
        assert!(units[1].discontinuity);
    }

    #[test]
    fn malformed_payloads_do_not_emit_pictures() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let truncated = vec![NAL_STAP_A, 0x00, 0x20, 0x41, 0x00];
        let packets = [
            source.single(0, IDR),
            source.packet(3000, true, truncated),
            source.packet(6000, true, vec![NAL_FU_A, 0x01, 0x00]),
            source.packet(9000, true, Vec::new()),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 1);
    }

    #[test]
    fn timestamps_continue_past_the_wrap() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let start = u32::MAX - 2999;
        let packets = [
            source.single(start, IDR),
            source.single(start.wrapping_add(90_000), P),
            source.single(start.wrapping_add(180_000), P),
        ];
        let units = push_all(&mut depacketizer, &packets);
        let pts: Vec<_> = units.iter().map(|unit| unit.pts).collect();
        assert_eq!(
            pts,
            [
                Duration::ZERO,
                Duration::from_secs(1),
                Duration::from_secs(2)
            ]
        );
    }

    #[test]
    fn ignores_other_tracks() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        source.track = 1;
        assert!(depacketizer.push(&source.single(0, IDR)).is_empty());
    }

    #[test]
    fn access_unit_delimiters_stay_first() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let aud: &[u8] = &[0x09, 0xf0];
        let packets = [source.packet(0, false, aud.to_vec()), source.single(0, IDR)];
        let units = push_all(&mut depacketizer, &packets);
        let parameters = depacketizer.parameters().unwrap();
        assert_eq!(
            units[0].data,
            annex_b(&[aud, &parameters.sps, &parameters.pps, IDR])
        );
    }

    #[test]
    fn a_lost_first_packet_drops_the_picture_it_started() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let mut units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        source.packet(3000, false, P.to_vec());
        let second = source.single(3000, P);
        let next = source.single(6000, P);
        units.extend(push_all(&mut depacketizer, &[second, next]));
        assert_eq!(units.len(), 2);
        assert!(units[1].discontinuity);
        assert_eq!(units[1].pts, Duration::from_nanos(66_666_666));
    }

    #[test]
    fn a_lost_slice_of_the_first_keyframe_does_not_start_the_stream() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        assert!(depacketizer.push(&source.single(0, P)).is_empty());
        source.packet(3000, false, IDR.to_vec());
        let rest = source.single(3000, IDR);
        assert!(depacketizer.push(&rest).is_empty());
        assert!(depacketizer.push(&source.single(6000, P)).is_empty());
    }

    #[test]
    fn a_large_jump_in_sequence_numbers_is_a_loss_not_a_stall() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(1000);
        let mut units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        source.sequence = 40_000;
        units.extend(push_all(
            &mut depacketizer,
            &[
                source.single(3000, P),
                source.single(6000, P),
                source.single(9000, P),
            ],
        ));
        assert_eq!(units.len(), 3);
        assert!(units[1].discontinuity && !units[2].discontinuity);
    }

    #[test]
    fn late_packets_are_dropped_across_the_sequence_wrap() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(65534);
        let packets = [
            source.single(0, IDR),
            source.single(3000, P),
            source.single(6000, P),
        ];
        let mut units = push_all(&mut depacketizer, &packets);
        units.extend(depacketizer.push(&packets[1]));
        units.extend(depacketizer.push(&packets[0]));
        assert_eq!(units.len(), 3);
        assert!(units.iter().all(|unit| !unit.discontinuity));
    }

    #[test]
    fn a_new_ssrc_continues_the_clock() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(5);
        let mut units = push_all(&mut depacketizer, &[source.single(2_000_000_000, IDR)]);
        let mut restarted = Source::new(900);
        let mut first = restarted.single(100, IDR);
        first.ssrc = 8;
        let mut second = restarted.single(3100, P);
        second.ssrc = 8;
        units.extend(push_all(&mut depacketizer, &[first, second]));
        assert_eq!(units.len(), 3);
        // Time moves on from the old stream by a tick, whatever the new clock.
        assert_eq!(units[1].pts, Duration::from_nanos(11_111));
        assert_eq!(units[2].pts, Duration::from_nanos(33_344_444));
    }

    #[test]
    fn reserved_and_nested_nal_types_are_rejected() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let mut units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        for (timestamp, nal) in [
            (3000, &[0xe1, 0x01][..]),
            (6000, &[0x00, 0x01]),
            (9000, &[0x1c, 0x1c, 0x01]),
        ] {
            units.extend(push_all(
                &mut depacketizer,
                &[source.packet(timestamp, true, nal.to_vec())],
            ));
        }
        assert_eq!(units.len(), 1);
        let next = depacketizer.push(&source.single(12_000, P));
        assert!(next[0].discontinuity);
    }

    #[test]
    fn a_picture_over_the_nal_limit_is_dropped() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let mut units = Vec::new();
        for _ in 0..=MAX_NALS {
            units.extend(depacketizer.push(&source.packet(0, false, vec![0x06, 0x01])));
        }
        units.extend(depacketizer.push(&source.single(0, IDR)));
        assert!(units.is_empty());
    }

    #[test]
    fn dropped_pictures_do_not_change_the_parameters() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let before = depacketizer.parameters().unwrap();
        let mut source = Source::new(0);
        let mut fragments = source.fragments(0, IDR, 2);
        fragments.remove(1);
        let packets = [
            source.packet(0, false, SPS.to_vec()),
            fragments.remove(0),
            fragments.remove(0),
        ];
        assert!(push_all(&mut depacketizer, &packets).is_empty());
        assert_eq!(depacketizer.parameters().unwrap(), before);
    }

    #[test]
    fn a_new_timestamp_ends_a_fragment_in_progress() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let mut units = push_all(&mut depacketizer, &[source.single(0, IDR)]);
        let start = source.packet(3000, false, vec![0x5c, 0x81, 0x9a]);
        units.extend(depacketizer.push(&start));
        units.extend(depacketizer.push(&source.single(6000, P)));
        assert_eq!(units.len(), 2);
        assert_eq!(units[1].data, annex_b(&[P]));
        assert!(units[1].discontinuity);
    }

    #[test]
    fn flush_ends_the_last_picture() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        assert!(
            depacketizer
                .push(&source.packet(0, false, IDR.to_vec()))
                .is_empty()
        );
        assert_eq!(depacketizer.flush().len(), 1);
        assert!(depacketizer.flush().is_empty());
    }

    #[test]
    fn a_stream_joined_in_a_later_slice_does_not_start() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(100);
        // The second slice of an IDR: its first_mb_in_slice is not 0.
        let later_slice = [0x65, 0x04, 0x84, 0x00];
        assert!(
            depacketizer
                .push(&source.single(0, &later_slice))
                .is_empty()
        );
    }

    #[test]
    fn parameter_sets_may_lack_padding() {
        let fmtp = "sprop-parameter-sets=Z0IAH5WoFAFugQ,aM48gA";
        let depacketizer = Depacketizer::new(&track(Some(fmtp))).unwrap();
        assert!(depacketizer.parameters().is_some());
    }

    #[test]
    fn other_payload_types_are_ignored() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let mut packet = source.single(0, IDR);
        packet.payload_type = 97;
        assert!(depacketizer.push(&packet).is_empty());
    }
}
