import SwiftUI

@main
@MainActor
struct P2PApp: App {
    @StateObject private var session = RemoteSession()

    var body: some Scene {
        WindowGroup { ConnectionView(session: session) }
    }
}

@MainActor
private struct ConnectionView: View {
    @ObservedObject var session: RemoteSession
    @Environment(\.scenePhase) private var scenePhase
    @AppStorage("relayAddress") private var relayAddress = ""
    @State private var code = ""
    @State private var password = ""
    @State private var relayToken = ""

    var body: some View {
        NavigationStack {
            Group {
                if session.active { remoteDesktop } else { connectionForm }
            }
            .navigationTitle(session.active ? "远程桌面" : "P2P 远程")
            .navigationBarTitleDisplayMode(session.active ? .inline : .large)
            .toolbar {
                if session.active {
                    ToolbarItem(placement: .topBarTrailing) {
                        Button("断开", role: .destructive) { session.disconnect() }
                    }
                }
            }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .background { session.disconnect() }
        }
    }

    private var connectionForm: some View {
        Form {
            Section {
                PasteButton(payloadType: String.self) { values in
                    guard let text = values.first else { return }
                    let fields = Invitation.pasted(text)
                    code = fields.code
                    password = fields.password ?? ""
                }
                TextField("跨网连接码", text: $code)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                SecureField("跨网验证码", text: $password)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
            } header: {
                Text("连接 Windows 电脑")
            } footer: {
                Text("在电脑上进入「远程协助」，开启跨网邀请，再把完整邀请粘贴到这里。")
            }

            Section {
                DisclosureGroup("自建中继") {
                    TextField("HTTPS 地址", text: $relayAddress)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    SecureField("访问令牌（可选）", text: $relayToken)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    Text("与电脑端使用相同的中继地址，留空使用公共中继。")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }

            Section {
                Button("连接") {
                    session.connect(code: code, password: password, relay: relayAddress, token: relayToken)
                }
                .frame(minHeight: 44)
                .disabled(code.isEmpty || password.isEmpty)
                if let error = session.error {
                    Text(error).foregroundStyle(.red)
                        .accessibilityAddTraits(.updatesFrequently)
                }
            }
        }
    }

    private var remoteDesktop: some View {
        VStack(spacing: 0) {
            ZStack {
                Color.black
                DesktopView(video: session.video, configuration: session.configuration,
                            enabled: session.streaming, send: session.send)
                if !session.streaming {
                    ProgressView(session.status)
                        .tint(.white)
                        .foregroundStyle(.white)
                        .padding()
                }
            }
            if let config = session.configuration, session.streaming {
                Text("\(config.width) × \(config.height) · 单指点击和拖动，双指滚动")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .padding(10)
            }
        }
    }
}
