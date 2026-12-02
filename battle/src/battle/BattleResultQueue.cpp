#include "battle/BattleResultQueue.h"

#include <spdlog/spdlog.h>
#include <utility>

namespace battle
{

BattleResultQueue::BattleResultQueue(Sender sender)
    : m_sender(std::move(sender))
{
}

void BattleResultQueue::gameOnline(std::uint32_t instanceId)
{
    m_gameInstances.insert(instanceId);
    flush();
}

void BattleResultQueue::gameOffline(std::uint32_t instanceId)
{
    m_gameInstances.erase(instanceId);
}

void BattleResultQueue::sendResult(const PB::BattleInternal::BattleResultReq& result)
{
    if (m_pending.size() == kMaxPendingResults)
    {
        spdlog::warn("Battle result queue full capacity={}, dropping oldest battle_id={}",
                     kMaxPendingResults, m_pending.front().battle_id());
        m_pending.pop_front();
    }
    m_pending.push_back(result);
    flush();
}

void BattleResultQueue::flush()
{
    if (m_gameInstances.empty())
        return;

    for (; !m_pending.empty(); m_pending.pop_front())
    {
        if (!m_sender(m_pending.front()))
        {
            spdlog::warn("Failed to send queued battle result battle_id={}",
                         m_pending.front().battle_id());
            return;
        }
    }
}

}  // namespace battle
