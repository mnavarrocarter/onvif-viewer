//! The few EBML primitives a Matroska writer needs: element IDs, variable
//! length sizes and the element encodings. Elements are built in memory,
//! because the writer only needs to know a size once the children are done.

/// Element IDs of the Matroska elements this writer uses. An ID keeps its
/// length marker bits, so it is written as is.
pub(crate) mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const EBML_VERSION: u32 = 0x4286;
    pub const EBML_READ_VERSION: u32 = 0x42F7;
    pub const EBML_MAX_ID_LENGTH: u32 = 0x42F2;
    pub const EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const DOC_TYPE_VERSION: u32 = 0x4287;
    pub const DOC_TYPE_READ_VERSION: u32 = 0x4285;
    pub const VOID: u32 = 0xEC;

    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMECODE_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const MUXING_APP: u32 = 0x4D80;
    pub const WRITING_APP: u32 = 0x5741;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_LACING: u32 = 0x9C;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const SEEK_PRE_ROLL: u32 = 0x56BB;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const CHANNELS: u32 = 0x9F;
    pub const BIT_DEPTH: u32 = 0x6264;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const CLUSTER_TIMECODE: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
}

/// The size field that means "unknown", as eight bytes. A reader plays a
/// segment that has it until the end of the file.
pub(crate) const UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

/// The bytes of an element ID.
pub(crate) fn id_bytes(id: u32) -> Vec<u8> {
    let bytes = id.to_be_bytes();
    let skip = bytes.iter().take_while(|byte| **byte == 0).count();
    bytes[skip..].to_vec()
}

/// A size in the fewest bytes it fits, up to eight.
pub(crate) fn size_bytes(size: u64) -> Vec<u8> {
    // All ones in a length class means "unknown", so a size needs one more
    // bit than its value does.
    let mut length = 1;
    while length < 8 && size >= (1 << (7 * length)) - 1 {
        length += 1;
    }
    fixed_size_bytes(size, length)
}

/// A size in exactly `length` bytes, which lets a writer patch it in place.
pub(crate) fn fixed_size_bytes(size: u64, length: usize) -> Vec<u8> {
    debug_assert!((1..=8).contains(&length) && size < (1 << (7 * length)) - 1);
    let value = size | (1 << (7 * length));
    value.to_be_bytes()[8 - length..].to_vec()
}

/// An element with a payload that is already encoded.
pub(crate) fn element(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = id_bytes(id);
    bytes.extend(size_bytes(payload.len() as u64));
    bytes.extend_from_slice(payload);
    bytes
}

/// An element made of the children, which are already encoded.
pub(crate) fn master(id: u32, children: &[Vec<u8>]) -> Vec<u8> {
    element(id, &children.concat())
}

/// An unsigned integer in the fewest bytes it fits.
pub(crate) fn uint(id: u32, value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let skip = bytes.iter().take_while(|byte| **byte == 0).count().min(7);
    element(id, &bytes[skip..])
}

/// An unsigned integer in all eight bytes, so that it can be patched.
pub(crate) fn uint64(id: u32, value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

/// A 64-bit float, which is the encoding of every float here.
pub(crate) fn float(id: u32, value: f64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

pub(crate) fn string(id: u32, value: &str) -> Vec<u8> {
    element(id, value.as_bytes())
}

/// A Void element that takes `total` bytes (at least two) including its own
/// header. It reserves room that is overwritten later.
pub(crate) fn void(total: usize) -> Vec<u8> {
    debug_assert!(total >= 2);
    // One byte of ID, then a size field of one byte, or of two when the
    // padding does not fit in a one-byte size.
    let (length, size_length) = if total - 2 < 127 {
        (total - 2, 1)
    } else {
        (total - 3, 2)
    };
    let mut bytes = id_bytes(id::VOID);
    bytes.extend(fixed_size_bytes(length as u64, size_length));
    bytes.resize(total, 0);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_the_fewest_bytes_and_never_mean_unknown() {
        assert_eq!(size_bytes(0), [0x80]);
        assert_eq!(size_bytes(126), [0xFE]);
        // 127 would read as the unknown size in one byte.
        assert_eq!(size_bytes(127), [0x40, 0x7F]);
        assert_eq!(size_bytes(300), [0x41, 0x2C]);
        assert_eq!(size_bytes((1 << 14) - 2).len(), 2);
        assert_eq!(size_bytes((1 << 14) - 1).len(), 3);
        assert_eq!(fixed_size_bytes(5, 8), [0x01, 0, 0, 0, 0, 0, 0, 5]);
    }

    #[test]
    fn integers_and_ids_are_minimal() {
        assert_eq!(uint(id::TRACK_TYPE, 0), [0x83, 0x81, 0x00]);
        assert_eq!(uint(id::TRACK_TYPE, 256), [0x83, 0x82, 1, 0]);
        assert_eq!(id_bytes(id::TIMECODE_SCALE), [0x2A, 0xD7, 0xB1]);
        assert_eq!(id_bytes(id::EBML), [0x1A, 0x45, 0xDF, 0xA3]);
    }

    #[test]
    fn void_fills_exactly() {
        for total in [2, 3, 20, 128, 129, 300] {
            assert_eq!(void(total).len(), total);
        }
    }
}
