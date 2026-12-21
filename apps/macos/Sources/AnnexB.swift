import CoreMedia
import Foundation

/// The video codecs the core delivers.
enum VideoCodec: Equatable {
    case h264
    case h265
}

/// The parameter sets a decoder needs, as raw NAL units without start codes.
struct ParameterSets: Equatable {
    var codec: VideoCodec
    var vps: Data?
    var sps: Data
    var pps: Data

    enum FormatError: Error, Equatable {
        case missingParameterSet
        case osStatus(OSStatus)
    }

    /// The format description VideoToolbox needs. Samples must use 4-byte
    /// length prefixes (see `AnnexB.toLengthPrefixed`).
    func makeFormatDescription() throws -> CMVideoFormatDescription {
        guard !sps.isEmpty, !pps.isEmpty else { throw FormatError.missingParameterSet }
        var sets = [sps, pps]
        if codec == .h265 {
            guard let vps, !vps.isEmpty else { throw FormatError.missingParameterSet }
            sets.insert(vps, at: 0)
        }
        var description: CMVideoFormatDescription?
        var status: OSStatus = -1
        // Keep each set's bytes alive and addressable for the duration of the call.
        func withPointers(_ index: Int, _ pointers: [UnsafePointer<UInt8>]) {
            if index == sets.count {
                let sizes = sets.map { $0.count }
                status = pointers.withUnsafeBufferPointer { base in
                    sizes.withUnsafeBufferPointer { sizes in
                        switch codec {
                        case .h264:
                            return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                                allocator: kCFAllocatorDefault, parameterSetCount: sets.count,
                                parameterSetPointers: base.baseAddress!, parameterSetSizes: sizes.baseAddress!,
                                nalUnitHeaderLength: 4, formatDescriptionOut: &description)
                        case .h265:
                            return CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                                allocator: kCFAllocatorDefault, parameterSetCount: sets.count,
                                parameterSetPointers: base.baseAddress!, parameterSetSizes: sizes.baseAddress!,
                                nalUnitHeaderLength: 4, extensions: nil, formatDescriptionOut: &description)
                        }
                    }
                }
                return
            }
            sets[index].withUnsafeBytes { raw in
                withPointers(index + 1, pointers + [raw.bindMemory(to: UInt8.self).baseAddress!])
            }
        }
        withPointers(0, [])
        guard status == noErr, let description else { throw FormatError.osStatus(status) }
        return description
    }
}

/// Conversion from the core's Annex-B pictures to what VideoToolbox decodes.
enum AnnexB {
    enum NALKind: Equatable {
        case vps, sps, pps
        /// Slices, SEI and anything else that goes into the sample.
        case other
        /// Units that never go into a sample: they carry no picture data
        /// (parameter sets live in the format description).
        case discard
    }

    /// The byte ranges of the NAL units in an Annex-B buffer, without start
    /// codes and without the zero bytes that precede the next start code.
    static func nalRanges(_ bytes: [UInt8]) -> [Range<Int>] {
        var ranges: [Range<Int>] = []
        var current: Int?
        let count = bytes.count
        func close(at end: Int) {
            guard let start = current else { return }
            var end = end
            while end > start && bytes[end - 1] == 0 { end -= 1 }
            if end > start { ranges.append(start..<end) }
        }
        var i = 0
        while i + 2 < count {
            if bytes[i + 2] > 1 {
                i += 3
            } else if bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
                close(at: i)
                current = i + 3
                i += 3
            } else {
                i += 1
            }
        }
        close(at: count)
        return ranges
    }

    static func kind(of header: UInt8, codec: VideoCodec) -> NALKind {
        switch codec {
        case .h264:
            switch header & 0x1F {
            case 7: return .sps
            case 8: return .pps
            case 9, 10, 11, 12: return .discard  // AUD, end of sequence, end of stream, filler
            default: return .other
            }
        case .h265:
            switch (header >> 1) & 0x3F {
            case 32: return .vps
            case 33: return .sps
            case 34: return .pps
            case 35, 36, 37, 38: return .discard  // AUD, end of sequence, end of bitstream, filler
            default: return .other
            }
        }
    }

    /// Whether a NAL unit is a picture a decoder can start from.
    static func isRandomAccess(header: UInt8, codec: VideoCodec) -> Bool {
        switch codec {
        case .h264: return header & 0x1F == 5
        case .h265: return (16...23).contains((header >> 1) & 0x3F)
        }
    }

    struct Picture: Equatable {
        /// The picture's NAL units, each behind a 4-byte big-endian length.
        var sample: Data
        /// Parameter sets found in the picture itself.
        var vps: Data?
        var sps: Data?
        var pps: Data?
        /// Whether the picture holds an IDR/IRAP slice.
        var hasRandomAccessSlice: Bool
    }

    /// Splits an Annex-B picture, pulls out its parameter sets and re-frames
    /// the rest with length prefixes. Returns nil when no picture data is left.
    static func toLengthPrefixed(_ bytes: [UInt8], codec: VideoCodec) -> Picture? {
        var picture = Picture(sample: Data(), hasRandomAccessSlice: false)
        var sliceCount = 0
        for range in nalRanges(bytes) {
            let header = bytes[range.lowerBound]
            // H.265 NAL headers are two bytes; a one-byte unit is malformed.
            if codec == .h265 && range.count < 2 { continue }
            switch kind(of: header, codec: codec) {
            case .vps: picture.vps = picture.vps ?? Data(bytes[range])
            case .sps: picture.sps = picture.sps ?? Data(bytes[range])
            case .pps: picture.pps = picture.pps ?? Data(bytes[range])
            case .discard: break
            case .other:
                var length = UInt32(range.count).bigEndian
                withUnsafeBytes(of: &length) { picture.sample.append(contentsOf: $0) }
                picture.sample.append(contentsOf: bytes[range])
                sliceCount += 1
                if isRandomAccess(header: header, codec: codec) { picture.hasRandomAccessSlice = true }
            }
        }
        return sliceCount > 0 ? picture : nil
    }
}
