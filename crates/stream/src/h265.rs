//! H.265 depacketization (RFC 7798): which NAL units a camera sends, and how.
//!
//! Every keyframe carries its VPS, SPS and PPS in-band, so each one starts a
//! decodable stream by itself. A keyframe is any IRAP picture: IDR, CRA or
//! BLA. A stream that starts at a CRA or BLA picture drops the RASL pictures
//! that follow it, which refer to pictures the stream never had, as a decoder
//! would.
//!
//! Only packetization without decoding order numbers is read: single NAL unit
//! packets, aggregation packets and fragmentation units. A track whose
//! `sprop-max-don-diff` is above zero, which puts decoding order numbers in its
//! packets, is not supported, and neither are PACI packets: they are dropped.

use crate::depacketize::{Class, Codec, Format, Payload, Picture, has_recovery_point};

/// NAL unit types, from RFC 7798 and H.265 table 7-1.
const NAL_RADL_N: u8 = 6;
const NAL_RADL_R: u8 = 7;
const NAL_RASL_N: u8 = 8;
const NAL_RASL_R: u8 = 9;
const NAL_BLA_W_LP: u8 = 16;
const NAL_BLA_N_LP: u8 = 18;
const NAL_IDR_W_RADL: u8 = 19;
const NAL_IDR_N_LP: u8 = 20;
const NAL_CRA: u8 = 21;
const NAL_VPS: u8 = 32;
const NAL_SPS: u8 = 33;
const NAL_PPS: u8 = 34;
const NAL_AUD: u8 = 35;
const NAL_PREFIX_SEI: u8 = 39;
const NAL_AP: u8 = 48;
const NAL_FU: u8 = 49;

fn kind(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |header| (header >> 1) & 0x3f)
}

#[derive(Debug)]
pub(crate) struct H265;

impl Format for H265 {
    const CODEC: Codec = Codec::H265;
    const ENCODING: &'static str = "H265";
    const HEADER: usize = 2;
    const SPROP: &'static [&'static str] = &["sprop-vps", "sprop-sps", "sprop-pps"];
    const PARAMETER_SETS: usize = 3;

    fn payload(payload: &[u8]) -> Payload<'_> {
        let [first, second, rest @ ..] = payload else {
            return Payload::Unsupported;
        };
        match kind(payload) {
            0..NAL_AP => Payload::Single,
            NAL_AP => Payload::Aggregate(rest),
            NAL_FU => match rest.split_first() {
                Some((&fu, data)) => Payload::Fragment {
                    header: [(first & 0x81) | ((fu & 0x3f) << 1), *second],
                    start: fu & 0x80 != 0,
                    end: fu & 0x40 != 0,
                    data,
                },
                None => Payload::Unsupported,
            },
            // PACI packets and the unspecified types.
            _ => Payload::Unsupported,
        }
    }

    fn valid(nal: &[u8]) -> bool {
        // Packetization types and the forbidden bit never belong in a NAL
        // unit of a picture, and `nuh_temporal_id_plus1` is never zero.
        matches!(nal, [first, second, ..]
            if first & 0x80 == 0 && kind(nal) < NAL_AP && second & 0x07 != 0)
    }

    fn classify(nal: &[u8]) -> Class {
        match kind(nal) {
            NAL_VPS => Class::Parameter(0),
            NAL_SPS => Class::Parameter(1),
            NAL_PPS => Class::Parameter(2),
            NAL_AUD => Class::Delimiter,
            0..=5 => Class::Picture(Picture::Other),
            NAL_RADL_N | NAL_RADL_R => Class::Picture(Picture::Radl),
            NAL_RASL_N | NAL_RASL_R => Class::Picture(Picture::Rasl),
            NAL_BLA_W_LP..=NAL_BLA_N_LP => Class::Picture(Picture::Bla),
            NAL_IDR_W_RADL | NAL_IDR_N_LP => Class::Picture(Picture::Idr),
            NAL_CRA => Class::Picture(Picture::Cra),
            NAL_PREFIX_SEI if has_recovery_point(nal.get(2..).unwrap_or_default()) => {
                Class::RecoveryPoint
            }
            _ => Class::Other,
        }
    }

    /// The first bit after the header of a slice segment is
    /// `first_slice_segment_in_pic_flag`.
    fn begins_picture(nal: &[u8]) -> bool {
        nal.get(2).is_some_and(|byte| byte & 0x80 != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccessUnit, Depacketizer, MediaKind, Packet, Track};
    use base64::Engine as _;
    use std::time::Duration;

    const START_CODE: [u8; 4] = [0, 0, 0, 1];

    /// A NAL unit of `kind` in the base layer, with the given payload.
    fn nal(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut nal = vec![kind << 1, 0x01];
        nal.extend_from_slice(payload);
        nal
    }

    // The first slice segment flag is the top bit of the first payload byte.
    fn vps() -> Vec<u8> {
        nal(NAL_VPS, &[0x0c, 0x01, 0xff])
    }
    fn sps() -> Vec<u8> {
        nal(NAL_SPS, &[0x01, 0x01, 0x60])
    }
    fn pps() -> Vec<u8> {
        nal(NAL_PPS, &[0xc1, 0x72])
    }
    fn idr() -> Vec<u8> {
        nal(NAL_IDR_W_RADL, &[0x80, 0x10, 0xfe, 0x22])
    }
    fn cra() -> Vec<u8> {
        nal(NAL_CRA, &[0x80, 0x10, 0xfe, 0x23])
    }
    fn bla() -> Vec<u8> {
        nal(NAL_BLA_W_LP, &[0x80, 0x10, 0xfe, 0x24])
    }
    fn rasl() -> Vec<u8> {
        nal(NAL_RASL_R, &[0x80, 0x11, 0x42])
    }
    fn radl() -> Vec<u8> {
        nal(NAL_RADL_R, &[0x80, 0x11, 0x43])
    }
    fn trail() -> Vec<u8> {
        nal(1, &[0x80, 0x12, 0x44, 0x45])
    }
    /// A prefix SEI with a recovery point.
    fn recovery() -> Vec<u8> {
        nal(NAL_PREFIX_SEI, &[0x06, 0x01, 0xc4, 0x80])
    }

    fn fmtp() -> String {
        let encode = |nal: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(nal);
        format!(
            "sprop-vps={}; sprop-sps={}; sprop-pps={}",
            encode(vps()),
            encode(sps()),
            encode(pps())
        )
    }

    fn track(fmtp: Option<&str>) -> Track {
        Track {
            index: 0,
            kind: MediaKind::Video,
            payload_type: 96,
            encoding: "H265".into(),
            clock_rate: 90_000,
            channels: None,
            fmtp: fmtp.map(str::to_owned),
            control: String::new(),
        }
    }

    struct Source(u16);

    impl Source {
        fn packet(&mut self, timestamp: u32, marker: bool, payload: Vec<u8>) -> Packet {
            let sequence_number = self.0;
            self.0 = self.0.wrapping_add(1);
            Packet {
                track: 0,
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

        fn fragments(&mut self, timestamp: u32, nal: &[u8], size: usize) -> Vec<Packet> {
            let chunks: Vec<_> = nal[2..].chunks(size).collect();
            let last = chunks.len() - 1;
            chunks
                .iter()
                .enumerate()
                .map(|(index, chunk)| {
                    let mut payload = vec![(nal[0] & 0x81) | (NAL_FU << 1), nal[1]];
                    payload.push(
                        ((nal[0] >> 1) & 0x3f)
                            | if index == 0 { 0x80 } else { 0 }
                            | if index == last { 0x40 } else { 0 },
                    );
                    payload.extend_from_slice(chunk);
                    self.packet(timestamp, index == last, payload)
                })
                .collect()
        }
    }

    fn aggregate(nals: &[&[u8]]) -> Vec<u8> {
        let mut payload = vec![NAL_AP << 1, 0x01];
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

    /// One picture per timestamp, at 30 pictures per second.
    fn pictures(depacketizer: &mut Depacketizer, nals: &[Vec<u8>]) -> Vec<AccessUnit> {
        let mut source = Source(0);
        let packets: Vec<_> = nals
            .iter()
            .enumerate()
            .map(|(index, nal)| source.single(index as u32 * 3000, nal))
            .collect();
        push_all(depacketizer, &packets)
    }

    #[test]
    fn reads_parameter_sets_from_the_description() {
        let fmtp = fmtp();
        let depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let parameters = depacketizer.parameters().unwrap();
        assert_eq!(parameters.codec, Codec::H265);
        assert_eq!(parameters.vps, Some(vps()));
        assert_eq!((parameters.sps, parameters.pps), (sps(), pps()));
        // One missing is as good as none.
        let partial = fmtp.replace("sprop-vps", "sprop-other");
        let depacketizer = Depacketizer::new(&track(Some(&partial))).unwrap();
        assert!(depacketizer.parameters().is_none());
    }

    #[test]
    fn splits_single_aggregated_and_fragmented_nal_units() {
        let mut depacketizer = Depacketizer::new(&track(None)).unwrap();
        let (vps, sps, pps, idr, trail) = (vps(), sps(), pps(), idr(), trail());
        let mut source = Source(65535);
        let mut packets = vec![source.packet(0, false, aggregate(&[&vps, &sps]))];
        packets.push(source.packet(0, false, pps.clone()));
        packets.extend(source.fragments(0, &idr, 2));
        packets.push(source.single(3000, &trail));
        packets.extend(source.fragments(6000, &trail, 3));
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 3);
        assert_eq!(units[0].data, annex_b(&[&vps, &sps, &pps, &idr]));
        assert!(units[0].keyframe && !units[0].discontinuity);
        assert_eq!(units[0].parameters.as_ref().unwrap().vps, Some(vps));
        assert_eq!(units[1].data, annex_b(&[&trail]));
        assert_eq!(units[1].pts, Duration::from_nanos(33_333_333));
        assert!(!units[1].keyframe && units[1].parameters.is_none());
        assert_eq!(units[2].data, annex_b(&[&trail]));
        assert_eq!(units[2].pts, Duration::from_nanos(66_666_666));
    }

    #[test]
    fn a_fragment_keeps_the_layer_and_temporal_ids() {
        let mut depacketizer = Depacketizer::new(&track(None)).unwrap();
        let mut idr = idr();
        idr[0] |= 0x01;
        idr[1] = 0x0b;
        let mut source = Source(0);
        let mut packets = vec![source.packet(0, false, aggregate(&[&vps(), &sps(), &pps()]))];
        packets.extend(source.fragments(0, &idr, 2));
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units[0].data, annex_b(&[&vps(), &sps(), &pps(), &idr]));
    }

    #[test]
    fn keyframes_carry_the_description_parameters() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let units = pictures(&mut depacketizer, &[idr()]);
        assert_eq!(units[0].data, annex_b(&[&vps(), &sps(), &pps(), &idr()]));
        assert_eq!(units[0].parameters, depacketizer.parameters());
    }

    #[test]
    fn a_new_parameter_set_in_a_keyframe_replaces_the_old_one() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let newer = nal(NAL_SPS, &[0x02, 0x02, 0x61]);
        let units = pictures(&mut depacketizer, &[idr()]);
        assert_eq!(units.len(), 1);
        let mut source = Source(1);
        let packets = [
            source.packet(9000, false, newer.clone()),
            source.single(9000, &cra()),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units[0].data, annex_b(&[&vps(), &newer, &pps(), &cra()]));
        assert_eq!(depacketizer.parameters().unwrap().sps, newer);
    }

    #[test]
    fn waits_for_an_irap_picture_with_parameters() {
        let mut depacketizer = Depacketizer::new(&track(None)).unwrap();
        // Pictures before any keyframe, then a keyframe without a VPS.
        let units = pictures(&mut depacketizer, &[trail(), sps(), pps(), idr()]);
        assert!(units.is_empty());
        let mut source = Source(100);
        assert!(
            depacketizer
                .push(&source.single(30_000, &trail()))
                .is_empty()
        );
        // The VPS arrives, and the next keyframe starts the stream.
        let packets = [
            source.packet(33_000, false, vps()),
            source.single(33_000, &idr()),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 1);
        assert!(units[0].keyframe);
    }

    #[test]
    fn a_stream_joined_in_a_later_slice_does_not_start() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        // first_slice_segment_in_pic_flag is clear.
        let later = nal(NAL_IDR_W_RADL, &[0x00, 0x10, 0xfe]);
        assert!(pictures(&mut depacketizer, &[later]).is_empty());
    }

    #[test]
    fn every_irap_type_is_a_keyframe() {
        for irap in [bla(), cra(), idr(), nal(NAL_IDR_N_LP, &[0x80, 0x01])] {
            let fmtp = fmtp();
            let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
            let units = pictures(&mut depacketizer, &[irap.clone(), trail()]);
            assert_eq!(units.len(), 2);
            assert!(units[0].keyframe && !units[1].keyframe);
            assert_eq!(units[0].data, annex_b(&[&vps(), &sps(), &pps(), &irap]));
        }
    }

    #[test]
    fn starting_at_a_cra_drops_the_pictures_that_need_earlier_ones() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let units = pictures(
            &mut depacketizer,
            &[
                cra(),
                rasl(),
                radl(),
                rasl(),
                trail(),
                rasl(),
                cra(),
                rasl(),
            ],
        );
        let kept: Vec<_> = units.iter().map(|unit| unit.data.clone()).collect();
        // Leading RASL pictures go until the first trailing picture; the
        // second CRA is mid-stream, so its RASL picture is decodable.
        assert_eq!(
            kept,
            vec![
                annex_b(&[&vps(), &sps(), &pps(), &cra()]),
                annex_b(&[&radl()]),
                annex_b(&[&trail()]),
                annex_b(&[&rasl()]),
                annex_b(&[&vps(), &sps(), &pps(), &cra()]),
                annex_b(&[&rasl()]),
            ]
        );
        // Dropping them is not losing data.
        assert!(units.iter().all(|unit| !unit.discontinuity));
        // Time still counts the dropped pictures.
        assert_eq!(units[1].pts, Duration::from_nanos(66_666_666));
    }

    #[test]
    fn a_broken_link_drops_the_pictures_that_need_earlier_ones() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let units = pictures(&mut depacketizer, &[idr(), trail(), bla(), rasl(), trail()]);
        assert_eq!(units.len(), 4);
        assert!(units[2].keyframe);
        assert_eq!(units[3].data, annex_b(&[&trail()]));
    }

    #[test]
    fn a_recovery_point_starts_a_stream_without_irap_pictures() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let mut source = Source(0);
        let packets = [
            source.single(0, &trail()),
            source.packet(3000, false, recovery()),
            source.single(3000, &trail()),
            source.single(6000, &trail()),
        ];
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 2);
        assert!(units[0].keyframe && !units[1].keyframe);
        assert_eq!(
            units[0].data,
            annex_b(&[&vps(), &sps(), &pps(), &recovery(), &trail()])
        );
    }

    #[test]
    fn a_lost_fragment_drops_its_picture_and_flags_the_next() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let mut source = Source(0);
        let mut packets = source.fragments(0, &idr(), 2);
        packets.extend(source.fragments(3000, &trail(), 2));
        packets.remove(1);
        packets.extend(source.fragments(6000, &idr(), 2));
        let units = push_all(&mut depacketizer, &packets);
        // The first keyframe was damaged, so the stream starts at the next.
        assert_eq!(units.len(), 1);
        assert!(units[0].keyframe && units[0].discontinuity);
    }

    #[test]
    fn unsupported_and_malformed_payloads_do_not_emit_pictures() {
        let fmtp = fmtp();
        let mut source = Source(0);
        let bad = [
            // A PACI packet.
            vec![50 << 1, 0x01, 0, 0, 0],
            // A zero temporal id.
            vec![NAL_IDR_W_RADL << 1, 0x00, 0x80],
            // The forbidden bit.
            vec![0x80 | (NAL_IDR_W_RADL << 1), 0x01, 0x80],
            // Too short to have a header.
            vec![NAL_IDR_W_RADL << 1],
            // An aggregation packet that overruns, and one with a stray byte.
            vec![NAL_AP << 1, 0x01, 0x00, 0x09, 0x01],
            [aggregate(&[&idr()]), vec![0]].concat(),
            // A fragmentation unit without its header, and a nested one.
            vec![NAL_FU << 1, 0x01],
            aggregate(&[&[NAL_FU << 1, 0x01, 0x80, 0x00]]),
        ];
        for payload in bad {
            let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
            assert!(
                depacketizer
                    .push(&source.packet(0, true, payload))
                    .is_empty()
            );
        }
    }

    #[test]
    fn rejects_tracks_with_decoding_order_numbers() {
        for (fmtp, supported) in [
            ("sprop-max-don-diff=0", true),
            ("sprop-max-don-diff=2", false),
            ("sprop-sps=Qg==; sprop-max-don-diff = 1", false),
        ] {
            let result = Depacketizer::new(&track(Some(fmtp)));
            assert_eq!(result.is_ok(), supported, "{fmtp}");
        }
    }

    #[test]
    fn a_cra_after_a_loss_drops_the_pictures_that_may_need_what_was_lost() {
        let fmtp = fmtp();
        let mut depacketizer = Depacketizer::new(&track(Some(&fmtp))).unwrap();
        let mut source = Source(0);
        let mut packets = vec![source.single(0, &idr())];
        // A picture never arrives, which the next one shows, and is dropped.
        source.packet(3000, true, trail());
        packets.push(source.single(6000, &trail()));
        packets.push(source.single(9000, &cra()));
        packets.push(source.single(12_000, &rasl()));
        packets.push(source.single(15_000, &trail()));
        let units = push_all(&mut depacketizer, &packets);
        assert_eq!(units.len(), 3);
        assert!(units[1].keyframe && units[1].discontinuity);
        assert_eq!(units[2].data, annex_b(&[&trail()]));
    }

    #[test]
    fn rejects_other_tracks() {
        let mut other = track(None);
        other.encoding = "VP9".into();
        assert!(Depacketizer::new(&other).unwrap_err().is_unsupported());
        assert_eq!(
            Depacketizer::new(&track(None)).unwrap().codec(),
            Codec::H265
        );
    }
}
