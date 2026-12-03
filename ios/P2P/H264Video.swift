import AVFoundation
import CoreMedia
import Foundation

enum H264AccessUnit {
    // Desktop capture sends Annex B. Some Media Foundation encoders return
    // length-prefixed NAL units instead, which we accept after checking bounds.
    static func nalUnits(_ data: Data) throws -> [Data] {
        let bytes = [UInt8](data)
        if let prefixed = try? lengthPrefixed(bytes), !prefixed.isEmpty,
           prefixed.allSatisfy({ unit in
               guard let header = unit.first else { return false }
               return header & 128 == 0 && (1...23).contains(header & 31)
           }) {
            return prefixed
        }
        var units: [Data] = []
        var offset = 0
        var start: Int?
        while offset + 3 <= bytes.count {
            let amount: Int
            if bytes[offset] == 0, bytes[offset + 1] == 0, bytes[offset + 2] == 1 {
                amount = 3
            } else if offset + 4 <= bytes.count, bytes[offset] == 0, bytes[offset + 1] == 0,
                      bytes[offset + 2] == 0, bytes[offset + 3] == 1 {
                amount = 4
            } else {
                offset += 1
                continue
            }
            if let start, start < offset {
                units.append(Data(bytes[start..<offset]))
            } else if start == nil, !bytes[..<offset].allSatisfy({ $0 == 0 }) {
                throw SessionError.video
            }
            offset += amount
            start = offset
        }
        if let start {
            if start < bytes.count { units.append(Data(bytes[start...])) }
            return units
        }
        throw SessionError.video
    }

    private static func lengthPrefixed(_ bytes: [UInt8]) throws -> [Data] {
        var units: [Data] = []
        var offset = 0
        while offset < bytes.count {
            guard bytes.count - offset >= 4 else { throw SessionError.video }
            let length = bytes[offset..<(offset + 4)].reduce(0) { ($0 << 8) | Int($1) }
            offset += 4
            guard length > 0, length <= bytes.count - offset else { throw SessionError.video }
            units.append(Data(bytes[offset..<(offset + length)]))
            offset += length
        }
        return units
    }
}

@MainActor
final class DesktopVideo {
    let layer = AVSampleBufferDisplayLayer()
    private var sps: Data?
    private var pps: Data?
    private var format: CMVideoFormatDescription?
    private var waitingForKeyframe = true
    private var frameNumber: Int64 = 0

    init() { layer.videoGravity = .resizeAspect }

    func reset() {
        layer.flushAndRemoveImage()
        sps = nil
        pps = nil
        format = nil
        waitingForKeyframe = true
        frameNumber = 0
    }

    func present(_ frame: EncodedVideo, fps: UInt32) throws -> Bool {
        var sample = Data()
        var keyframe = false
        var hasSlice = false
        for unit in try H264AccessUnit.nalUnits(frame.payload) {
            guard let first = unit.first else { continue }
            let kind = first & 31
            switch kind {
            case 7 where sps != unit:
                sps = unit
                format = nil
            case 8 where pps != unit:
                pps = unit
                format = nil
            case 7, 8, 9:
                break
            default:
                keyframe = keyframe || kind == 5
                hasSlice = hasSlice || (1...5).contains(kind)
                var length = UInt32(unit.count).bigEndian
                withUnsafeBytes(of: &length) { sample.append(contentsOf: $0) }
                sample.append(unit)
            }
        }
        guard hasSlice else { return false }
        if layer.status == .failed || !layer.isReadyForMoreMediaData {
            layer.flush()
            waitingForKeyframe = true
        }
        guard layer.isReadyForMoreMediaData else { return false }
        if format == nil {
            guard let sps, let pps else { return false }
            layer.flush()
            waitingForKeyframe = true
            format = try Self.describe(sps: sps, pps: pps)
        }
        guard let format, !waitingForKeyframe || keyframe || frame.keyframe else { return false }
        let buffer = try makeSample(sample, format: format, fps: fps)
        layer.enqueue(buffer)
        waitingForKeyframe = false
        return true
    }

    private static func describe(sps: Data, pps: Data) throws -> CMVideoFormatDescription {
        var videoFormat: CMFormatDescription?
        let status: OSStatus = sps.withUnsafeBytes { spsBytes in
            pps.withUnsafeBytes { ppsBytes in
                guard let spsAddress = spsBytes.bindMemory(to: UInt8.self).baseAddress,
                      let ppsAddress = ppsBytes.bindMemory(to: UInt8.self).baseAddress else { return -1 }
                let pointers = [spsAddress, ppsAddress]
                let lengths = [sps.count, pps.count]
                return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: kCFAllocatorDefault, parameterSetCount: 2,
                    parameterSetPointers: pointers, parameterSetSizes: lengths,
                    nalUnitHeaderLength: 4, formatDescriptionOut: &videoFormat
                )
            }
        }
        guard status == noErr, let videoFormat else { throw SessionError.video }
        return videoFormat
    }

    private func makeSample(_ payload: Data, format: CMVideoFormatDescription, fps: UInt32) throws -> CMSampleBuffer {
        var block: CMBlockBuffer?
        let allocation = CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: payload.count,
            blockAllocator: kCFAllocatorDefault, customBlockSource: nil, offsetToData: 0,
            dataLength: payload.count, flags: 0, blockBufferOut: &block
        )
        guard allocation == noErr, let block else { throw SessionError.video }
        let copy: OSStatus = payload.withUnsafeBytes { bytes in
            guard let source = bytes.baseAddress else { return -1 }
            return CMBlockBufferReplaceDataBytes(with: source, blockBuffer: block,
                                                  offsetIntoDestination: 0, dataLength: bytes.count)
        }
        guard copy == noErr else { throw SessionError.video }
        var sample: CMSampleBuffer?
        var timing = CMSampleTimingInfo(
            duration: CMTime(value: 1, timescale: Int32(fps)),
            presentationTimeStamp: CMTime(value: frameNumber, timescale: Int32(fps)),
            decodeTimeStamp: .invalid
        )
        frameNumber += 1
        var size = payload.count
        let status = CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: format,
            sampleCount: 1, sampleTimingEntryCount: 1, sampleTimingArray: &timing,
            sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample
        )
        guard status == noErr, let sample,
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
              let entry = CFArrayGetValueAtIndex(attachments, 0) else { throw SessionError.video }
        let dictionary = Unmanaged<CFMutableDictionary>.fromOpaque(entry).takeUnretainedValue()
        CFDictionarySetValue(dictionary,
                             Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                             Unmanaged.passUnretained(kCFBooleanTrue).toOpaque())
        return sample
    }
}
