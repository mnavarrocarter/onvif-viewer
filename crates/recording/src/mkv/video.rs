//! H.264 and H.265 for Matroska: Annex-B pictures become length-prefixed
//! ones, and the parameter sets become the `avcC` or `hvcC` record that is
//! the track's CodecPrivate.

use super::Error;

/// The size of the length that precedes each NAL unit in a block. Four bytes
/// is what `avcC` and `hvcC` below announce.
const LENGTH_SIZE: usize = 4;

/// A video codec the muxer stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    fn nal_type(self, nal: &[u8]) -> u8 {
        match self {
            Self::H264 => nal[0] & 0x1F,
            Self::H265 => (nal[0] >> 1) & 0x3F,
        }
    }

    fn is_access_unit_delimiter(self, nal: &[u8]) -> bool {
        match self {
            Self::H264 => self.nal_type(nal) == 9,
            Self::H265 => self.nal_type(nal) == 35,
        }
    }
}

/// The parameter sets that configure a video decoder, as raw NAL units
/// without start codes, and what the muxer reads from them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoConfig {
    codec: VideoCodec,
    width: u32,
    height: u32,
    private: Vec<u8>,
}

impl VideoConfig {
    /// A configuration from the parameter sets, as the stream crate's
    /// `Parameters` has them. H.265 needs a `vps`; H.264 does not have one.
    pub fn new(
        codec: VideoCodec,
        vps: Option<Vec<u8>>,
        sps: Vec<u8>,
        pps: Vec<u8>,
    ) -> Result<Self, Error> {
        let invalid = |message| Error::InvalidConfig(message);
        let too_long = |nal: &[u8]| nal.len() > usize::from(u16::MAX);
        if sps.len() < 4 || pps.is_empty() {
            return Err(invalid("The video parameter sets are empty."));
        }
        if too_long(&sps) || too_long(&pps) || vps.as_deref().is_some_and(too_long) {
            return Err(invalid("A video parameter set is too long."));
        }
        let (width, height, private) = match codec {
            VideoCodec::H264 => {
                if vps.is_some() {
                    return Err(invalid("H.264 has no video parameter set."));
                }
                if sps[0] & 0x1F != 7 || pps[0] & 0x1F != 8 {
                    return Err(invalid(
                        "The H.264 parameter sets are not an SPS and a PPS.",
                    ));
                }
                let info =
                    parse_h264_sps(&sps).ok_or_else(|| invalid("The H.264 SPS cannot be read."))?;
                (info.width, info.height, avcc(&info, &sps, &pps))
            }
            VideoCodec::H265 => {
                let vps = vps
                    .as_deref()
                    .filter(|vps| !vps.is_empty())
                    .ok_or_else(|| invalid("H.265 needs a video parameter set."))?;
                if (vps[0] >> 1) & 0x3F != 32
                    || (sps[0] >> 1) & 0x3F != 33
                    || (pps[0] >> 1) & 0x3F != 34
                {
                    return Err(invalid(
                        "The H.265 parameter sets are not a VPS, an SPS and a PPS.",
                    ));
                }
                let info =
                    parse_h265_sps(&sps).ok_or_else(|| invalid("The H.265 SPS cannot be read."))?;
                (info.width, info.height, hvcc(&info, vps, &sps, &pps))
            }
        };
        if width == 0 || height == 0 {
            return Err(invalid("The video has no picture size."));
        }
        Ok(Self {
            codec,
            width,
            height,
            private,
        })
    }

    /// A configuration from the parameter sets in an Annex-B picture, which
    /// is where a keyframe has them.
    pub fn from_annex_b(codec: VideoCodec, data: &[u8]) -> Result<Self, Error> {
        let (mut vps, mut sps, mut pps) = (None, None, None);
        for nal in annex_b_nals(data) {
            let slot = match (codec, codec.nal_type(nal)) {
                (VideoCodec::H265, 32) => &mut vps,
                (VideoCodec::H264, 7) | (VideoCodec::H265, 33) => &mut sps,
                (VideoCodec::H264, 8) | (VideoCodec::H265, 34) => &mut pps,
                _ => continue,
            };
            slot.get_or_insert_with(|| nal.to_vec());
        }
        match (sps, pps) {
            (Some(sps), Some(pps)) => Self::new(codec, vps, sps, pps),
            _ => Err(Error::InvalidConfig("The picture has no parameter sets.")),
        }
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// The picture size in pixels, after cropping.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn codec_id(&self) -> &'static str {
        match self.codec {
            VideoCodec::H264 => "V_MPEG4/ISO/AVC",
            VideoCodec::H265 => "V_MPEGH/ISO/HEVC",
        }
    }

    /// The CodecPrivate: an `avcC` or `hvcC` record.
    pub(crate) fn codec_private(&self) -> &[u8] {
        &self.private
    }

    /// An Annex-B picture as the length-prefixed NAL units of a block. Access
    /// unit delimiters are left out, because the block already is a unit.
    /// Parameter sets stay where the encoder put them, so that a decoder that
    /// meets different ones still follows.
    pub(crate) fn to_length_prefixed(&self, data: &[u8]) -> Result<Vec<u8>, Error> {
        let mut out = Vec::with_capacity(data.len() + 16);
        for nal in annex_b_nals(data) {
            if self.codec.is_access_unit_delimiter(nal) {
                continue;
            }
            let length = u32::try_from(nal.len())
                .map_err(|_| Error::InvalidFrame("A NAL unit is too long."))?;
            out.extend_from_slice(&length.to_be_bytes());
            out.extend_from_slice(nal);
        }
        if out.is_empty() {
            return Err(Error::InvalidFrame("The picture has no NAL units."));
        }
        debug_assert_eq!(LENGTH_SIZE, 4);
        Ok(out)
    }
}

/// The NAL units of an Annex-B stream, without their start codes. A start code
/// is three bytes, or four with a leading zero; the zero bytes before one,
/// and after the last NAL unit, belong to no NAL unit, because none ends in a
/// zero byte. Bytes before the first start code are not NAL units.
pub(crate) fn annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start = None;
    let mut index = 0;
    while index + 3 <= data.len() {
        if data[index..index + 3] == [0, 0, 1] {
            if let Some(start) = start {
                push_nal(&mut nals, &data[start..index]);
            }
            start = Some(index + 3);
            index += 3;
        } else {
            index += 1;
        }
    }
    if let Some(start) = start {
        push_nal(&mut nals, &data[start..]);
    }
    nals
}

fn push_nal<'a>(nals: &mut Vec<&'a [u8]>, mut nal: &'a [u8]) {
    while let [rest @ .., 0] = nal {
        nal = rest;
    }
    if !nal.is_empty() {
        nals.push(nal);
    }
}

/// The RBSP of a NAL unit's payload: the bytes without the emulation
/// prevention bytes (`00 00 03`).
fn rbsp(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Reads bits, most significant first. Reading past the end fails, which
/// makes a truncated SPS an error instead of a panic.
struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.position / 8)?;
        let bit = (byte >> (7 - self.position % 8)) & 1;
        self.position += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        debug_assert!(count <= 32);
        let mut value = 0u64;
        for _ in 0..count {
            value = (value << 1) | u64::from(self.bit()?);
        }
        u32::try_from(value).ok()
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.position += count;
        (self.position <= self.data.len() * 8).then_some(())
    }

    /// An unsigned Exp-Golomb code.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        let rest = if zeros == 0 { 0 } else { self.bits(zeros)? };
        u32::try_from((1u64 << zeros) - 1 + u64::from(rest)).ok()
    }

    /// A signed Exp-Golomb code. Only its length matters here.
    fn se(&mut self) -> Option<()> {
        self.ue().map(|_| ())
    }
}

/// What the muxer takes from an H.264 SPS.
struct H264Info {
    profile: u8,
    compatibility: u8,
    level: u8,
    chroma_format: u8,
    luma_depth: u8,
    chroma_depth: u8,
    width: u32,
    height: u32,
}

fn parse_h264_sps(sps: &[u8]) -> Option<H264Info> {
    let rbsp = rbsp(&sps[1..]);
    let mut bits = Bits::new(&rbsp);
    let profile = bits.bits(8)? as u8;
    let compatibility = bits.bits(8)? as u8;
    let level = bits.bits(8)? as u8;
    bits.ue()?; // seq_parameter_set_id
    let (mut chroma_format, mut luma_depth, mut chroma_depth) = (1, 8, 8);
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format = bits.ue()?;
        if chroma_format > 3 {
            return None;
        }
        if chroma_format == 3 {
            bits.bit()?; // separate_colour_plane_flag
        }
        luma_depth = 8u32.checked_add(bits.ue()?)?;
        chroma_depth = 8u32.checked_add(bits.ue()?)?;
        bits.bit()?; // qpprime_y_zero_transform_bypass_flag
        if bits.bit()? == 1 {
            for list in 0..if chroma_format == 3 { 12 } else { 8 } {
                if bits.bit()? == 1 {
                    skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.ue()?; // log2_max_frame_num_minus4
    match bits.ue()? {
        0 => {
            bits.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            bits.bit()?; // delta_pic_order_always_zero_flag
            bits.se()?;
            bits.se()?;
            for _ in 0..bits.ue()? {
                bits.se()?;
            }
        }
        _ => {}
    }
    bits.ue()?; // max_num_ref_frames
    bits.bit()?; // gaps_in_frame_num_value_allowed_flag
    let width_in_macroblocks = bits.ue()?.checked_add(1)?;
    let height_in_map_units = bits.ue()?.checked_add(1)?;
    let frame_mbs_only = bits.bit()?;
    if frame_mbs_only == 0 {
        bits.bit()?; // mb_adaptive_frame_field_flag
    }
    bits.bit()?; // direct_8x8_inference_flag
    let (mut left, mut right, mut top, mut bottom) = (0, 0, 0, 0);
    if bits.bit()? == 1 {
        left = bits.ue()?;
        right = bits.ue()?;
        top = bits.ue()?;
        bottom = bits.ue()?;
    }
    let (unit_x, unit_y) = crop_units(chroma_format);
    let unit_y = unit_y * (2 - frame_mbs_only);
    let width = width_in_macroblocks
        .checked_mul(16)?
        .checked_sub(unit_x.checked_mul(left.checked_add(right)?)?)?;
    let height = height_in_map_units
        .checked_mul(16 * (2 - frame_mbs_only))?
        .checked_sub(unit_y.checked_mul(top.checked_add(bottom)?)?)?;
    Some(H264Info {
        profile,
        compatibility,
        level,
        chroma_format: chroma_format as u8,
        luma_depth: bit_depth(luma_depth)?,
        chroma_depth: bit_depth(chroma_depth)?,
        width,
        height,
    })
}

/// A bit depth the `avcC` and `hvcC` records can state: they have three bits
/// for the depth minus eight.
fn bit_depth(depth: u32) -> Option<u8> {
    u8::try_from(depth)
        .ok()
        .filter(|depth| (8..=15).contains(depth))
}

/// The size of a cropping unit for the chroma format (0 is monochrome).
fn crop_units(chroma_format: u32) -> (u32, u32) {
    match chroma_format {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    }
}

fn skip_scaling_list(bits: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            // delta_scale: a signed Exp-Golomb code, whose value is needed.
            let code = i64::from(bits.ue()?);
            let delta = if code % 2 == 1 {
                (code + 1) / 2
            } else {
                -(code / 2)
            };
            next = (last + delta + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

/// The `avcC` record (ISO/IEC 14496-15) with one SPS and one PPS.
fn avcc(info: &H264Info, sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = vec![
        1,
        info.profile,
        info.compatibility,
        info.level,
        0xFC | (LENGTH_SIZE as u8 - 1),
        0xE0 | 1,
    ];
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    // FFmpeg's rule: every profile but Baseline, Main and Extended.
    if !matches!(info.profile, 66 | 77 | 88) {
        out.push(0xFC | info.chroma_format);
        out.push(0xF8 | (info.luma_depth - 8));
        out.push(0xF8 | (info.chroma_depth - 8));
        out.push(0);
    }
    out
}

/// What the muxer takes from an H.265 SPS.
struct H265Info {
    profile_space: u8,
    tier: u8,
    profile: u8,
    compatibility: u32,
    constraints: [u8; 6],
    level: u8,
    max_sub_layers: u8,
    temporal_id_nesting: u8,
    chroma_format: u8,
    luma_depth: u8,
    chroma_depth: u8,
    width: u32,
    height: u32,
}

fn parse_h265_sps(sps: &[u8]) -> Option<H265Info> {
    let rbsp = rbsp(sps.get(2..)?);
    let mut bits = Bits::new(&rbsp);
    bits.bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = bits.bits(3)?;
    let temporal_id_nesting = bits.bit()? as u8;
    // profile_tier_level
    let profile_space = bits.bits(2)? as u8;
    let tier = bits.bit()? as u8;
    let profile = bits.bits(5)? as u8;
    let compatibility = bits.bits(32)?;
    let mut constraints = [0; 6];
    for byte in &mut constraints {
        *byte = bits.bits(8)? as u8;
    }
    let level = bits.bits(8)? as u8;
    let mut profile_present = [false; 8];
    let mut level_present = [false; 8];
    for index in 0..max_sub_layers_minus1 as usize {
        profile_present[index] = bits.bit()? == 1;
        level_present[index] = bits.bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        bits.skip(2 * (8 - max_sub_layers_minus1 as usize))?;
    }
    for index in 0..max_sub_layers_minus1 as usize {
        if profile_present[index] {
            bits.skip(88)?;
        }
        if level_present[index] {
            bits.skip(8)?;
        }
    }
    bits.ue()?; // sps_seq_parameter_set_id
    let chroma_format = bits.ue()?;
    if chroma_format > 3 {
        return None;
    }
    if chroma_format == 3 {
        bits.bit()?; // separate_colour_plane_flag
    }
    let coded_width = bits.ue()?;
    let coded_height = bits.ue()?;
    let (mut left, mut right, mut top, mut bottom) = (0, 0, 0, 0);
    if bits.bit()? == 1 {
        left = bits.ue()?;
        right = bits.ue()?;
        top = bits.ue()?;
        bottom = bits.ue()?;
    }
    let luma_depth = 8u32.checked_add(bits.ue()?)?;
    let chroma_depth = 8u32.checked_add(bits.ue()?)?;
    let (unit_x, unit_y) = crop_units(chroma_format);
    let width = coded_width.checked_sub(unit_x.checked_mul(left.checked_add(right)?)?)?;
    let height = coded_height.checked_sub(unit_y.checked_mul(top.checked_add(bottom)?)?)?;
    Some(H265Info {
        profile_space,
        tier,
        profile,
        compatibility,
        constraints,
        level,
        max_sub_layers: max_sub_layers_minus1 as u8 + 1,
        temporal_id_nesting,
        chroma_format: chroma_format as u8,
        luma_depth: bit_depth(luma_depth)?,
        chroma_depth: bit_depth(chroma_depth)?,
        width,
        height,
    })
}

/// The `hvcC` record (ISO/IEC 14496-15) with one VPS, one SPS and one PPS.
fn hvcc(info: &H265Info, vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = vec![
        1,
        (info.profile_space << 6) | (info.tier << 5) | info.profile,
    ];
    out.extend_from_slice(&info.compatibility.to_be_bytes());
    out.extend_from_slice(&info.constraints);
    out.push(info.level);
    out.extend_from_slice(&(0xF000u16).to_be_bytes()); // min_spatial_segmentation_idc
    out.push(0xFC); // parallelismType
    out.push(0xFC | info.chroma_format);
    out.push(0xF8 | (info.luma_depth - 8));
    out.push(0xF8 | (info.chroma_depth - 8));
    out.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate
    // constantFrameRate, numTemporalLayers, temporalIdNested, lengthSizeMinusOne
    out.push(
        (info.max_sub_layers << 3) | (info.temporal_id_nesting << 2) | (LENGTH_SIZE as u8 - 1),
    );
    out.push(3);
    for (kind, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        out.push(0x80 | kind); // array_completeness
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 0,
        ];
        assert_eq!(
            annex_b_nals(&data),
            [&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4]]
        );
        assert!(annex_b_nals(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn removes_emulation_prevention() {
        assert_eq!(rbsp(&[1, 0, 0, 3, 1, 0, 0, 3]), [1, 0, 0, 1, 0, 0]);
    }

    #[test]
    fn reads_exp_golomb_codes() {
        // 1 | 010 | 011 | 00100 | 00101
        let mut bits = Bits::new(&[0b1010_0110, 0b0100_0010, 0b1000_0000]);
        let values: Vec<_> = (0..5).map(|_| bits.ue().unwrap()).collect();
        assert_eq!(values, [0, 1, 2, 3, 4]);
        assert!(Bits::new(&[0]).ue().is_none());
    }

    #[test]
    fn rejects_truncated_parameter_sets() {
        assert!(parse_h264_sps(&[0x67, 0x42, 0xC0]).is_none());
        assert!(parse_h265_sps(&[0x42, 0x01, 0x01]).is_none());
    }

    /// Bits of an SPS head: High profile, then the given Exp-Golomb values.
    fn high_profile_sps(codes: &[u32]) -> Vec<u8> {
        let mut bits: Vec<bool> = Vec::new();
        for code in codes {
            let value = u64::from(*code) + 1;
            let length = 64 - value.leading_zeros() as usize;
            bits.extend(std::iter::repeat_n(false, length - 1));
            bits.extend((0..length).rev().map(|bit| (value >> bit) & 1 == 1));
        }
        let mut sps = vec![0x67, 100, 0, 10];
        sps.extend(bits.chunks(8).map(|chunk| {
            (0..8).fold(0u8, |byte, index| {
                (byte << 1) | u8::from(chunk.get(index).copied().unwrap_or(false))
            })
        }));
        sps
    }

    #[test]
    fn a_huge_bit_depth_is_an_error_and_not_an_overflow() {
        // sps id 0, 4:2:0, then a bit depth that does not add to eight.
        for depth in [u32::MAX - 1, u32::MAX - 7, 8, 100] {
            assert!(parse_h264_sps(&high_profile_sps(&[0, 1, depth, 0])).is_none());
        }
    }

    #[test]
    fn reads_the_h264_sps_of_a_camera() {
        // sprop-parameter-sets of tests/fixtures/h264-refresh.sdp: 160x120.
        let sps = base64(b"Z0LACtoKEflwEQAAAwABAAADABQPEiagAA==");
        let pps = base64(b"aM4CXIA=");
        let config = VideoConfig::new(VideoCodec::H264, None, sps, pps).unwrap();
        assert_eq!(config.size(), (160, 120));
        // avcC: version, then the profile, compatibility and level of the SPS.
        assert_eq!(&config.codec_private()[..4], [1, 0x42, 0xC0, 0x0A]);
    }

    fn base64(text: &[u8]) -> Vec<u8> {
        let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let (mut accumulator, mut count) = (0u32, 0);
        for byte in text.iter().take_while(|byte| **byte != b'=') {
            accumulator = (accumulator << 6) | table.iter().position(|t| t == byte).unwrap() as u32;
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((accumulator >> count) as u8);
                accumulator &= (1 << count) - 1;
            }
        }
        out
    }

    #[test]
    fn converts_to_length_prefixed_without_delimiters() {
        let config = VideoConfig {
            codec: VideoCodec::H264,
            width: 1,
            height: 1,
            private: vec![],
        };
        let data = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x65, 1, 2, 3];
        assert_eq!(
            config.to_length_prefixed(&data).unwrap(),
            [0, 0, 0, 4, 0x65, 1, 2, 3]
        );
        assert!(config.to_length_prefixed(&[1, 2]).is_err());
    }
}
