import CoreImage
import CoreVideo
import Foundation

/// Encodes a decoded picture as JPEG, at the picture's own resolution. The picture
/// is the whole frame, never the zoomed part on screen.
enum SnapshotEncoder {
    struct Failure: Error, LocalizedError, Equatable {
        let message: String
        var errorDescription: String? { message }
    }

    /// `CIContext` is safe to share between threads.
    private static let context = CIContext()

    static func jpeg(from buffer: CVPixelBuffer, quality: Double = 0.9) throws -> Data {
        guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB) else {
            throw Failure(message: "The picture could not be converted to sRGB.")
        }
        let image = CIImage(cvPixelBuffer: buffer)
        let options: [CIImageRepresentationOption: Any] = [
            CIImageRepresentationOption(rawValue: kCGImageDestinationLossyCompressionQuality as String): quality
        ]
        guard let data = context.jpegRepresentation(of: image, colorSpace: colorSpace, options: options),
              !data.isEmpty
        else { throw Failure(message: "The picture could not be encoded as a JPEG.") }
        return data
    }
}
