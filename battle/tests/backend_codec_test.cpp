#include "framework/BackendCodec.h"
#include "test_support.h"

#include <limits>

namespace
{

using namespace battle;
using battle_test::expect;

constexpr std::string_view kBusinessFrame{
    "\x00\x00\x00\x12\x65\x12\x34\xff\xff\xff\xfe\x00\x01\x02\x03\x04\xaa\xbb", 18};

bool matchesBusinessFrame(const BackendFrame& frame)
{
    return frame.cmd == kBackendCmdBusiness && frame.msgId == 0x1234 && frame.serial == -2 &&
           frame.sessionId == 0x01020304 && frame.payload == "\xaa\xbb";
}

}

void runBackendCodecTests()
{
    using namespace battle;
    const auto sample = encodeBackendFrame(kBackendCmdBusiness, 0x1234, -2, 0x01020304, "\xaa\xbb", 2);
    expect(sample && *sample == kBusinessFrame, "backend encoder matches the shared wire sample");

    BackendFrame frame{};
    expect(decodeBackendFrame(kBusinessFrame, frame) && matchesBusinessFrame(frame),
           "full frame decodes header fields and payload");
    expect(decodeBackendFrameBody(kBusinessFrame.substr(kFrameLengthSize), frame) && matchesBusinessFrame(frame),
           "length-stripped frame decodes the same header fields and payload");

    const auto empty = encodeBackendFrame(kBackendCmdControl, 7, 0, 0, nullptr, 0);
    expect(empty && empty->size() == kBackendFrameHeaderSize && decodeBackendFrame(*empty, frame) &&
               frame.cmd == kBackendCmdControl && frame.msgId == 7 && frame.serial == 0 &&
               frame.sessionId == 0 && frame.payload.empty(),
           "control frame may carry an empty payload");

    for (const auto compression : {1, 255})
    {
        auto unsupported = std::string(kBusinessFrame);
        unsupported[kFrameCompressionOffset] = static_cast<char>(compression);
        std::string error;
        const auto expectedError = "unsupported frame compression type: " + std::to_string(compression);
        expect(!decodeBackendFrame(unsupported, frame, &error) && error == expectedError,
               "full frame rejects unsupported compression");
        error.clear();
        expect(!decodeBackendFrameBody(std::string_view(unsupported).substr(kFrameLengthSize), frame, &error) &&
                   error == expectedError,
               "length-stripped frame rejects unsupported compression");
    }

    expect(!decodeBackendFrame(kBusinessFrame.substr(0, kBusinessFrame.size() - 1), frame),
           "full frame rejects a truncated payload");
    expect(!decodeBackendFrameBody(kBusinessFrame.substr(kFrameLengthSize, kBackendFrameBodyHeaderSize - 1), frame),
           "length-stripped frame rejects a truncated header");

    std::string payload(kMaxBackendPayloadSize, 'Z');
    auto full = encodeBackendFrame(kBackendCmdBusiness, 0x1234, -2, 0x01020304, payload.data(), payload.size());
    expect(full && full->size() == kMaxBackendPacketSize && decodeBackendFrame(*full, frame) &&
               frame.payload == payload,
           "largest allowed frame preserves its entire payload");
    payload.push_back('Z');
    expect(!encodeBackendFrame(kBackendCmdBusiness, 0, 0, 0, payload.data(), payload.size()) &&
               !encodeBackendFrame(kBackendCmdBusiness, 0, 0, 0, nullptr, std::numeric_limits<std::size_t>::max()),
           "encoder rejects oversized payload arguments before allocation");

    std::string oversized(kMaxBackendPacketSize + 1, '\0');
    writeU32BE(oversized, 0, static_cast<std::uint32_t>(oversized.size()));
    expect(!decodeBackendFrame(oversized, frame) &&
               !decodeBackendFrameBody(std::string_view(oversized).substr(kFrameLengthSize), frame),
           "both paths reject a frame one byte above the total limit");
}
