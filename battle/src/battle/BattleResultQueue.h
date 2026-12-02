#pragma once

#include "game_battle.pb.h"

#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <unordered_set>

namespace battle
{

// game 暂时不可用时保留结果，避免房间回收后丢失结算；进程内缓存必须有界。
class BattleResultQueue
{
public:
    static constexpr std::size_t kMaxPendingResults = 1024;
    using Sender = std::function<bool(const PB::BattleInternal::BattleResultReq&)>;

    explicit BattleResultQueue(Sender sender);
    void gameOnline(std::uint32_t instanceId);
    void gameOffline(std::uint32_t instanceId);
    void sendResult(const PB::BattleInternal::BattleResultReq& result);
    std::size_t pendingCount() const { return m_pending.size(); }

private:
    void flush();

    Sender m_sender;
    std::unordered_set<std::uint32_t> m_gameInstances;
    std::deque<PB::BattleInternal::BattleResultReq> m_pending;
};

}  // namespace battle
