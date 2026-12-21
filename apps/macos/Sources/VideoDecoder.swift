import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// A flag set from VideoToolbox threads and read by the decoder.
private final class Flag: @unchecked Sendable {
    private let lock = NSLock()
    private var value = false
    func set() { lock.lock(); value = true; lock.unlock() }
    func take() -> Bool { lock.lock(); defer { lock.unlock() }; let old = value; value = false; return old }
}

/// Decodes the core's encoded pictures with VideoToolbox into IOSurface-backed
/// `CVPixelBuffer`s, which the renderer shows without a CPU copy.
///
/// `setParameters` and `decode` are meant to be called from the stream's
/// callback thread, one at a time and in order; `invalidate` may be called from
/// any thread (it waits for a running call).
final class VideoDecoder: @unchecked Sendable {
    /// Called on a VideoToolbox thread for each decoded picture.
    typealias FrameHandler = @Sendable (CVPixelBuffer, CMTime) -> Void

    enum Failure: Error, Equatable {
        /// No decoder can be created for the stream, so retrying cannot help.
        case unsupported(String)
    }

    private let lock = NSLock()
    private let onFrame: FrameHandler
    private let onFailure: @Sendable (Failure) -> Void

    private var session: VTDecompressionSession?
    private var format: CMVideoFormatDescription?
    private var parameters: ParameterSets?
    private var waitingForKeyframe = true
    private var invalidated = false
    private var hardware: Bool?
    private var consecutiveFailures = 0
    private var failureReported = false
    private let resync = Flag()

    /// Whether the session's decoder is hardware accelerated; nil before the
    /// first session exists.
    var usingHardwareDecoder: Bool? {
        lock.lock()
        defer { lock.unlock() }
        return hardware
    }

    init(onFrame: @escaping FrameHandler, onFailure: @escaping @Sendable (Failure) -> Void) {
        self.onFrame = onFrame
        self.onFailure = onFailure
    }

    deinit { invalidate() }

    /// Takes the parameter sets the core delivers before the first frame of a
    /// connection and whenever the camera changes them.
    func setParameters(_ new: ParameterSets) {
        lock.lock()
        defer { lock.unlock() }
        guard !invalidated else { return }
        if parameters != new {
            parameters = new
            format = nil  // rebuilt for the next keyframe
            // Pictures that follow refer to the new sets: start from a keyframe.
            waitingForKeyframe = true
        }
    }

    func decode(annexB bytes: [UInt8], pts: Int64, keyframe: Bool, discontinuity: Bool) {
        lock.lock()
        defer { lock.unlock() }
        guard !invalidated, let codec = parameters?.codec else { return }

        // Lost data, or an error VideoToolbox reported after the call returned:
        // wait for a picture a decoder can start from.
        if resync.take() { waitingForKeyframe = true }
        if discontinuity && !keyframe { waitingForKeyframe = true }
        if waitingForKeyframe && !keyframe { return }
        guard let picture = AnnexB.toLengthPrefixed(bytes, codec: codec) else { return }
        let isRandomAccess = keyframe || picture.hasRandomAccessSlice

        // A keyframe carries its parameter sets; a change there (a new
        // resolution) needs a new format description.
        if isRandomAccess, var current = parameters {
            var changed = false
            if let sps = picture.sps, sps != current.sps { current.sps = sps; changed = true }
            if let pps = picture.pps, pps != current.pps { current.pps = pps; changed = true }
            if let vps = picture.vps, vps != current.vps { current.vps = vps; changed = true }
            if changed {
                parameters = current
                format = nil
            }
        }

        do {
            if format == nil {
                format = try parameters?.makeFormatDescription()
            }
            guard let format else { return }
            try ensureSession(for: format)
        } catch {
            // Parameter sets that do not make a format description: wait for the
            // next keyframe, which may carry good ones.
            format = nil
            waitingForKeyframe = true
            consecutiveFailures += 1
            if consecutiveFailures >= 3 && !failureReported {
                // Retrying is not helping: tell the UI instead of leaving it on "Connecting…".
                failureReported = true
                onFailure(.unsupported("This video could not be decoded."))
            }
            return
        }
        consecutiveFailures = 0
        guard let session, let format, let sample = makeSampleBuffer(picture.sample, format: format, pts: pts) else { return }
        waitingForKeyframe = false

        let handler = onFrame
        let resync = self.resync
        var flags = VTDecodeInfoFlags()
        let status = VTDecompressionSessionDecodeFrame(
            session, sampleBuffer: sample, flags: [._EnableAsynchronousDecompression],
            infoFlagsOut: &flags
        ) { status, info, image, pts, _ in
            if status == noErr, let image {
                handler(image, pts)
            } else {
                // A broken reference chain: skip to the next keyframe.
                resync.set()
            }
        }
        if status != noErr {
            // The session broke (for example after sleep): rebuild it at the next keyframe.
            teardownSession()
            waitingForKeyframe = true
        }
    }

    /// Stops decoding and releases the session. Pictures still in flight are
    /// delivered before this returns; none after.
    func invalidate() {
        lock.lock()
        defer { lock.unlock() }
        invalidated = true
        teardownSession()
    }

    // MARK: - Session

    private func ensureSession(for format: CMVideoFormatDescription) throws {
        if let session, VTDecompressionSessionCanAcceptFormatDescription(session, formatDescription: format) {
            return
        }
        teardownSession()
        let attributes: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferMetalCompatibilityKey: true,
            kCVPixelBufferIOSurfacePropertiesKey: [String: Any](),
        ]
        let specification: [CFString: Any] = [
            kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: true
        ]
        var created: VTDecompressionSession?
        let status = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault, formatDescription: format,
            decoderSpecification: specification as CFDictionary,
            imageBufferAttributes: attributes as CFDictionary, outputCallback: nil,
            decompressionSessionOut: &created)
        guard status == noErr, let created else {
            if status == kVTCouldNotFindVideoDecoderErr || status == kVTVideoDecoderUnsupportedDataFormatErr {
                onFailure(.unsupported("This video format cannot be decoded on this Mac."))
            }
            throw ParameterSets.FormatError.osStatus(status)
        }
        VTSessionSetProperty(created, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        var value: CFTypeRef?
        let query = VTSessionCopyProperty(
            created, key: kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
            allocator: kCFAllocatorDefault, valueOut: &value)
        hardware = query == noErr ? (value as? Bool) : nil
        session = created
    }

    private func teardownSession() {
        guard let session else { return }
        VTDecompressionSessionWaitForAsynchronousFrames(session)
        VTDecompressionSessionInvalidate(session)
        self.session = nil
    }

    private func makeSampleBuffer(_ data: Data, format: CMVideoFormatDescription, pts: Int64) -> CMSampleBuffer? {
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: data.count,
            blockAllocator: kCFAllocatorDefault, customBlockSource: nil, offsetToData: 0,
            dataLength: data.count, flags: 0, blockBufferOut: &block) == noErr, let block else { return nil }
        let copied = data.withUnsafeBytes {
            CMBlockBufferReplaceDataBytes(
                with: $0.baseAddress!, blockBuffer: block, offsetIntoDestination: 0, dataLength: data.count)
        }
        guard copied == noErr else { return nil }
        var timing = CMSampleTimingInfo(
            duration: .invalid, presentationTimeStamp: CMTime(value: pts, timescale: 1_000_000),
            decodeTimeStamp: .invalid)
        var size = data.count
        var sample: CMSampleBuffer?
        guard CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: format, sampleCount: 1,
            sampleTimingEntryCount: 1, sampleTimingArray: &timing, sampleSizeEntryCount: 1,
            sampleSizeArray: &size, sampleBufferOut: &sample) == noErr else { return nil }
        return sample
    }
}
