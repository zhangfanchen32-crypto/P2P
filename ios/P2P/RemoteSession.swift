import Foundation
import IrohLib
import SwiftUI

struct RelaySettings {
    let url: String
    let token: String?

    init?(address: String, token: String) throws {
        let value = address.trimmingCharacters(in: .whitespacesAndNewlines)
        if value.isEmpty { return nil }
        guard value.utf8.count <= 2048, let parts = URLComponents(string: value),
              parts.scheme?.lowercased() == "https", let host = parts.host, !host.isEmpty,
              parts.user == nil, parts.password == nil, parts.query == nil, parts.fragment == nil,
              let url = parts.url else { throw SessionError.relay }
        self.url = url.absoluteString
        self.token = token.isEmpty ? nil : token
    }

    func options() throws -> EndpointOptions {
        let map = try RelayMap.fromUrls(urls: [url])
        if let token {
            let config = try map.get(url: url)
            try map.insert(config: RelayConfig(url: url, quicPort: config?.quicPort, authToken: token))
        }
        return EndpointOptions(preset: presetMinimal(), relayMode: .custom(map: map))
    }
}

@MainActor
final class RemoteSession: ObservableObject {
    @Published private(set) var active = false
    @Published private(set) var streaming = false
    @Published private(set) var status = ""
    @Published private(set) var error: String?
    @Published private(set) var configuration: VideoConfig?

    let video = DesktopVideo()

    private var generation: UUID?
    private var connection: IrohLib.Connection?
    private var endpoint: Endpoint?
    private var reader: Task<Void, Never>?
    private var writer: Task<Void, Never>?
    private var watchdog: Task<Void, Never>?
    private var input: AsyncStream<Data>.Continuation?
    private var lastFrame: ContinuousClock.Instant?

    func connect(code: String, password: String, relay: String, token: String) {
        guard !active else { return }
        do {
            let invitation = try Invitation(code: code, password: password)
            let relay = try RelaySettings(address: relay, token: token)
            let id = UUID()
            generation = id
            active = true
            status = "正在建立连接…"
            error = nil
            reader = Task { [weak self] in
                guard let self else { return }
                await self.receive(invitation, relay: relay, generation: id)
            }
            let started = ContinuousClock.now
            watchdog = Task { [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(1))
                    guard !Task.isCancelled, let self, self.generation == id else { return }
                    let now = ContinuousClock.now
                    if let lastFrame = self.lastFrame {
                        if lastFrame.duration(to: now) >= .seconds(12) {
                            self.finish(id, message: "连续 12 秒没有可显示的画面，连接已断开。")
                            return
                        }
                    } else if started.duration(to: now) >= .seconds(30) {
                        self.finish(id, message: "等待远端画面超时。请确认电脑上的邀请和中继设置。")
                        return
                    }
                }
            }
        } catch {
            self.error = error.localizedDescription
        }
    }

    func disconnect() {
        if let generation { finish(generation) }
    }

    func send(_ events: [RemoteInput]) {
        guard streaming, let id = generation, let input, !events.isEmpty else { return }
        if case .dropped = input.yield(WireProtocol.input(events)) {
            finish(id, message: "网络暂时无法跟上触控，连接已断开。")
        }
    }

    private func receive(_ invitation: Invitation, relay: RelaySettings?, generation id: UUID) async {
        do {
            let destination = EndpointAddr(id: try EndpointId.fromString(s: invitation.endpointID),
                                           relayUrl: relay?.url, addresses: [])
            let options = try relay?.options() ?? EndpointOptions()
            let endpoint = try await Endpoint.bind(options: options)
            guard generation == id else { try? await endpoint.close(); return }
            self.endpoint = endpoint

            let connection = try await endpoint.connect(addr: destination, alpn: WireProtocol.alpn)
            guard generation == id else { try? connection.close(errorCode: 0, reason: Data()); return }
            self.connection = connection
            status = "正在验证协助邀请…"
            let control = try await connection.openBi()
            let send = control.send()
            let receive = control.recv()
            try await send.writeAll(buf: WireProtocol.request(invitation))
            try WireProtocol.authResult(await message(from: receive, maximum: WireProtocol.controlLimit))
            let config = try WireProtocol.videoConfig(await message(from: receive, maximum: WireProtocol.controlLimit))
            guard generation == id else { return }
            configuration = config
            status = "正在等待远端画面…"
            let frames = try await connection.acceptUni()
            guard generation == id else { return }

            let queue = AsyncStream<Data>.makeStream(bufferingPolicy: .bufferingOldest(64))
            input = queue.continuation
            writer = Task { [weak self] in
                do {
                    for await data in queue.stream {
                        try Task.checkCancellation()
                        try await send.writeAll(buf: data)
                    }
                } catch {
                    self?.finish(id, message: "触控发送失败，连接已断开。")
                }
            }
            // The other task owns writes; this loop owns the video stream.
            while generation == id && !Task.isCancelled {
                let data = try await message(from: frames, maximum: WireProtocol.videoLimit)
                guard generation == id else { return }
                let frame = try WireProtocol.video(data)
                if try video.present(frame, fps: config.fps) {
                    lastFrame = .now
                    if !streaming {
                        status = ""
                        streaming = true
                    }
                }
            }
        } catch {
            guard generation == id else { return }
            let details = error as? SessionError
            finish(id, message: details?.localizedDescription ??
                   (streaming ? "远程连接已中断，请重新连接。" : "无法连接电脑，请确认跨网邀请仍有效，且两端使用相同的中继设置。"))
        }
    }

    private func message(from stream: RecvStream, maximum: UInt32) async throws -> Data {
        let header = try await stream.readExact(size: 4)
        return try await stream.readExact(size: WireProtocol.frameLength(header, maximum: maximum))
    }

    private func finish(_ id: UUID, message: String? = nil) {
        guard generation == id else { return }
        generation = nil
        input?.finish()
        input = nil
        reader?.cancel()
        writer?.cancel()
        watchdog?.cancel()
        reader = nil
        writer = nil
        watchdog = nil
        try? connection?.close(errorCode: 0, reason: Data())
        connection = nil
        if let endpoint { Task { try? await endpoint.close() } }
        endpoint = nil
        lastFrame = nil
        configuration = nil
        video.reset()
        streaming = false
        active = false
        status = ""
        error = message
    }
}
