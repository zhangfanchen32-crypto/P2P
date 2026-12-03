import Foundation
import XCTest
@testable import P2P

final class WireProtocolTests: XCTestCase {
    func testWindowsInvitationAndQualityFrames() throws {
        let code = "P2P-" + String(repeating: "ab", count: 32)
        let pasted = Invitation.pasted("\(code)\r\n跨网验证码 123456789ABC")
        let invitation = try Invitation(code: pasted.code, password: try XCTUnwrap(pasted.password))
        var expected = Data([87, 0, 0, 0, 1, 68])
        expected.append(contentsOf: code.utf8)
        expected.append(12)
        expected.append(contentsOf: "123456789ABC".utf8)
        expected.append(contentsOf: "C709".utf8)
        expected.append(contentsOf: [8, 0, 0, 0, 6, 70, 80, 83, 49, 30, 0xf0, 0x2e])
        XCTAssertEqual(WireProtocol.request(invitation), expected)
    }

    func testMouseCommandsMatchPostcard() {
        XCTAssertEqual(WireProtocol.input([.move(x: 65_535, y: 128), .buttonDown(0), .buttonUp(0), .scroll(-120)]),
                       Data([7, 0, 0, 0, 4, 0, 0xff, 0xff, 3, 0x80, 1,
                             3, 0, 0, 0, 4, 1, 0,
                             3, 0, 0, 0, 4, 2, 0,
                             6, 0, 0, 0, 4, 3, 0, 0, 0xf0, 0xc2]))
    }

    func testRejectsTruncatedOrInvalidMessages() {
        XCTAssertThrowsError(try WireProtocol.authResult(Data([2, 1, 2, 65])))
        XCTAssertThrowsError(try WireProtocol.authResult(Data([2, 3, 0])))
        XCTAssertThrowsError(try WireProtocol.frameLength(Data([0, 0, 0, 1]), maximum: WireProtocol.controlLimit))
        XCTAssertThrowsError(try WireProtocol.video(Data([0xff])))
    }

    func testFrameHeaderAndBothNALFramings() throws {
        let nals = Data([0, 0, 0, 1, 0x67, 0x80, 0, 0, 1, 0x65, 0x81])
        let frame = try WireProtocol.video(Data([0x80, 1, 42, 1]) + nals)
        XCTAssertEqual(frame.timestamp, 128)
        XCTAssertEqual(frame.sequence, 42)
        XCTAssertTrue(frame.keyframe)
        XCTAssertEqual(try H264AccessUnit.nalUnits(frame.payload), [Data([0x67, 0x80]), Data([0x65, 0x81])])
        XCTAssertEqual(try H264AccessUnit.nalUnits(Data([0, 0, 0, 2, 0x65, 0x81])), [Data([0x65, 0x81])])
    }
}
