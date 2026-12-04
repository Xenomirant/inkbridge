import AVFoundation
import CoreMedia
import Foundation

/// Shows the computer's H.264 stream with the iPad's hardware decoder.
///
/// Frames go to an `AVSampleBufferDisplayLayer` marked "display
/// immediately": no presentation clock and no jitter buffer, so every frame
/// is shown as soon as it is decoded (this is a LAN or a cable). The core
/// splits each frame into its parameter sets and an AVCC sample
/// (`avcFrame`); a new format description is made whenever the parameter
/// sets change (a keyframe after a resize). After a decoder failure the
/// layer is flushed and a keyframe requested.
final class VideoRenderer: @unchecked Sendable {
    let layer = AVSampleBufferDisplayLayer()
    private let session: Session
    private let lock = NSLock()
    private var running = false
    private var format: CMVideoFormatDescription?
    private var parameterSets: (Data, Data)?

    init(session: Session) {
        self.session = session
        layer.videoGravity = .resize
        layer.backgroundColor = UIColorBlack
    }

    func start() {
        lock.withLock { running = true }
        let thread = Thread { [weak self] in self?.loop() }
        thread.name = "inkbridge-video"
        thread.qualityOfService = .userInteractive
        thread.start()
    }

    func stop() {
        lock.withLock { running = false }
    }

    private var isRunning: Bool { lock.withLock { running } }

    private func loop() {
        session.requestKeyframe() // start from a clean picture
        while isRunning {
            guard let frame = session.nextVideoFrame(timeoutMs: 100) else { continue }
            show(frame)
        }
    }

    private func show(_ frame: EncodedVideoFrame) {
        let avc = avcFrame(data: frame.data)
        if let sps = avc.sps, let pps = avc.pps, parameterSets.map({ $0 != (sps, pps) }) ?? true {
            format = Self.formatDescription(sps: sps, pps: pps)
            parameterSets = (sps, pps)
        }
        // Until the first keyframe there is nothing to decode against.
        guard let format, !avc.sample.isEmpty,
              let sample = Self.sampleBuffer(avc.sample, format: format) else { return }
        let renderer = layer.sampleBufferRenderer
        if renderer.status == .failed {
            renderer.flush()
            self.format = nil
            parameterSets = nil
            session.requestKeyframe()
            return
        }
        renderer.enqueue(sample)
        session.framePresented(captureTUs: frame.captureTUs)
    }

    private static func formatDescription(sps: Data, pps: Data) -> CMVideoFormatDescription? {
        var description: CMVideoFormatDescription?
        let status = sps.withUnsafeBytes { spsBytes in
            pps.withUnsafeBytes { ppsBytes in
                let pointers = [
                    spsBytes.bindMemory(to: UInt8.self).baseAddress!,
                    ppsBytes.bindMemory(to: UInt8.self).baseAddress!
                ]
                let sizes = [sps.count, pps.count]
                return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: kCFAllocatorDefault,
                    parameterSetCount: 2,
                    parameterSetPointers: pointers,
                    parameterSetSizes: sizes,
                    nalUnitHeaderLength: 4,
                    formatDescriptionOut: &description
                )
            }
        }
        return status == noErr ? description : nil
    }

    private static func sampleBuffer(_ data: Data, format: CMVideoFormatDescription) -> CMSampleBuffer? {
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: data.count,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: data.count,
            flags: kCMBlockBufferAssureMemoryNowFlag,
            blockBufferOut: &block
        ) == noErr, let block else { return nil }
        let copied = data.withUnsafeBytes { bytes in
            CMBlockBufferReplaceDataBytes(
                with: bytes.baseAddress!, blockBuffer: block, offsetIntoDestination: 0, dataLength: data.count
            )
        }
        guard copied == noErr else { return nil }
        var sample: CMSampleBuffer?
        var size = data.count
        guard CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: block,
            formatDescription: format,
            sampleCount: 1,
            sampleTimingEntryCount: 0,
            sampleTimingArray: nil,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &size,
            sampleBufferOut: &sample
        ) == noErr, let sample else { return nil }
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
           CFArrayGetCount(attachments) > 0 {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict,
                Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque()
            )
        }
        return sample
    }
}

private let UIColorBlack = CGColor(gray: 0, alpha: 1)
