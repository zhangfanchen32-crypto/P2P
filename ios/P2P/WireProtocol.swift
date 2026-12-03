import Foundation

enum SessionError: LocalizedError {
    case invitation
    case relay
    case packet
    case authentication(String)
    case video

    var errorDescription: String? {
        switch self {
        case .invitation: "请输入电脑端的完整跨网连接码和验证码。"
        case .relay: "请输入与电脑端相同的 HTTPS 中继地址。"
        case .packet: "电脑返回了无法识别的协议数据。"
        case .authentication(let reason): "认证失败：\(reason)"
        case .video: "无法读取远端 H.264 视频。"
        }
    }
}

struct Invitation {
    let code: String
    let password: String

    var endpointID: String { String(code.dropFirst(4)) }

    init(code: String, password: String) throws {
        let value = code.trimmingCharacters(in: .whitespacesAndNewlines)
        let hex = value.dropFirst(4)
        let secret = password.trimmingCharacters(in: .whitespacesAndNewlines)
        guard value.hasPrefix("P2P-"), hex.utf8.count == 64,
              hex.utf8.allSatisfy({ (48...57).contains($0) || (65...70).contains($0) || (97...102).contains($0) }),
              !secret.isEmpty, secret.utf8.count <= 128 else { throw SessionError.invitation }
        self.code = "P2P-" + hex.lowercased()
        self.password = secret
    }

    static func pasted(_ text: String) -> (code: String, password: String?) {
        let tokens = text.split(whereSeparator: \.isWhitespace)
        guard let first = tokens.first else { return ("", nil) }
        let password = tokens.count == 3 && tokens[1] == "跨网验证码" ? String(tokens[2]) : nil
        return (password != nil ? String(first) : text.trimmingCharacters(in: .whitespacesAndNewlines), password)
    }
}

enum RemoteInput {
    case move(x: UInt16, y: UInt16)
    case buttonDown(UInt8)
    case buttonUp(UInt8)
    case scroll(Float)
}

struct VideoConfig {
    let width: UInt32
    let height: UInt32
    let fps: UInt32
    let bitrate: UInt32
    let codec: String
}

struct EncodedVideo {
    let timestamp: UInt64
    let sequence: UInt64
    let keyframe: Bool
    let payload: Data
}

enum WireProtocol {
    static let alpn = Data("p2p-remote/wan/1".utf8)
    static let controlLimit: UInt32 = 4 * 1024 * 1024
    static let videoLimit: UInt32 = 64 * 1024 * 1024

    static func request(_ invitation: Invitation) -> Data {
        // ControlMsg::AuthRequest (1), followed by the C709 capability.
        var auth = Writer()
        auth.integer(1)
        auth.string(invitation.code)
        auth.string(invitation.password)
        auth.data.append(contentsOf: "C709".utf8)

        // ControlMsg::Heartbeat (6) with the existing FPS1 quality request.
        var quality = Writer()
        quality.integer(6)
        quality.data.append(contentsOf: "FPS1".utf8)
        quality.integer(30)
        quality.integer(6000)
        return framed(auth.data) + framed(quality.data)
    }

    static func authResult(_ data: Data) throws {
        var reader = Reader(data)
        guard try reader.integer(max: UInt64(UInt32.max)) == 2 else { throw SessionError.packet }
        let allowed = try reader.boolean()
        let reason = try reader.string()
        if !allowed { throw SessionError.authentication(reason) }
    }

    static func videoConfig(_ data: Data) throws -> VideoConfig {
        var reader = Reader(data)
        guard try reader.integer(max: UInt64(UInt32.max)) == 3 else { throw SessionError.packet }
        let width = try UInt32(reader.integer(max: 8192))
        let height = try UInt32(reader.integer(max: 8192))
        let fps = try UInt32(reader.integer(max: 240))
        let bitrate = try UInt32(reader.integer(max: UInt64(UInt32.max)))
        let codec = try reader.string()
        guard width > 0, height > 0, fps > 0, codec == "H264" || codec == "H264/BT709-limited" else {
            throw SessionError.video
        }
        return VideoConfig(width: width, height: height, fps: fps, bitrate: bitrate, codec: codec)
    }

    static func video(_ data: Data) throws -> EncodedVideo {
        var reader = Reader(data)
        let timestamp = try reader.integer()
        let sequence = try reader.integer()
        let keyframe = try reader.boolean()
        guard reader.offset < data.endIndex else { throw SessionError.video }
        return EncodedVideo(timestamp: timestamp, sequence: sequence, keyframe: keyframe,
                            payload: Data(data[reader.offset...]))
    }

    static func input(_ events: [RemoteInput]) -> Data {
        var batch = Data()
        for event in events {
            var writer = Writer()
            writer.integer(4) // ControlMsg::Input
            switch event {
            case .move(let x, let y):
                writer.integer(0)
                writer.integer(UInt64(x))
                writer.integer(UInt64(y))
            case .buttonDown(let button):
                writer.integer(1)
                writer.data.append(button)
            case .buttonUp(let button):
                writer.integer(2)
                writer.data.append(button)
            case .scroll(let delta):
                writer.integer(3)
                writer.data.append(littleEndian(delta.bitPattern))
            }
            batch.append(framed(writer.data))
        }
        return batch
    }

    static func frameLength(_ header: Data, maximum: UInt32) throws -> UInt32 {
        guard header.count == 4 else { throw SessionError.packet }
        let length = header.enumerated().reduce(UInt32(0)) { sum, item in
            sum | (UInt32(item.element) << (8 * item.offset))
        }
        guard length > 0, length <= maximum else { throw SessionError.packet }
        return length
    }

    private static func framed(_ data: Data) -> Data {
        littleEndian(UInt32(data.count)) + data
    }

    private static func littleEndian(_ number: UInt32) -> Data {
        Data((0..<4).map { UInt8(truncatingIfNeeded: number >> (8 * $0)) })
    }

    private struct Writer {
        var data = Data()

        mutating func integer(_ number: UInt64) {
            var value = number
            while value >= 128 {
                data.append(UInt8(value & 127) | 128)
                value >>= 7
            }
            data.append(UInt8(value))
        }

        mutating func string(_ value: String) {
            integer(UInt64(value.utf8.count))
            data.append(contentsOf: value.utf8)
        }
    }

    private struct Reader {
        let data: Data
        var offset: Data.Index

        init(_ data: Data) {
            self.data = data
            offset = data.startIndex
        }

        mutating func byte() throws -> UInt8 {
            guard offset < data.endIndex else { throw SessionError.packet }
            let value = data[offset]
            offset += 1
            return value
        }

        mutating func integer(max: UInt64 = .max) throws -> UInt64 {
            var value: UInt64 = 0
            for shift in stride(from: 0, through: 63, by: 7) {
                let part = try byte()
                guard shift != 63 || part <= 1 else { throw SessionError.packet }
                value |= UInt64(part & 127) << shift
                if part < 128 {
                    guard value <= max else { throw SessionError.packet }
                    return value
                }
            }
            throw SessionError.packet
        }

        mutating func boolean() throws -> Bool {
            switch try byte() {
            case 0: return false
            case 1: return true
            default: throw SessionError.packet
            }
        }

        mutating func string() throws -> String {
            let length = try Int(integer(max: UInt64(data.endIndex - offset)))
            guard length <= data.endIndex - offset else { throw SessionError.packet }
            let end = offset + length
            guard let value = String(data: data[offset..<end], encoding: .utf8) else {
                throw SessionError.packet
            }
            offset = end
            return value
        }
    }
}
