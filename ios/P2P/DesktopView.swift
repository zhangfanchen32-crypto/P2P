import AVFoundation
import SwiftUI
import UIKit

@MainActor
struct DesktopView: UIViewRepresentable {
    let video: DesktopVideo
    let configuration: VideoConfig?
    let enabled: Bool
    let send: ([RemoteInput]) -> Void

    func makeUIView(context: Context) -> TouchSurface {
        TouchSurface(layer: video.layer)
    }

    func updateUIView(_ view: TouchSurface, context: Context) {
        view.configuration = configuration
        view.send = enabled ? send : nil
    }
}

final class TouchSurface: UIView {
    private let display: AVSampleBufferDisplayLayer
    var configuration: VideoConfig?
    var send: (([RemoteInput]) -> Void)?
    private var dragging = false
    private var lastScroll: CGFloat = 0
    private var scrollRemainder: CGFloat = 0

    init(layer: AVSampleBufferDisplayLayer) {
        display = layer
        super.init(frame: .zero)
        backgroundColor = .black
        self.layer.addSublayer(display)
        let tap = UITapGestureRecognizer(target: self, action: #selector(click(_:)))
        let drag = UIPanGestureRecognizer(target: self, action: #selector(dragPointer(_:)))
        drag.maximumNumberOfTouches = 1
        let scroll = UIPanGestureRecognizer(target: self, action: #selector(scrollPointer(_:)))
        scroll.minimumNumberOfTouches = 2
        scroll.maximumNumberOfTouches = 2
        tap.require(toFail: drag)
        [tap, drag, scroll].forEach(addGestureRecognizer)
        accessibilityLabel = "远程桌面"
        accessibilityHint = "单指轻点或拖动，双指滚动。"
        isAccessibilityElement = true
    }

    required init?(coder: NSCoder) { return nil }

    override func layoutSubviews() {
        super.layoutSubviews()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        display.frame = bounds
        CATransaction.commit()
    }

    private func position(_ point: CGPoint, clamp: Bool = false) -> RemoteInput? {
        guard let configuration, !bounds.isEmpty else { return nil }
        let source = CGSize(width: CGFloat(configuration.width), height: CGFloat(configuration.height))
        let picture = AVMakeRect(aspectRatio: source, insideRect: bounds)
        guard clamp || picture.contains(point) else { return nil }
        let normalize: (CGFloat) -> UInt16 = { UInt16((min(1, max(0, $0)) * 65_535).rounded()) }
        return .move(x: normalize((point.x - picture.minX) / picture.width),
                     y: normalize((point.y - picture.minY) / picture.height))
    }

    @objc private func click(_ recognizer: UITapGestureRecognizer) {
        guard let move = position(recognizer.location(in: self)) else { return }
        send?([move, .buttonDown(0), .buttonUp(0)])
    }

    @objc private func dragPointer(_ recognizer: UIPanGestureRecognizer) {
        let point = recognizer.location(in: self)
        switch recognizer.state {
        case .began:
            let delta = recognizer.translation(in: self)
            let start = CGPoint(x: point.x - delta.x, y: point.y - delta.y)
            guard let origin = position(start) else { return }
            dragging = true
            send?([origin, .buttonDown(0)])
        case .changed where dragging:
            if let move = position(point, clamp: true) { send?([move]) }
        case .ended:
            if dragging, let move = position(point, clamp: true) {
                send?([move, .buttonUp(0)])
            } else if dragging {
                send?([.buttonUp(0)])
            }
            dragging = false
        case .cancelled, .failed:
            if dragging { send?([.buttonUp(0)]) }
            dragging = false
        default:
            break
        }
    }

    @objc private func scrollPointer(_ recognizer: UIPanGestureRecognizer) {
        let offset = recognizer.translation(in: self).y
        if recognizer.state == .began {
            lastScroll = offset
            scrollRemainder = 0
        } else if recognizer.state == .changed {
            scrollRemainder += offset - lastScroll
            lastScroll = offset
            let steps = (scrollRemainder / 20).rounded(.towardZero)
            if steps != 0, let move = position(recognizer.location(in: self)) {
                scrollRemainder -= steps * 20
                send?([move, .scroll(Float(steps * 120))])
            }
        }
    }
}
