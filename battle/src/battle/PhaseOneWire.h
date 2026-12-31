#pragma once

#include "battle/PhaseOneEvidence.h"

#include <string_view>

namespace battle::phase_one
{
struct Opening
{
    FrozenRun run;
    PB::BattleInternal::BattleCreateReq create;
};

// 仅供隔离适配器；核对完整开局与本机输入，不分派旧消息，也不替代独占消费。
std::optional<Opening> decodeOpening(std::string_view bytes, const Runtime& runtime);
// 只能从房间拥有的原件组导出；不存在的证据保持缺失。
std::optional<PB::BattleInternal::PhaseOneOriginals> encodeOriginals(const Originals& originals);
}  // namespace battle::phase_one
