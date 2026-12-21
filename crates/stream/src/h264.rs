//! H.264 depacketization (RFC 6184): which NAL units a camera sends, and how.
//!
//! Every keyframe carries its SPS and PPS in-band, so each one starts a
//! decodable stream by itself, wherever a decoder or a recording joins.
//!
//! Only non-interleaved packetization is read: single NAL unit packets, STAP-A
//! and FU-A. A camera that interleaves (STAP-B, MTAP, FU-B) is not
//! supported, and its pictures are dropped.

use crate::depacketize::{Class, Codec, Format, Payload, Picture, has_recovery_point};

/// NAL unit types, from RFC 6184 and H.264 table 7-1.
const NAL_SLICE: u8 = 1;
const NAL_IDR: u8 = 5;
const NAL_SEI: u8 = 6;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;
const NAL_STAP_A: u8 = 24;
const NAL_FU_A: u8 = 28;

#[derive(Debug)]
pub(crate) struct H264;

impl Format for H264 {
    const CODEC: Codec = Codec::H264;
    const ENCODING: &'static str = "H264";
    const HEADER: usize = 1;
    const SPROP: &'static [&'static str] = &["sprop-parameter-sets"];
    const PARAMETER_SETS: usize = 2;

    fn payload(payload: &[u8]) -> Payload<'_> {
        let Some(&header) = payload.first() else {
            return Payload::Unsupported;
        };
        match header & 0x1f {
            1..=23 => Payload::Single,
            NAL_STAP_A => Payload::Aggregate(&payload[1..]),
            NAL_FU_A => match payload[1..].split_first() {
                Some((&fu, data)) => Payload::Fragment {
                    header: [(header & 0xe0) | (fu & 0x1f), 0],
                    start: fu & 0x80 != 0,
                    end: fu & 0x40 != 0,
                    data,
                },
                None => Payload::Unsupported,
            },
            // STAP-B, MTAPs and FU-B need interleaved packetization, which
            // cameras do not use over RTSP.
            _ => Payload::Unsupported,
        }
    }

    fn valid(nal: &[u8]) -> bool {
        // Packetization types and the forbidden bit never belong in a NAL
        // unit of a picture.
        let kind = nal[0] & 0x1f;
        nal[0] & 0x80 == 0 && kind != 0 && kind < NAL_STAP_A
    }

    fn classify(nal: &[u8]) -> Class {
        match nal.first().map(|header| header & 0x1f) {
            Some(NAL_SPS) => Class::Parameter(0),
            Some(NAL_PPS) => Class::Parameter(1),
            Some(NAL_AUD) => Class::Delimiter,
            Some(NAL_IDR) => Class::Picture(Picture::Idr),
            Some(NAL_SLICE) => Class::Picture(Picture::Other),
            Some(NAL_SEI) if has_recovery_point(&nal[1..]) => Class::RecoveryPoint,
            _ => Class::Other,
        }
    }

    /// A slice starts at the first macroblock when the first bit of its
    /// `first_mb_in_slice` is set.
    fn begins_picture(nal: &[u8]) -> bool {
        nal.get(1).is_some_and(|byte| byte & 0x80 != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::depacketize::MAX_NALS;
    use crate::{AccessUnit, Depacketizer, MediaKind, Packet, Track};
    use std::time::Duration;

    const START_CODE: [u8; 4] = [0, 0, 0, 1];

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
        other.encoding = "VP8".into();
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

    /// A recovery point SEI: payload type 6, one byte of payload.
    const RECOVERY: &[u8] = &[0x06, 0x06, 0x01, 0xc4, 0x80];
    /// An SEI with user data only.
    const USER_DATA: &[u8] = &[0x06, 0x05, 0x02, 0xaa, 0xbb, 0x80];

    #[test]
    fn a_recovery_point_starts_a_stream_without_idr_pictures() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let parameters = depacketizer.parameters().unwrap();
        let mut source = Source::new(0);
        // A camera that refreshes gradually: no IDR, only recovery points.
        let packets = [
            source.single(0, P),
            source.packet(3000, false, USER_DATA.to_vec()),
            source.single(3000, P),
            source.packet(6000, false, RECOVERY.to_vec()),
            source.single(6000, P),
            source.single(9000, P),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 2);
        let sps_pps = [&parameters.sps[..], &parameters.pps[..]];
        assert_eq!(
            units[0].data,
            annex_b(&[sps_pps[0], sps_pps[1], RECOVERY, P])
        );
        assert!(units[0].keyframe);
        assert_eq!(units[0].parameters, Some(parameters));
        assert_eq!(units[0].pts, Duration::ZERO);
        assert!(!units[1].keyframe);
        assert_eq!(units[1].parameters, None);
    }

    #[test]
    fn a_recovery_point_needs_parameter_sets_to_start() {
        let mut depacketizer = Depacketizer::new(&track(None)).unwrap();
        let mut source = Source::new(0);
        let packets = [
            source.packet(0, false, RECOVERY.to_vec()),
            source.single(0, P),
        ];
        assert!(push_all(&mut depacketizer, &packets).is_empty());
    }

    #[test]
    fn an_empty_packet_is_not_a_loss() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let packets = [
            source.packet(0, false, Vec::new()),
            source.packet(0, false, IDR.to_vec()),
            source.packet(0, false, Vec::new()),
            source.packet(0, true, P.to_vec()),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 1);
        assert!(!units[0].discontinuity);
    }

    #[test]
    fn other_sei_messages_do_not_start_a_stream() {
        let mut depacketizer = Depacketizer::new(&track(Some(SDP_FMTP))).unwrap();
        let mut source = Source::new(0);
        let packets = [
            source.packet(0, false, USER_DATA.to_vec()),
            source.single(0, P),
        ];
        assert!(push_all(&mut depacketizer, &packets).is_empty());
    }
}
