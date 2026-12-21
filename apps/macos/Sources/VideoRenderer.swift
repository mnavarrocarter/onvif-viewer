import AVFoundation
import AppKit
import CoreMedia
import CoreVideo

/// Shows decoded pictures on the GPU. Pixel buffers from VideoToolbox are
/// IOSurface-backed, and `AVSampleBufferDisplayLayer` composites them without a
/// CPU copy. The layer letterboxes (aspect-fit) as the UI spec asks.
final class VideoRenderer: @unchecked Sendable {
    nonisolated(unsafe) let layer = AVSampleBufferDisplayLayer()
    private let queue = DispatchQueue(label: "onvif-viewer.renderer")

    init() {
        layer.videoGravity = .resizeAspect
        layer.backgroundColor = NSColor.black.cgColor
    }

    /// Queues a decoded picture for immediate display. Safe from any thread.
    /// `isCurrent` is checked on the renderer's queue, in order with `clear()`,
    /// so a picture of a session that was detached can never appear after the
    /// clear that follows the detach.
    func show(_ pixelBuffer: CVPixelBuffer, isCurrent: @escaping @Sendable () -> Bool) {
        queue.async { [layer] in
            guard isCurrent() else { return }
            if layer.status == .failed { layer.flush() }
            var format: CMVideoFormatDescription?
            guard CMVideoFormatDescriptionCreateForImageBuffer(
                allocator: kCFAllocatorDefault, imageBuffer: pixelBuffer, formatDescriptionOut: &format) == noErr,
                let format else { return }
            var timing = CMSampleTimingInfo(
                duration: .invalid, presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()),
                decodeTimeStamp: .invalid)
            var sample: CMSampleBuffer?
            guard CMSampleBufferCreateReadyWithImageBuffer(
                allocator: kCFAllocatorDefault, imageBuffer: pixelBuffer, formatDescription: format,
                sampleTiming: &timing, sampleBufferOut: &sample) == noErr, let sample else { return }
            if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
               CFArrayGetCount(attachments) > 0 {
                let dictionary = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
                CFDictionarySetValue(
                    dictionary, Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                    Unmanaged.passUnretained(kCFBooleanTrue).toOpaque())
            }
            if layer.isReadyForMoreMediaData { layer.enqueue(sample) }
        }
    }

    /// Drops the picture, so the view is blank apart from the status text.
    func clear() {
        queue.async { [layer] in layer.flushAndRemoveImage() }
    }
}
