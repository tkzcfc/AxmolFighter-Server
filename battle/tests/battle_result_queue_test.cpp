#include "battle/BattleResultQueue.h"
#include "test_support.h"

namespace
{
using battle_test::expect;
using battle_test::FakeSender;

PB::BattleInternal::BattleResultReq result(std::uint32_t battleId)
{
    PB::BattleInternal::BattleResultReq req;
    req.set_battle_id(battleId);
    req.set_winner_camp(2);
    req.add_players()->set_player_id(11);
    return req;
}

void queuesUntilGameOnline()
{
    FakeSender sender;
    battle::BattleResultQueue queue([&](const auto& req) {
        sender.sendResult(req);
        return true;
    });
    queue.sendResult(result(1));
    queue.sendResult(result(2));
    expect(sender.results.empty() && queue.pendingCount() == 2,
           "results wait until a game instance is known online");

    queue.gameOnline(7);
    expect(sender.results.size() == 2 && queue.pendingCount() == 0,
           "game online flushes pending results");
    expect(sender.results[0].SerializeAsString() == result(1).SerializeAsString()
               && sender.results[1].SerializeAsString() == result(2).SerializeAsString(),
           "pending results retain payload and FIFO order");
    queue.gameOnline(7);
    expect(sender.results.size() == 2, "duplicate game online does not resend results");
}

void tracksAllGameInstances()
{
    FakeSender sender;
    battle::BattleResultQueue queue([&](const auto& req) {
        sender.sendResult(req);
        return true;
    });
    queue.gameOnline(7);
    queue.gameOnline(8);
    queue.gameOffline(7);
    queue.gameOffline(99);
    queue.sendResult(result(3));
    expect(sender.results.size() == 1, "another online game instance still receives results");

    queue.gameOffline(8);
    queue.sendResult(result(4));
    expect(sender.results.size() == 1 && queue.pendingCount() == 1,
           "last game offline pauses result delivery");
    queue.gameOnline(8);
    expect(sender.results.size() == 2 && sender.results.back().battle_id() == 4,
           "returning game receives results queued during outage");
}

void retainsFailedSend()
{
    FakeSender sender;
    bool accepting = false;
    battle::BattleResultQueue queue([&](const auto& req) {
        if (!accepting)
            return false;
        sender.sendResult(req);
        return true;
    });
    queue.gameOnline(7);
    queue.sendResult(result(5));
    expect(queue.pendingCount() == 1, "failed send retains the pending result");
    accepting = true;
    queue.sendResult(result(6));
    expect(queue.pendingCount() == 0 && sender.results.size() == 2
               && sender.results[0].battle_id() == 5 && sender.results[1].battle_id() == 6,
           "next send retries the oldest failed result first");
}

void dropsOldestAtCapacity()
{
    FakeSender sender;
    battle::BattleResultQueue queue([&](const auto& req) {
        sender.sendResult(req);
        return true;
    });
    const auto capacity = battle::BattleResultQueue::kMaxPendingResults;
    for (std::uint32_t id = 1; id <= capacity + 2; ++id)
        queue.sendResult(result(id));
    expect(queue.pendingCount() == capacity, "result queue stays bounded during a long outage");
    queue.gameOnline(7);
    expect(sender.results.size() == capacity && sender.results.front().battle_id() == 3
               && sender.results.back().battle_id() == capacity + 2,
           "queue overflow drops the oldest results and preserves newer results");
}
}  // namespace

void runBattleResultQueueTests()
{
    queuesUntilGameOnline();
    tracksAllGameInstances();
    retainsFailedSend();
    dropsOldestAtCapacity();
}
