#pragma once

#include <cstddef>
#include <cstdint>

namespace battle
{

inline constexpr std::size_t kFrameLengthSize = 4;
inline constexpr std::size_t kFrameCompressionOffset = 11;
inline constexpr std::size_t kBackendSessionIdOffset = kFrameCompressionOffset + 1;
inline constexpr std::size_t kBackendFrameHeaderSize = kBackendSessionIdOffset + 4;
inline constexpr std::size_t kBackendFrameBodyHeaderSize = kBackendFrameHeaderSize - kFrameLengthSize;
inline constexpr std::uint32_t kMaxBackendPacketSize = 1024 * 1024;
inline constexpr std::size_t kMaxBackendPayloadSize = kMaxBackendPacketSize - kBackendFrameHeaderSize;

inline constexpr std::uint8_t kFrameCompressionNone = 0;

inline constexpr std::uint8_t kBackendCmdBusiness = 101;
inline constexpr std::uint8_t kBackendCmdControl = 102;

inline constexpr std::uint32_t kServiceIdGame = 0;
inline constexpr std::uint32_t kServiceIdBattle = 1;
inline constexpr std::uint32_t kServiceIdTown = 2;

inline constexpr std::int32_t kRegisterSerial = -1;
inline constexpr float kDefaultRpcTimeoutSeconds = 10.0f;

}
