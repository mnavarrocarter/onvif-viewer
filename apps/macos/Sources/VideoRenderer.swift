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
    private let lock = NSLock()
    private var size: CGSize?
    private var onPictureChange: (@Sendable () -> Void)?

    /// Width over height of the picture being shown, nil while there is none. The
    /// digital zoom needs it to know where the picture lies inside its view.
    var pictureAspect: Double? {
        lock.lock()
        defer { lock.unlock() }
        guard let size, size.width > 0, size.height > 0 else { return nil }
        return size.width / size.height
    }

    /// Called (on any thread) when `pictureAspect` may have changed. One view
    /// listens at a time.
    func setPictureChangeHandler(_ handler: (@Sendable () -> Void)?) {
        lock.lock()
        onPictureChange = handler
        lock.unlock()
    }

    private func updateSize(_ new: CGSize?) {
        lock.lock()
        let changed = size != new
        size = new
        let handler = onPictureChange
        lock.unlock()
        if changed { handler?() }
    }

    private let latestLock = NSLock()
    private var latest: CVPixelBuffer?

    /// The last picture shown, for a snapshot; nil while nothing is shown.
    var latestPicture: CVPixelBuffer? {
        latestLock.lock()
        defer { latestLock.unlock() }
        return latest
    }

    private func setLatest(_ buffer: CVPixelBuffer?) {
        latestLock.lock()
        latest = buffer
        latestLock.unlock()
    }

    init() {
        layer.videoGravity = .resizeAspect
        layer.backgroundColor = NSColor.black.cgColor
    }

    /// Queues a decoded picture for immediate display. Safe from any thread.
    /// `isCurrent` is checked on the renderer's queue, in order with `clear()`,
    /// so a picture of a session that was detached can never appear after the
    /// clear that follows the detach.
    func show(_ pixelBuffer: CVPixelBuffer, isCurrent: @escaping @Sendable () -> Bool) {
        queue.async { [layer, weak self] in
            guard isCurrent() else { return }
            self?.updateSize(CGSize(width: CVPixelBufferGetWidth(pixelBuffer), height: CVPixelBufferGetHeight(pixelBuffer)))
            self?.setLatest(pixelBuffer)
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
        queue.async { [layer, weak self] in
            self?.setLatest(nil)
            layer.flushAndRemoveImage()
            self?.updateSize(nil)
        }
    }
}
