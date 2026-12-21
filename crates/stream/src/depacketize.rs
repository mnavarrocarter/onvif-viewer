//! H.264 and H.265 depacketization (RFC 6184, RFC 7798): RTP packets in,
//! access units out.
//!
//! An [`AccessUnit`] is one encoded picture in **Annex-B** form: NAL units
//! separated by `00 00 00 01` start codes. Annex-B is self-describing, which
//! suits both consumers this crate feeds. Decoders (GStreamer's parsers,
//! VA-API, NVDEC, Android's `MediaCodec`) take it as it is, and muxers convert
//! it to length-prefixed samples in one pass over the start codes, building
//! their `avcC` or `hvcC` box from [`Parameters`].
//!
//! Every keyframe carries its parameter sets in-band (SPS and PPS, plus VPS
//! for H.265), so each one starts a decodable stream by itself, wherever a
//! decoder or a recording joins.
//!
//! # Starting and losing packets
//!
//! No access unit is emitted before the first keyframe whose parameter sets
//! are known, from the camera's description (`sprop-parameter-sets`, or
//! `sprop-vps`, `sprop-sps` and `sprop-pps`) or from the stream itself. That
//! matches what a recording needs, since earlier pictures refer to pictures
//! that were never received.
//!
//! A keyframe is an IDR picture. For H.265 it is any IRAP picture (IDR, CRA
//! or BLA). Cameras that refresh gradually instead of sending IDR pictures
//! mark their refresh points with a recovery point SEI message, and a picture
//! that carries one is a keyframe too, as GStreamer's parsers treat it. A
//! decoder that starts there shows artifacts until the refresh completes, the
//! number of pictures the message announces, which is not read; the caller
//! that cannot show that waits for an IDR picture instead.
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
//! stream ends.
//!
//! Interleaved packetization (decoding order numbers) is not read; cameras do
//! not use it over RTSP.

use crate::{Error, ErrorKind, MediaKind, Packet, Track, h264::H264, h265::H265};
use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use std::time::Duration;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// How far behind the expected sequence number a packet is still taken for a
/// late or duplicate one. Farther back is a camera that restarted its count.
const LATE: u16 = 512;

/// The most NAL units of a picture, bounding what a hostile camera can make
/// the depacketizer hold.
pub(crate) const MAX_NALS: usize = 4096;

/// The largest picture to assemble. A bigger one means the stream is broken.
const MAX_ACCESS_UNIT: usize = 16 * 1024 * 1024;

/// A video codec this crate depacketizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

/// One encoded picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessUnit {
    /// When to present the picture, since the first one this depacketizer
    /// emitted. It is built from the RTP timestamp, which wraps every 13
    /// hours, so it keeps counting past that. RTP carries presentation times
    /// only: a stream with B pictures has pictures whose time is earlier than
    /// the previous one's, and no decoding times. A picture that precedes the
    /// first one emitted in presentation order, such as a leading picture of a
    /// stream that starts at a CRA, is at zero too.
    pub pts: Duration,
    /// The picture's NAL units in Annex-B form. A keyframe begins with its
    /// parameter sets.
    pub data: Vec<u8>,
    /// Whether a decoder can start from the picture: an IDR picture, or for
    /// H.265 any other IRAP picture (CRA, BLA), or a picture that carries a
    /// recovery point SEI message, as cameras that refresh gradually send. A
    /// decoder that starts or resumes at a recovery point may show artifacts
    /// until the refresh completes; only an IDR picture is clean.
    pub keyframe: bool,
    /// Whether data may have been lost since the previous access unit: a
    /// missing packet, a dropped picture or a restarted stream.
    pub discontinuity: bool,
    /// The parameter sets the picture was encoded with, on keyframes. They
    /// are also in `data`. `None` on other pictures; ask
    /// [`Depacketizer::parameters`] for the latest.
    pub parameters: Option<Parameters>,
}

/// The parameter sets that configure the decoder, as raw NAL units without
/// start codes. They are the latest the camera announced, in its description
/// or in a whole picture. A stream that uses several of any kind carries them
/// all in-band in its keyframes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameters {
    pub codec: Codec,
    /// The video parameter set, which only H.265 has.
    pub vps: Option<Vec<u8>>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

/// Turns the RTP packets of one H.264 or H.265 track into access units.
#[derive(Debug)]
pub struct Depacketizer {
    inner: Inner,
}

#[derive(Debug)]
enum Inner {
    H264(Engine<H264>),
    H265(Engine<H265>),
}

impl Depacketizer {
    /// A depacketizer for `track`, which must be H.264 or H.265 video. Its
    /// `sprop-parameter-sets` (H.264) or `sprop-vps`, `sprop-sps` and
    /// `sprop-pps` (H.265) give the parameter sets before the stream does.
    pub fn new(track: &Track) -> Result<Self, Error> {
        if track.kind == MediaKind::Video {
            if track.is_encoding(H264::ENCODING) {
                return Ok(Self {
                    inner: Inner::H264(Engine::new(track)),
                });
            }
            if track.is_encoding(H265::ENCODING) && !interleaved(track) {
                return Ok(Self {
                    inner: Inner::H265(Engine::new(track)),
                });
            }
        }
        Err(Error::new(
            ErrorKind::Unsupported,
            "The track does not carry H.264 or H.265 video.",
        ))
    }

    /// The codec of the track.
    pub fn codec(&self) -> Codec {
        match self.inner {
            Inner::H264(_) => Codec::H264,
            Inner::H265(_) => Codec::H265,
        }
    }

    /// The parameter sets known so far, once all of them are.
    pub fn parameters(&self) -> Option<Parameters> {
        match &self.inner {
            Inner::H264(engine) => engine.parameters(),
            Inner::H265(engine) => engine.parameters(),
        }
    }

    /// Takes the next RTP packet of the track, returning the access units it
    /// completes. Packets of other tracks are ignored.
    pub fn push(&mut self, packet: &Packet) -> Vec<AccessUnit> {
        match &mut self.inner {
            Inner::H264(engine) => engine.push(packet),
            Inner::H265(engine) => engine.push(packet),
        }
    }

    /// Ends the picture being assembled, for when the stream ends and no
    /// later packet will. It is emitted unless it is known to be damaged.
    pub fn flush(&mut self) -> Vec<AccessUnit> {
        match &mut self.inner {
            Inner::H264(engine) => engine.flush(),
            Inner::H265(engine) => engine.flush(),
        }
    }
}

/// Whether an H.265 track announces decoding order numbers in its packets,
/// which this crate does not read, with `sprop-max-don-diff` above zero.
fn interleaved(track: &Track) -> bool {
    track.fmtp.as_deref().is_some_and(|fmtp| {
        fmtp.split(';').any(|parameter| {
            parameter.split_once('=').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case("sprop-max-don-diff")
                    && value.trim().parse::<u32>() != Ok(0)
            })
        })
    })
}

/// How a codec packs NAL units into RTP payloads and which ones matter.
pub(crate) trait Format {
    const CODEC: Codec;
    /// The `a=rtpmap` name of the codec.
    const ENCODING: &'static str;
    /// Bytes in a NAL unit's header.
    const HEADER: usize;
    /// The `a=fmtp` parameters that carry parameter sets.
    const SPROP: &'static [&'static str];
    /// How many kinds of parameter set the decoder needs. [`Class::Parameter`]
    /// numbers them in the order they precede a keyframe.
    const PARAMETER_SETS: usize;

    /// Splits an RTP payload into the NAL units it carries.
    fn payload(payload: &[u8]) -> Payload<'_>;
    /// Whether a NAL unit may be part of a picture.
    fn valid(nal: &[u8]) -> bool;
    fn classify(nal: &[u8]) -> Class;
    /// Whether a picture's first NAL unit begins it, as opposed to carrying a
    /// later part of it, for a stream joined in the middle of a picture.
    fn begins_picture(nal: &[u8]) -> bool;
}

pub(crate) enum Payload<'a> {
    /// The payload is one NAL unit.
    Single,
    /// Several NAL units, each after its 16-bit size.
    Aggregate(&'a [u8]),
    /// A part of a NAL unit. `header` is the header of the whole unit.
    Fragment {
        header: [u8; 2],
        start: bool,
        end: bool,
        data: &'a [u8],
    },
    /// Anything the depacketizer does not take, such as interleaved modes.
    Unsupported,
}

/// What a NAL unit means to the depacketizer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// A parameter set, by its place among the [`Format::PARAMETER_SETS`].
    Parameter(usize),
    /// An access unit delimiter.
    Delimiter,
    /// A coded picture, or a slice of one.
    Picture(Picture),
    /// An SEI message that holds a recovery point.
    RecoveryPoint,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Picture {
    /// An IDR picture, which no later picture refers across.
    Idr,
    /// H.265 clean random access: its leading pictures need pictures before
    /// it, so they cannot be shown when the stream starts there.
    Cra,
    /// H.265 broken link access, whose leading pictures cannot be decoded.
    Bla,
    /// H.265 leading pictures that refer to pictures before their IRAP.
    Rasl,
    /// H.265 leading pictures that can be decoded without them.
    Radl,
    Other,
}

impl Picture {
    fn random_access(self) -> bool {
        matches!(self, Self::Idr | Self::Cra | Self::Bla)
    }
}

#[derive(Debug)]
struct Engine<F> {
    track: usize,
    payload_type: u8,
    clock_rate: u32,
    /// The latest parameter set of each kind.
    sets: Vec<Option<Vec<u8>>>,
    /// The SSRC and next sequence number expected.
    expected: Option<(u32, u16)>,
    /// The picture being assembled.
    current: Assembly,
    /// The fragmented NAL unit being assembled, with its header first.
    fragment: Option<Vec<u8>>,
    /// Packets were lost since the last emitted access unit.
    lost: bool,
    /// A keyframe with parameters has been emitted.
    started: bool,
    /// Leading pictures that cannot be decoded are being dropped.
    skip_leading: bool,
    time: Clock,
    format: std::marker::PhantomData<F>,
}

#[derive(Debug, Default)]
struct Assembly {
    timestamp: u32,
    nals: Vec<Vec<u8>>,
    size: usize,
    damaged: bool,
}

impl Assembly {
    fn is_empty(&self) -> bool {
        self.nals.is_empty() && !self.damaged
    }
}

impl<F: Format> Engine<F> {
    fn new(track: &Track) -> Self {
        let mut engine = Self {
            track: track.index,
            payload_type: track.payload_type,
            clock_rate: track.clock_rate,
            sets: vec![None; F::PARAMETER_SETS],
            expected: None,
            current: Assembly::default(),
            fragment: None,
            lost: false,
            started: false,
            skip_leading: false,
            time: Clock::default(),
            format: std::marker::PhantomData,
        };
        for nal in track
            .fmtp
            .iter()
            .flat_map(|fmtp| F::SPROP.iter().flat_map(|name| sprop(fmtp, name)))
        {
            engine.learn(&nal);
        }
        engine
    }

    fn parameters(&self) -> Option<Parameters> {
        let mut sets = self.sets.iter().cloned().collect::<Option<Vec<_>>>()?;
        let vps = (F::PARAMETER_SETS == 3).then(|| sets.remove(0));
        let [sps, pps] = <[_; 2]>::try_from(sets).ok()?;
        Some(Parameters {
            codec: F::CODEC,
            vps,
            sps,
            pps,
        })
    }

    fn push(&mut self, packet: &Packet) -> Vec<AccessUnit> {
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

    fn flush(&mut self) -> Vec<AccessUnit> {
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
        if payload.is_empty() {
            // Padding or a keep-alive: no NAL unit, and nothing lost.
            return;
        }
        match F::payload(payload) {
            Payload::Single => {
                // A fragment in progress was interrupted by a whole NAL unit.
                self.abandon_fragment();
                self.add(payload.to_vec());
            }
            Payload::Aggregate(mut rest) => {
                self.abandon_fragment();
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
            Payload::Fragment {
                header,
                start,
                end,
                data,
            } => self.fragment(&header[..F::HEADER], start, end, data),
            Payload::Unsupported => self.current.damaged = true,
        }
    }

    fn fragment(&mut self, header: &[u8], start: bool, end: bool, data: &[u8]) {
        if start {
            self.abandon_fragment();
            let mut nal = Vec::with_capacity(header.len() + data.len());
            nal.extend_from_slice(header);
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
        if !F::valid(&nal)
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
        if let Class::Parameter(kind) = F::classify(nal) {
            self.sets[kind] = Some(nal.to_vec());
        }
    }

    /// Ends the picture being assembled, emitting it when it is whole and the
    /// stream has begun.
    fn finish(&mut self, out: &mut Vec<AccessUnit>) {
        let picture = std::mem::take(&mut self.current);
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
        let classes: Vec<Class> = picture.nals.iter().map(|nal| F::classify(nal)).collect();
        for nal in &picture.nals {
            self.learn(nal);
        }
        let coded = classes.iter().find_map(|class| match class {
            Class::Picture(coded) => Some(*coded),
            _ => None,
        });
        let Some(coded) = coded else {
            return;
        };
        let keyframe = classes.iter().any(|class| match class {
            Class::Picture(coded) => coded.random_access(),
            Class::RecoveryPoint => true,
            _ => false,
        });
        let begins_whole = match (classes.first(), picture.nals.first()) {
            (Some(Class::Picture(_)), Some(nal)) => F::begins_picture(nal),
            (Some(_), _) => true,
            _ => false,
        };
        if !self.started && !(keyframe && begins_whole) {
            return;
        }
        if self.skip_leading && coded == Picture::Rasl {
            return;
        }
        let mut sets = Vec::with_capacity(F::PARAMETER_SETS);
        if keyframe {
            // Each parameter set the picture lacks is filled in, so that it
            // stands alone.
            for (kind, stored) in self.sets.iter().enumerate() {
                let Some(stored) = stored else {
                    return;
                };
                sets.push((kind, stored));
            }
        }
        match coded {
            Picture::Bla => self.skip_leading = true,
            // Its leading pictures need what came before it, unless that was lost.
            Picture::Cra => self.skip_leading = !self.started || self.lost,
            Picture::Idr | Picture::Other => self.skip_leading = false,
            Picture::Rasl | Picture::Radl => {}
        }

        let mut data = Vec::with_capacity(picture.size + F::PARAMETER_SETS * START_CODE.len());
        let mut nals = picture.nals.iter().zip(&classes).peekable();
        while let Some((nal, _)) = nals.next_if(|(_, class)| **class == Class::Delimiter) {
            push_nal(&mut data, nal);
        }
        // Parameter sets first, in order, as the picture has them or else as
        // they were last seen.
        for (kind, stored) in &sets {
            let mut found = false;
            for (nal, _) in picture
                .nals
                .iter()
                .zip(&classes)
                .filter(|(_, class)| **class == Class::Parameter(*kind))
            {
                push_nal(&mut data, nal);
                found = true;
            }
            if !found {
                push_nal(&mut data, stored);
            }
        }
        for (nal, class) in nals {
            if !keyframe || !matches!(class, Class::Parameter(_)) {
                push_nal(&mut data, nal);
            }
        }
        self.started = true;
        let parameters = if keyframe { self.parameters() } else { None };
        out.push(AccessUnit {
            pts: self.time.pts(picture.timestamp, self.clock_rate),
            data,
            keyframe,
            discontinuity: std::mem::take(&mut self.lost),
            parameters,
        });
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

/// Cameras differ on the padding and trailing bits of `sprop-*` parameters.
const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// The NAL units of the comma-separated parameter `name` in an `a=fmtp` value.
fn sprop(fmtp: &str, name: &str) -> Vec<Vec<u8>> {
    let Some(value) = fmtp.split(';').find_map(|parameter| {
        let (key, value) = parameter.split_once('=')?;
        key.trim().eq_ignore_ascii_case(name).then_some(value)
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

/// Whether an SEI NAL unit, after its header, holds a recovery point message
/// (payload type 6 in H.264 and H.265 alike). Each message is a type and a
/// size, both written as a run of `0xff` bytes and a last one, then the
/// payload.
pub(crate) fn has_recovery_point(sei: &[u8]) -> bool {
    // Emulation prevention bytes, which keep start codes out of NAL units.
    let mut rbsp = Vec::with_capacity(sei.len());
    let mut zeros = 0;
    for &byte in sei {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(byte);
    }
    let mut rest = &rbsp[..];
    // What remains of a message list is the trailing bits, one byte.
    while rest.len() > 1 {
        let Some((kind, after)) = number(rest) else {
            return false;
        };
        let Some((size, after)) = number(after) else {
            return false;
        };
        if size > after.len() {
            return false;
        }
        if kind == 6 && size > 0 {
            return true;
        }
        rest = &after[size..];
    }
    false
}

/// An SEI payload type or size, and what follows it.
fn number(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let run = bytes.iter().take_while(|&&byte| byte == 0xff).count();
    let last = *bytes.get(run)?;
    Some((run * 255 + usize::from(last), &bytes[run + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_recovery_points_among_sei_messages() {
        assert!(has_recovery_point(&[6, 1, 0xc4, 0x80]));
        assert!(has_recovery_point(&[5, 2, 0xaa, 0xbb, 6, 1, 0xc4, 0x80]));
        // The user data holds an emulation prevention byte, not counted.
        assert!(has_recovery_point(&[5, 3, 0, 0, 3, 1, 6, 1, 0xc4, 0x80]));
        // A size written with a run of 0xff bytes: 255 + 1 bytes.
        let mut long = vec![5, 0xff, 1];
        long.extend([0xaa; 256]);
        long.extend([6, 1, 0xc4, 0x80]);
        assert!(has_recovery_point(&long));
    }

    #[test]
    fn rejects_other_and_malformed_sei_messages() {
        assert!(!has_recovery_point(&[]));
        assert!(!has_recovery_point(&[0x80]));
        assert!(!has_recovery_point(&[5, 1, 0xaa, 0x80]));
        // Cut short, or with a size beyond the NAL unit.
        assert!(!has_recovery_point(&[6, 5, 1]));
        assert!(!has_recovery_point(&[6]));
        assert!(!has_recovery_point(&[0xff, 0xff]));
        assert!(!has_recovery_point(&[6, 0, 0x80]));
        // A recovery point that only looks like one inside user data.
        assert!(!has_recovery_point(&[5, 4, 6, 1, 0xc4, 0, 0x80]));
    }
}
