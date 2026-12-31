// 无网络单测：驱动 BattleRoom 状态机，验证就绪、帧广播、投降 / 断线判负与结果上报。
// 通过 FakeSender 注入，不依赖 yasio / gateway。

#include "battle/BattleContent.h"
#include "battle/BattleRoom.h"
#include "battle/BattleRoomManager.h"
#include "test_support.h"
#include "battle/BattleTypes.h"
#include "battle/IBattleSender.h"

#include "mugen/conf/ReflectedConfig.h"
#include "mugen/sim/World.h"
#include "mugen/sim/BattleBootstrap.h"
#include "mugen/sim/input/InputSampler.h"
#include "mugen/sim/net/LockstepAuthority.h"
#include "mugen/sim/net/NetBattleSync.h"
#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/view/WorldView.h"

#include <cstdint>
#include <algorithm>
#include <cstdio>
#include <limits>
#include <string>
#include <vector>

namespace
{
using namespace battle_test;

// 构造单帧输入：槽位 0 方向 UpRight 并点按普攻。
PB::Battle::BattleLeaveReq makeLeave(std::uint32_t battleId)
{
    PB::Battle::BattleLeaveReq req;
    req.set_battle_id(battleId);
    return req;
}

PB::Battle::BattleInputPush makeInput(std::uint32_t battleId, std::uint32_t frame, bool withCommand)
{
    mugen::sim::PlayerInput input;
    input.slot = 0;
    if (withCommand)
    {
        input.direction = mugen::sim::InputDirection::UpRight;
        input.pressed   = mugen::sim::InputKey::Attack;
        input.released  = mugen::sim::InputKey::Attack;
    }

    PB::Battle::BattleInputPush push;
    push.set_battle_id(battleId);
    auto* f = push.add_inputs();
    f->set_frame(frame);
    f->set_input(mugen::sim::net::encodePlayerInput(input));
    return push;
}

void testReadyFlowAndFrames()
{
    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makeDuelConfig(1));
    expect(room != nullptr, "room created");

    // 就绪前不应广播。
    room->tick(0.016f);
    expect(sender.starts.empty(), "no start before ready");

    expect(room->markReady(1001), "session 1001 ready");
    room->tick(0.016f);
    expect(sender.starts.empty(), "no start while waiting for second player");

    expect(room->markReady(1002), "session 1002 ready");
    room->tick(0.016f);
    expect(sender.starts.size() == 2, "two start pushes after all ready");
    expect(sender.snapshots.empty(), "ordinary initial duel starts without snapshots");
    if (sender.starts.size() == 2)
    {
        expect(sender.starts[0].local_slot() == 0, "challenger local_slot=0");
        expect(sender.starts[1].local_slot() == 1, "target local_slot=1");
        expect(sender.starts[0].slot_count() == 2, "slot_count=2");
        expect(!sender.starts[0].resume() && !sender.starts[1].resume(), "initial start is not a resume");
        expect(sender.starts[0].frame_ms() == battle::kBattleFrameMs, "frame_ms=33");
        expect(sender.starts[0].input_delay_frames() == battle::kInputDelayFrames,
               "input_delay_frames=4");
    }

    // 提交槽位 0 第 1 帧输入后推进 ~100ms（约 3 帧）。
    room->submitInput(1001, makeInput(1, 1, true));
    room->tick(0.1f);
    expect(!sender.frames.empty(), "frames broadcast after ticking");

    bool sawFrame1 = false;
    bool sawWalkCommand = false;
    for (const auto& push : sender.frames)
    {
        for (const auto& confirmed : push.frames())
        {
            mugen::sim::FrameInput frameInput;
            if (!mugen::sim::net::decodeFrameInput(confirmed.input(), frameInput))
                continue;
            if (frameInput.frame == 1)
            {
                sawFrame1 = true;
                for (const auto& player : frameInput.players)
                    if (player.slot == 0 && player.direction == mugen::sim::InputDirection::UpRight &&
                        player.pressed == mugen::sim::InputKey::Attack)
                        sawWalkCommand = true;
            }
        }
    }
    expect(sawFrame1, "confirmed frame 1 broadcast");
    expect(sawWalkCommand, "submitted input round-trips into frame 1");

    // 违反边沿不变式的输入（按下但未按住、也未松开）在解码边界被拒绝，不进入确认帧。
    {
        mugen::sim::PlayerInput invalid;
        invalid.slot    = 0;
        invalid.pressed = mugen::sim::InputKey::Hotbar1;
        PB::Battle::BattleInputPush push;
        push.set_battle_id(1);
        const std::uint32_t badFrame = static_cast<std::uint32_t>(room->authority().currentFrame()) + 1;
        auto* f                      = push.add_inputs();
        f->set_frame(badFrame);
        f->set_input(mugen::sim::net::encodePlayerInput(invalid));
        mugen::sim::PlayerInput decoded;
        expect(!mugen::sim::net::decodePlayerInput(f->input(), decoded), "invalid input fails to decode");
        sender.frames.clear();
        room->submitInput(1001, push);
        room->tick(0.1f);
        bool sawBadFrame   = false;
        bool rejectedEdges = true;
        for (const auto& framePush : sender.frames)
            for (const auto& confirmed : framePush.frames())
            {
                mugen::sim::FrameInput frameInput;
                if (!mugen::sim::net::decodeFrameInput(confirmed.input(), frameInput) || frameInput.frame != badFrame)
                    continue;
                sawBadFrame = true;
                for (const auto& player : frameInput.players)
                    if (player.slot == 0 && player.pressed != mugen::sim::InputKey::None)
                        rejectedEdges = false;
            }
        expect(sawBadFrame, "frame after the invalid input is broadcast");
        expect(rejectedEdges, "invalid input is rejected instead of being applied");
    }
}

// 即使没有胜方，Duel 的两份客户端推送与 Game 结果也必须逐席一致。
void expectDuelSettlement(const FakeSender& sender, const battle::BattleRoomConfig& config, int32_t winnerCamp)
{
    expect(sender.ends.size() == config.players.size(), "end push broadcast to both sessions");
    expect(sender.results.size() == 1, "one result push to game");
    if (sender.results.empty())
        return;
    const auto& result = sender.results.front();
    expect(result.battle_id() == config.battleId && result.winner_camp() == winnerCamp &&
               result.mode() == PB::BattleInternal::BATTLE_MODE_DUEL && result.copy_id() == 0 &&
               result.party_dungeon_id() == 0 && result.pve_result() == PB::BattleInternal::PVE_RESULT_NONE,
           "duel result retains the winner without party metadata");
    for (const auto& push : sender.ends)
    {
        bool aligned = push.battle_id() == result.battle_id() && push.winner_camp() == result.winner_camp() &&
                       push.reason() == result.reason() && push.end_frame() == result.end_frame() &&
                       push.players_size() == static_cast<int>(config.players.size()) &&
                       push.players_size() == result.players_size();
        for (int i = 0; aligned && i < push.players_size(); ++i)
        {
            const auto& expected = config.players[i];
            const auto& actual = push.players(i);
            aligned = actual.player_id() == expected.playerId && actual.slot() == expected.slot &&
                      actual.camp() == expected.camp && actual.win() == (expected.camp == winnerCamp) &&
                      actual.SerializeAsString() == result.players(i).SerializeAsString();
        }
        expect(aligned, "duel End and result agree on every original seat and outcome");
    }
}

void testSurrenderForfeit()
{
    FakeSender sender;
    auto config = makeDuelConfig(2);
    std::swap(config.players[0].slot, config.players[1].slot);
    auto room = battle::BattleRoom::create(sender, config);
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);  // start

    room->handleLeave(1001, makeLeave(99));  // 其他战斗的投降请求被忽略
    expect(sender.ends.empty() && !room->finished(), "leave with mismatched battle_id ignored");

    room->handleLeave(1001, makeLeave(2));  // challenger (camp 2) surrenders

    expectDuelSettlement(sender, config, 8);
    if (!sender.results.empty())
        expect(sender.results[0].reason() == static_cast<int32_t>(battle::BattleEndReason::Surrender),
               "reason=Surrender");
}

// 按调度回调次数驱动，不用累计秒数作为循环条件，也不把回调数当成模拟帧号。
constexpr float kDuelCallbackDt = 1.0f / 30.0f;

void tickDuelCallbacks(battle::BattleRoomManager& manager, int count)
{
    for (int i = 0; i < count; ++i)
        manager.tickAll(kDuelCallbackDt);
}

void testNoReadyAbort()
{
    FakeSender sender;
    battle::BattleRoomManager manager(2, 2);
    expect(manager.createRoom(sender, makeDuelConfig(3)) == battle::CreateRoomResult::Ok, "no-ready duel created");
    auto* room = manager.findRoom(3);
    expect(room != nullptr, "no-ready duel registered");
    if (!room)
        return;
    manager.setSessionOnline(1002, false);

    tickDuelCallbacks(manager, 599);
    expect(room->waitingReady() && sender.results.empty(), "no-ready duel waits through callback 599 despite offline");
    expect(manager.activeSessionCount() == 2 && !manager.canAcceptSession(),
           "waiting duel reserves both sessions even with one offline");
    manager.tickAll(kDuelCallbackDt);

    expect(sender.starts.empty(), "no start without any ready");
    expect(manager.findRoom(3) == room && room->finished() && sender.results.size() == 1,
           "no-ready duel aborts on waiting callback 600");
    expect(!manager.findRoomBySession(1001) && !manager.findRoomBySession(1002) &&
               manager.activeSessionCount() == 0 && manager.canAcceptSession(),
           "ready timeout releases both sessions and capacity on the aborting tick");
    if (!sender.results.empty())
        expect(sender.results[0].reason() == static_cast<int32_t>(battle::BattleEndReason::Abort),
               "reason=Abort");
}

// 默认宽限在第 1800 次 float 累加后仍未到期；下一次回调必须先判负，不再模拟。
void expectDisconnectOnNextCallback(battle::BattleRoomManager& manager, const battle::BattleRoom& room,
                                    const FakeSender& sender, std::int32_t winnerCamp)
{
    const auto frame = room.authority().currentFrame();
    const auto broadcasts = sender.frames.size();
    expect(frame > 0 && !room.finished() && sender.results.empty() && sender.ends.empty(),
           "duel still running after offline callback 1800");
    manager.tickAll(kDuelCallbackDt);
    expect(room.finished() && sender.results.size() == 1, "offline callback 1801 produces exactly one result");
    expect(room.authority().currentFrame() == frame && sender.frames.size() == broadcasts,
           "disconnect resolves before simulation and frame broadcast");
    if (!sender.results.empty())
    {
        const auto& result = sender.results.front();
        expect(result.reason() == static_cast<std::int32_t>(battle::BattleEndReason::Disconnect) &&
                   result.winner_camp() == winnerCamp && result.end_frame() == frame,
               "disconnect awards the opponent at the last simulated frame");
    }
    expect(!sender.ends.empty() && sender.ends.front().end_frame() == frame &&
               sender.ends.front().winner_camp() == winnerCamp,
           "disconnect end push agrees with the authoritative result");
}

void testDisconnectForfeit()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    manager.createRoom(sender, makeDuelConfig(4));
    auto* room = manager.findRoom(4);
    room->markReady(1001);
    room->markReady(1002);
    manager.tickAll(kDuelCallbackDt);

    // 两个完整宽限会越过对局时限；先短暂断线，再验证新会话独享完整窗口。
    manager.setSessionOnline(1002, false);
    tickDuelCallbacks(manager, 300);
    expect(manager.rejoin(4, 22, 2002) == battle::RejoinResult::Ok && room->markReady(2002),
           "replacement session resumes before a second disconnect");
    manager.setSessionOnline(2002, false);
    tickDuelCallbacks(manager, 900);
    manager.setSessionOnline(2002, false);
    tickDuelCallbacks(manager, 900);
    expectDisconnectOnNextCallback(manager, *room, sender, 2);

    expect(manager.rejoin(4, 22, 3002) == battle::RejoinResult::Ended && !manager.findRoomBySession(3002),
           "expired duel rejects late rejoin without binding a route");
    tickDuelCallbacks(manager, 120);
    manager.collectGarbage();
    expect(manager.rejoin(4, 22, 3002) == battle::RejoinResult::NoBattle && !manager.findRoomBySession(3002) &&
               !manager.findRoomBySession(2002) && sender.results.size() == 1,
           "collected duel has no replacement route or duplicate result");
}

void testSimultaneousDuelDisconnects()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    manager.createRoom(sender, makeDuelConfig(74));
    auto* room = manager.findRoom(74);
    room->markReady(1001);
    room->markReady(1002);
    manager.tickAll(kDuelCallbackDt);

    // 通知顺序与建房顺序相反；同时到期时先遍历到的 1001 判负。
    manager.setSessionOnline(1002, false);
    manager.setSessionOnline(1001, false);
    tickDuelCallbacks(manager, 1800);
    expectDisconnectOnNextCallback(manager, *room, sender, 8);
}

void testWaitingOfflineThenLastCallbackRejoin()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    manager.createRoom(sender, makeDuelConfig(75));
    auto* room = manager.findRoom(75);
    room->markReady(1001);
    manager.setSessionOnline(1001, false);
    tickDuelCallbacks(manager, 599);
    expect(room->waitingReady() && sender.starts.empty(), "one ready offline player still waits for the peer");
    manager.tickAll(kDuelCallbackDt);
    expect(!room->waitingReady() && !room->finished() && room->authority().currentFrame() == 0,
           "offline preserves readiness and callback 600 starts without simulating");

    tickDuelCallbacks(manager, 1800);
    expect(!room->finished() && sender.results.empty() && room->authority().currentFrame() > 0,
           "waiting and start callbacks do not consume running grace");
    expect(manager.rejoin(75, 11, 2001) == battle::RejoinResult::Ok && !manager.findRoomBySession(1001) &&
               manager.findRoomBySession(2001) == room,
           "rejoin after running callback 1800 replaces the original route");
    manager.setSessionOnline(1001, false);
    manager.tickAll(kDuelCallbackDt);
    expect(!room->finished() && sender.snapshots.empty() && sender.results.empty(),
           "replacement survives the original deadline before Ready");
    expect(room->markReady(2001) && sender.snapshots.size() == 1 && sender.snapshotTo.front() == 2001 &&
               sender.snapshots.front().frame() == room->authority().currentFrame(),
           "replacement Ready receives the current snapshot");
    manager.tickAll(kDuelCallbackDt);
    expect(!sender.framesTo.empty() && sender.framesTo.back() == 2001,
           "stale offline notification does not stop frames to the replacement");
}

void testManagerRouting()
{
    FakeSender sender;
    battle::BattleRoomManager manager(1, 4);

    expect(manager.createRoom(sender, makeDuelConfig(5)) == battle::CreateRoomResult::Ok, "manager created room");
    auto* room = manager.findRoom(5);
    expect(room != nullptr, "find by battle id");
    if (!room)
        return;
    expect(manager.findRoomBySession(1001) == room, "find challenger by session");
    expect(manager.findRoomBySession(1002) == room, "find target by session");

    // 会话先释放，物理房间直到宽限期结束才腾出。
    room->handleLeave(1001, makeLeave(5));
    expect(manager.activeSessionCount() == 0 && !manager.canAcceptSession(),
           "ended waiting duel still occupies the only room slot");
    manager.collectGarbage();
    expect(manager.findRoom(5) == room, "room retained within destroy grace");

    manager.tickAll(battle::kEndDestroySeconds + 0.1f);
    manager.collectGarbage();
    expect(manager.findRoom(5) == nullptr && manager.canAcceptSession(), "room slot available after grace");
    expect(manager.findRoomBySession(1001) == nullptr, "session routing cleared after destroy");
}

void testDuelToPartySessionHandoff()
{
    FakeSender sender;
    // 留足第三间房的配额，避免容量检查掩盖活跃会话冲突。
    battle::BattleRoomManager manager(3, 4);
    expect(manager.createRoom(sender, makeDuelConfig(5)) == battle::CreateRoomResult::Ok, "handoff duel created");
    auto* room = manager.findRoom(5);
    expect(room != nullptr, "handoff duel registered");
    if (!room)
        return;
    room->markReady(1001);
    room->markReady(1002);
    manager.tickAll(kDuelCallbackDt);
    expect(!room->waitingReady() && !room->finished(), "duel running before session handoff");
    room->handleLeave(1001, makeLeave(5));

    // 投降和副本建房可能在同一次调度间隔内到达，不能依赖下一次 tick 或回收。
    expect(manager.createRoom(sender, makePartyDungeonConfig(6)) == battle::CreateRoomResult::Ok,
           "both duel sessions can enter a party dungeon immediately after surrender");
    auto* party = manager.findRoom(6);
    expect(party != nullptr && manager.roomCount() == 2 && manager.findRoom(5) == room,
           "party dungeon coexists with the retained duel");
    if (!party)
        return;
    expect(manager.findRoomBySession(1001) == party && manager.findRoomBySession(1002) == party &&
               manager.activeSessionCount() == 2,
           "both sessions route exclusively to the party dungeon");
    expect(manager.createRoom(sender, makeDuelConfig(7)) == battle::CreateRoomResult::SessionInUse &&
               !manager.findRoom(7),
           "active party sessions still block another duel");

    expect(party->markReady(1001) && party->markReady(1002), "both reused sessions ready in the party dungeon");
    manager.tickAll(kDuelCallbackDt);
    manager.collectGarbage();
    expect(manager.findRoom(5) == room, "duel retained while the party dungeon starts");

    manager.tickAll(battle::kEndDestroySeconds);
    manager.collectGarbage();
    expect(!manager.findRoom(5) && manager.roomCount() == 1, "only the ended duel is collected after grace");
    expect(manager.findRoom(6) == party && manager.findRoomBySession(1001) == party &&
               manager.findRoomBySession(1002) == party && manager.activeSessionCount() == 2,
           "collecting the old duel preserves both party routes");
    if (manager.findRoom(6) != party)
        return;
    const auto frame = party->authority().currentFrame();
    manager.tickAll(kDuelCallbackDt);
    expect(!party->finished() && party->authority().currentFrame() > frame,
           "party dungeon continues advancing after duel collection");
    expect(sender.results.size() == 1 && sender.results.front().battle_id() == 5,
           "session handoff and collection leave exactly one duel result");
}

// 帮助：按槽位构造一帧输入（经 InputSampler 采样跑动方向）。
PB::Battle::BattleInputPush makeRunInput(const battle::BattleRoom& room, std::uint32_t battleId, std::uint32_t slot,
                                         std::uint32_t frame)
{
    // 朝出生朝向（对手方向）跑，避免撞到地图边界。
    const auto& world = room.authority().world();
    const auto entity = mugen::sim::view::playerEntity(world, slot);
    const int toward  = world.ecs().get<mugen::sim::TransformComponent>(entity).towardX;
    mugen::sim::InputSampler sampler;
    sampler.setDirectionKey(toward > 0 ? mugen::sim::DirectionKey::Right : mugen::sim::DirectionKey::Left, true);
    const mugen::sim::PlayerInput input = sampler.sample(slot);

    PB::Battle::BattleInputPush push;
    push.set_battle_id(battleId);
    auto* f = push.add_inputs();
    f->set_frame(frame);
    f->set_input(mugen::sim::net::encodePlayerInput(input));
    return push;
}

float heroX(const battle::BattleRoom& room, std::uint32_t slot)
{
    const auto& world = room.authority().world();
    const auto entity = mugen::sim::view::playerEntity(world, slot);
    return world.ecs().get<mugen::sim::TransformComponent>(entity).position.x.toFloatForRender();
}

// 以 1/30 秒步长推进房间。
void tickFor(battle::BattleRoom& room, float seconds)
{
    const float step = 1.0f / 30.0f;
    for (float t = 0.0f; t < seconds; t += step)
        room.tick(step);
}

std::size_t countTo(const std::vector<std::uint32_t>& sessions, std::uint32_t session)
{
    std::size_t n = 0;
    for (const auto s : sessions)
        if (s == session)
            ++n;
    return n;
}

void testOfflineKeepsBattleRunningAndStandsStill()
{
    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makeDuelConfig(10));
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);  // start

    // 槽位 1 在第 1 帧开始向右跑，跑动命令是边沿触发的：断线后若不松开按键会一直跑下去。
    tickFor(*room, 1.0f);  // 跳过开场阶段
    const float xStart = heroX(*room, 1);
    room->submitInput(1002, makeRunInput(*room, 10, 1, static_cast<std::uint32_t>(room->authority().currentFrame() + 1)));
    tickFor(*room, 0.5f);
    const float xRunning = heroX(*room, 1);
    expect(room->authority().currentFrame() > 10, "battle advances before offline");

    room->setSessionOnline(1002, false);
    const std::uint64_t frameAtOffline = room->authority().currentFrame();
    const std::size_t framesToOfflineBefore = countTo(sender.framesTo, 1002);
    tickFor(*room, 1.0f);  // 先让待机命令生效、角色停稳
    const float xSettled = heroX(*room, 1);
    tickFor(*room, 3.0f);
    const float xLater = heroX(*room, 1);

    expect(room->authority().currentFrame() > frameAtOffline + 60, "battle keeps running while slot is offline");
    expect(sender.results.empty(), "no forfeit within reconnect grace");
    expect(!room->finished(), "room not finished while slot is offline");
    expect(countTo(sender.framesTo, 1002) == framesToOfflineBefore, "no frames sent to the offline session");
    expect(countTo(sender.framesTo, 1001) > framesToOfflineBefore, "online peer keeps receiving frames");
    std::printf("slot1 x: start %.2f running %.2f settled %.2f later %.2f\n", xStart, xRunning, xSettled, xLater);
    expect(xRunning != xStart, "slot actually ran before going offline");
    expect(xLater == xSettled, "offline slot stands still (no stuck key)");
}

// 分开的消息列表无法验证跨类型顺序。记录 resume 后应立即收到快照的会话，不约束槽位间顺序。
class DuelStartRecorder final : public battle::IBattleSender
{
public:
    FakeSender received;

    void sendStart(std::uint32_t session, const PB::Battle::BattleStartPush& push) override
    {
        expect(m_pendingSnapshot == 0, "no other Start intervenes before a resume snapshot");
        received.sendStart(session, push);
        if (push.resume())
            m_pendingSnapshot = session;
    }

    void sendSnapshot(std::uint32_t session, const PB::Battle::BattleSnapshotPush& push) override
    {
        expect(m_pendingSnapshot == session, "snapshot immediately follows resume Start for the same session");
        m_pendingSnapshot = 0;
        received.sendSnapshot(session, push);
    }

    void sendFrames(std::uint32_t session, const PB::Battle::BattleFramesPush& push) override
    {
        expect(m_pendingSnapshot == 0, "no confirmation precedes its resume snapshot");
        received.sendFrames(session, push);
    }

    void sendEnd(std::uint32_t, const PB::Battle::BattleEndPush&) override { expect(false, "unexpected duel end"); }
    void sendResult(const PB::BattleInternal::BattleResultReq&) override { expect(false, "unexpected duel result"); }

private:
    std::uint32_t m_pendingSnapshot = 0;
};

void testRejoinWhileWaitingRequiresNewReady()
{
    DuelStartRecorder recorder;
    const auto& sender = recorder.received;
    auto room = battle::BattleRoom::create(recorder, makeDuelConfig(6));
    expect(room->markReady(1001), "original session ready before disconnect");
    room->setSessionOnline(1001, false);
    std::uint32_t oldSession = 0;
    expect(room->rejoin(11, 2001, oldSession) == battle::RejoinResult::Ok, "duel rejoin accepted while waiting");
    expect(room->markReady(1002), "peer ready after rejoin");
    room->tick(0.016f);
    expect(room->waitingReady() && sender.starts.empty() && sender.snapshots.empty(),
           "old session readiness cannot start the duel");

    expect(room->markReady(2001), "replacement session ready");
    room->tick(0.016f);
    expect(sender.starts.size() == 2 && countTo(sender.startTo, 2001) == 1 && countTo(sender.startTo, 1002) == 1,
           "both current sessions receive exactly one start");
    expect(sender.snapshots.size() == 1 && sender.snapshotTo.front() == 2001 && sender.frames.empty(),
           "only the replacement receives a snapshot before any confirmation");
    if (sender.snapshots.size() != 1)
        return;
    const auto& snapshot = sender.snapshots.front();
    for (std::size_t i = 0; i < sender.starts.size(); ++i)
    {
        const auto& start = sender.starts[i];
        const bool replacement = sender.startTo[i] == 2001;
        expect(start.resume() == replacement && start.battle_id() == room->battleId() &&
                   start.local_slot() == (replacement ? 0u : 1u) && start.slot_count() == 2 && !start.setup().empty() &&
                   start.players_size() == 2 && start.players(start.local_slot()).player_id() == (replacement ? 11 : 22),
               "only the replacement resumes and both sessions keep the original duel setup and slots");
        expect(start.start_server_time_ms() != 0 && start.start_server_time_ms() == snapshot.server_time_ms(),
               "both starts and the frame-zero snapshot share the initial server clock");
    }

    mugen::ByteBuffer bytes;
    for (const char byte : snapshot.world())
        bytes.writeByte(static_cast<std::uint8_t>(byte));
    bytes.writeFinish();
    mugen::sim::World restored;
    const bool loaded = restored.deserialize(bytes);
    expect(loaded && snapshot.battle_id() == room->battleId() && snapshot.frame() == 0 && restored.frame() == 0 &&
               room->authority().currentFrame() == 0 && restored.hash() == room->authority().world().hash(),
           "waiting rejoin restores the authoritative frame-zero world for this duel");
    if (!loaded)
        return;

    expect(room->markReady(2001) && room->markReady(1002) && sender.starts.size() == 2 && sender.snapshots.size() == 1,
           "duplicate Ready never repeats either bootstrap");
    room->submitInput(2001, makeInput(6, 1, true));
    room->tick(kDuelCallbackDt);
    expect(sender.frames.size() == 2 && countTo(sender.framesTo, 2001) == 1 && countTo(sender.framesTo, 1002) == 1,
           "both current sessions receive the first confirmation");
    for (std::size_t i = 0; i < sender.frames.size(); ++i)
    {
        if (sender.framesTo[i] != 2001)
            continue;
        const auto& push = sender.frames[i];
        mugen::sim::FrameInput input;
        const bool decoded = push.battle_id() == room->battleId() && push.frames_size() == 1 &&
                             push.frames(0).frame() == 1 &&
                             mugen::sim::net::decodeFrameInput(push.frames(0).input(), input) &&
                             input.frame == 1;
        expect(decoded, "replacement receives frame one directly after the snapshot");
        if (!decoded)
            return;
        expect(std::any_of(input.players.begin(), input.players.end(), [](const auto& player) {
                   return player.slot == 0 && player.pressed == mugen::sim::InputKey::Attack;
               }), "first confirmation carries replacement input for its original slot");
        restored.tick(input);
        expect(restored.frame() == 1 && restored.hash() == room->authority().world().hash(),
               "first confirmed frame continues the restored world at the authoritative hash");
    }
}

void testBothWaitingSlotsRejoin()
{
    DuelStartRecorder recorder;
    const auto& sender = recorder.received;
    battle::BattleRoomManager manager;
    manager.createRoom(recorder, makeDuelConfig(76));
    auto* room = manager.findRoom(76);
    const auto originalSetup = mugen::sim::net::encodeWorldSetup(room->authority().world().setup());
    manager.setSessionOnline(1001, false);
    manager.setSessionOnline(1002, false);
    expect(manager.rejoin(76, 11, 2001) == battle::RejoinResult::Ok && room->markReady(2001),
           "first replacement readies while the peer is absent");
    expect(manager.rejoin(76, 11, 3001) == battle::RejoinResult::Ok && !manager.findRoomBySession(2001) &&
               !room->markReady(2001), "second rebind retires the intermediate session");
    expect(manager.rejoin(76, 22, 1002) == battle::RejoinResult::Ok && room->markReady(1002),
           "peer rejoins before initial start even with the same session id");
    manager.tickAll(kDuelCallbackDt);
    expect(room->waitingReady() && sender.starts.empty() && sender.snapshots.empty(),
           "intermediate Ready does not survive the second rebind");
    expect(room->markReady(3001) && room->markReady(3001), "latest session can repeat Ready before start");
    manager.tickAll(kDuelCallbackDt);
    expect(sender.starts.size() == 2 && sender.snapshots.size() == 2 && sender.frames.empty(),
           "two waiting rejoins produce exactly two bootstrap pairs before frame one");
    for (const auto session : {3001u, 1002u})
        expect(countTo(sender.startTo, session) == 1 && countTo(sender.snapshotTo, session) == 1,
               "only the latest session for each slot receives one Start and one snapshot");
    for (std::size_t i = 0; i < sender.starts.size(); ++i)
        expect(sender.starts[i].resume() && sender.starts[i].local_slot() == (sender.startTo[i] == 3001 ? 0u : 1u) &&
                   sender.starts[i].setup() == originalSetup,
               "both waiting replacements resume their own slot with the original setup bytes");
    if (sender.snapshots.size() == 2)
        expect(sender.snapshots[0].frame() == 0 && sender.snapshots[1].frame() == 0 &&
                   !sender.snapshots[0].world().empty() && sender.snapshots[0].world() == sender.snapshots[1].world(),
               "both replacements receive the same authoritative frame-zero world");
}

// Duel 重绑后接收请求和开始投递是两道不同的门；旧会话的回显不能串到新会话。
void testDuelRejoinBeforeReadyRequests()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    const auto config = makeDuelConfig(77);
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok, "Duel rejoin request room creates");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.0f);
    PB::Battle::BattleResyncReq resync;
    resync.set_battle_id(config.battleId);
    room->handleResync(1001, resync);
    PB::Battle::BattleInputPush pending;
    pending.set_battle_id(config.battleId);
    pending.set_client_time_ms(111);
    room->submitInput(1001, pending);
    expect(manager.rejoin(config.battleId, 11, 2001) == battle::RejoinResult::Ok &&
               !manager.findRoomBySession(1001) && manager.findRoomBySession(2001) == room &&
               !room->hasSession(1001) && !room->markReady(1001), "Duel moves only the current session route");
    room->handleResync(1001, resync);
    room->handleResync(2001, resync);
    room->handleResync(2001, resync);
    expect(sender.snapshotTo == std::vector<std::uint32_t>{1001, 2001} && countTo(sender.startTo, 2001) == 0,
           "Duel rejoin resets resync cooldown and accepts one request before Ready");
    room->submitInput(1001, makeInput(config.battleId, 1, true));
    expect(room->authority().needsInput(0, 1), "the replaced Duel session cannot submit input");
    room->submitInput(2001, makeInput(config.battleId, 1, true));
    expect(!room->authority().needsInput(0, 1), "the new Duel session can submit input before Ready");
    room->tick(0.034f);
    mugen::sim::FrameInput frame;
    expect(sender.framesTo == std::vector<std::uint32_t>{1002} && sender.frames.front().frames_size() == 1 &&
               mugen::sim::net::decodeFrameInput(sender.frames.front().frames(0).input(), frame) &&
               frame.frame == 1 && frame.players.size() == 2 && frame.players[0].slot == 0 &&
               frame.players[0].direction == mugen::sim::InputDirection::UpRight,
           "only the synchronized peer receives the confirmed pre-Ready Duel input");
    expect(room->markReady(2001) && room->markReady(2001) && countTo(sender.startTo, 2001) == 1 &&
               sender.starts.back().resume() && sender.starts.back().local_slot() == 0 &&
               countTo(sender.snapshotTo, 2001) == 2 && sender.snapshots.back().frame() == 1,
           "Ready delivers exactly one resume and snapshot independent of explicit resync cooldown");
    room->handleResync(2001, resync);
    expect(countTo(sender.snapshotTo, 2001) == 2, "Ready does not reset the new session's resync cooldown");
    const auto checkEcho = [&](std::uint64_t expected) {
        const auto first = sender.frames.size();
        room->tick(0.034f);
        expect(sender.frames.size() == first + 2 && sender.framesTo[first] == 2001 &&
                   sender.frames[first].echo_client_time_ms() == expected && sender.framesTo[first + 1] == 1002 &&
                   sender.frames[first + 1].echo_client_time_ms() == 0,
               "Duel echoes only the current session's pending timestamp, once");
    };
    checkEcho(0);
    pending.set_client_time_ms(222);
    room->submitInput(2001, pending);
    checkEcho(222);
    checkEcho(0);
}

void testRejoinWithinGraceRestoresInput(std::int32_t petId = 0)
{
    FakeSender sender;
    auto config = makeDuelConfig(11);
    selectWeapon(config.players[1], 144001);
    config.players[1].appearance.set_pet_id(petId);
    const auto frozen = config.players[1].appearance.SerializeAsString();
    auto room = battle::BattleRoom::create(sender, config);
    expect(room != nullptr, "valid Duel follower choice admitted");
    if (!room)
        return;
    selectWeapon(config.players[1], 0);
    config.players[1].appearance.set_pet_id(0);
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);  // start
    tickFor(*room, 0.3f);

    room->setSessionOnline(1002, false);
    tickFor(*room, 20.0f);
    expect(sender.results.empty(), "no forfeit after 20s offline");

    std::uint32_t oldSession = 0;
    const auto result = room->rejoin(22, 2002, oldSession);
    expect(result == battle::RejoinResult::Ok, "rejoin accepted within grace");
    expect(oldSession == 1002, "rejoin reports the replaced session");
    expect(room->hasSession(2002) && !room->hasSession(1002), "slot rebound to the new session");

    // 新会话在发 BattleReadyReq 前不接收帧。
    const std::size_t startsBefore = sender.starts.size();
    tickFor(*room, 0.5f);
    expect(countTo(sender.framesTo, 2002) == 0, "no frames before the rejoined client is ready");
    expect(sender.starts.size() == startsBefore, "no start push before ready");

    expect(room->markReady(2002), "rejoined session ready");
    expect(countTo(sender.startTo, 2002) == 1, "start push re-sent to the new session");
    expect(countTo(sender.snapshotTo, 2002) == 1, "snapshot sent right after the start push");
    if (!sender.snapshots.empty())
    {
        const auto& snap = sender.snapshots.back();
        mugen::ByteBuffer bytes;
        for (const char byte : snap.world())
            bytes.writeByte(static_cast<std::uint8_t>(byte));
        bytes.writeFinish();
        mugen::sim::World restored;
        expect(restored.deserialize(bytes) && restored.setup().players.size() == 2 &&
                   restored.setup().players[1].currentWeaponId == mugen::conf::WeaponId{144001} &&
                   restored.hash() == room->authority().world().hash(), "rejoin snapshot preserves frozen weapon and hash");
        expect(snap.frame() == room->authority().currentFrame(), "snapshot frame is the current frame");
        expect(!snap.world().empty() && snap.server_time_ms() != 0, "snapshot carries world and server time");
    }
    if (!sender.starts.empty())
    {
        const auto& start = sender.starts.back();
        expect(start.resume(), "re-sent start is flagged resume (snapshot follows)");
        expect(start.setup() == sender.starts.front().setup() && start.players_size() == 2 &&
                   start.players(1).appearance().current_weapon_id() == 144001,
               "rejoin repeats original setup bytes and weapon appearance");
        expect(sender.starts.front().players_size() == 2 && start.players_size() == 2 &&
                   sender.starts.front().players(1).appearance().SerializeAsString() == frozen &&
                   start.players(1).appearance().SerializeAsString() == frozen,
               "initial and resume Start keep the exact original follower appearance");
        expect(start.local_slot() == 1 && start.players_size() == 2, "re-sent start keeps slot and players");
        expect(start.players(0).name() == "Alice" && start.players(1).name() == "Bob",
               "re-sent start keeps player list");
    }

    // 旧会话的输入被拒绝，新会话的输入生效。
    const std::size_t framesToNewBefore = countTo(sender.framesTo, 2002);
    room->submitInput(1002, makeRunInput(*room, 11, 1, static_cast<std::uint32_t>(room->authority().currentFrame() + 2)));
    room->submitInput(2002, makeRunInput(*room, 11, 1, static_cast<std::uint32_t>(room->authority().currentFrame() + 2)));
    const float xBefore = heroX(*room, 1);
    tickFor(*room, 0.5f);
    expect(countTo(sender.framesTo, 2002) > framesToNewBefore, "frames flow to the new session after sync");
    expect(heroX(*room, 1) != xBefore, "input from the rejoined session drives the slot");

    // 断线计时已清除：超过原宽限也不会判负。
    tickFor(*room, battle::kDefaultReconnectGraceSeconds + 1.0f);
    expect(sender.results.empty(), "no forfeit after rejoin");
    expect(!room->finished(), "room still running after rejoin");
}

void testForfeitAfterConfiguredGrace()
{
    FakeSender sender;
    auto config = makeDuelConfig(12);
    config.reconnectGraceSeconds = 5.0f;
    auto room = battle::BattleRoom::create(sender, config);
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);  // start

    room->setSessionOnline(1001, false);
    tickFor(*room, 4.5f);
    expect(sender.results.empty(), "no forfeit before configured grace elapses");
    tickFor(*room, 1.0f);
    expect(sender.results.size() == 1, "forfeit once configured grace elapses");
    if (!sender.results.empty())
    {
        expect(sender.results[0].reason() == static_cast<int32_t>(battle::BattleEndReason::Disconnect),
               "reason=Disconnect");
        expect(sender.results[0].winner_camp() == 8, "online opponent (camp 8) wins");
    }
}

void testRejoinRejectedAfterEnd()
{
    FakeSender sender;
    battle::BattleRoomManager manager(10, 20);
    manager.createRoom(sender, makeDuelConfig(13));
    auto* room = manager.findRoom(13);
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);

    expect(manager.rejoin(999, 22, 3002) == battle::RejoinResult::NoBattle, "rejoin unknown battle");
    expect(manager.rejoin(13, 777, 3002) == battle::RejoinResult::NoPlayer, "rejoin unknown player");
    expect(manager.rejoin(13, 22, 3002) == battle::RejoinResult::Ok, "manager rejoin ok");
    expect(manager.findRoomBySession(3002) == room, "new session routes to the room");
    expect(manager.findRoomBySession(1002) == nullptr, "old session route removed");

    room->handleLeave(1001, makeLeave(13));
    expect(manager.rejoin(13, 22, 3003) == battle::RejoinResult::Ended, "rejoin after end rejected");
}

void testLateReadySlotGetsStartAndSnapshot()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    manager.createRoom(sender, makeDuelConfig(14));
    auto* room = manager.findRoom(14);
    room->markReady(1001);
    tickDuelCallbacks(manager, 599);
    expect(room->waitingReady() && sender.starts.empty(), "single ready player waits through callback 599");
    manager.tickAll(kDuelCallbackDt);
    expect(!room->waitingReady() && !room->finished(), "single ready player starts on callback 600");
    tickFor(*room, 1.0f);
    expect(countTo(sender.startTo, 1001) == 1, "ready slot got the start push");
    expect(countTo(sender.startTo, 1002) == 0, "absent slot is not pushed before it is ready");
    expect(countTo(sender.framesTo, 1002) == 0, "no frames to a slot that has not synced");

    room->markReady(1002);
    expect(countTo(sender.startTo, 1002) == 1 && countTo(sender.snapshotTo, 1002) == 1,
           "late slot gets start + snapshot when it becomes ready");
    tickFor(*room, 0.3f);
    expect(countTo(sender.framesTo, 1002) > 0, "late slot receives frames after syncing");
}

void testStartCarriesAppearance()
{
    FakeSender sender;
    auto config = makeDuelConfig(15);
    selectWeapon(config.players[0], 144001);
    config.players[0].appearance.add_fashions()->set_config_id(900);
    config.players[1].appearance.set_pet_id(17102);
    auto request = createRequest(config);
    request.clear_mode();
    PB::BattleInternal::BattleCreateReq decoded;
    expect(decoded.ParseFromString(request.SerializeAsString()), "default Duel request decodes");
    const auto parsed = battle::battleRoomConfigFromRequest(decoded, 60.0f);
    expect(parsed && parsed->mode == battle::BattleMode::Duel, "absent mode selects Duel");
    if (!parsed)
        return;
    auto room = battle::BattleRoom::create(sender, *parsed);
    expect(room != nullptr, "real weapon and explicit zero admitted together");
    if (!room)
        return;
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);

    expect(!sender.starts.empty(), "start pushed");
    if (sender.starts.empty())
        return;
    const auto& start = sender.starts[0];
    expect(start.players_size() == 2, "players carried");
    if (start.players_size() == 2)
    {
        expect(start.players(0).appearance().current_weapon_id() == 144001 &&
                   start.players(0).appearance().fashions_size() == 1 &&
                   start.players(0).appearance().fashions(0).config_id() == 900,
               "player 0 appearance forwarded to start push");
        expect(start.players(1).appearance().has_current_weapon_id() &&
                   start.players(1).appearance().current_weapon_id() == 0 && start.players(1).appearance().pet_id() == 17102,
               "explicit zero survives appearance forwarding");
    }
    // 外观只是表现层数据：不进入 WorldSetup。
    mugen::sim::WorldSetup setup;
    expect(mugen::sim::net::decodeWorldSetup(start.setup(), setup), "setup decodes");
    expect(setup.copyId == 0, "room/PVP request does not infer a PvE copy");
    expect(setup.pvp && setup.players.size() == 2 && setup.players[0].currentWeaponId == mugen::conf::WeaponId{144001} &&
               mugen::loadout::weaponLeafId(setup.players[0]) == mugen::conf::SkillLeafId{90001} &&
               setup.players[1].currentWeaponId == mugen::conf::WeaponId::None &&
               mugen::loadout::weaponLeafId(setup.players[1]) == mugen::conf::SkillLeafId::None,
           "Duel setup freezes real weapon and default without a weapon entry");
}

void testFollowerRequestBoundary()
{
    constexpr std::int32_t valid = 17102;
    constexpr std::int32_t noSpine = 17215;
    constexpr auto unknown = std::numeric_limits<std::int32_t>::max();
    const auto& tables = mugen::conf::Config::instance();
    const auto* pet = tables.find<mugen::conf::PetConfig>(valid);
    expect(pet && pet->spineId > 0 && tables.find<mugen::conf::ResSpineConfig>(pet->spineId),
           "positive control has a registered Spine");
    const auto* unlinked = tables.find<mugen::conf::PetConfig>(noSpine);
    expect(unlinked && unlinked->spineId == 0, "negative control is a known pet with zero Spine");
    expect(!tables.find<mugen::conf::PetConfig>(unknown), "unknown control is not a pet key");

    // 两种模式都先过合法请求。每次只替换一席的跟随，再用相同房号和会话重试。
    for (const auto& config : {makeDuelConfig(90), makePartyDungeonConfig(91, 4)})
    {
        FakeSender sender;
        battle::BattleRoomManager manager;
        const auto decode = [](const auto& request) {
            PB::BattleInternal::BattleCreateReq wire;
            expect(wire.ParseFromString(request.SerializeAsString()), "follower create request decodes");
            return battle::battleRoomConfigFromRequest(wire, 60.0f);
        };
        auto request = createRequest(config);
        const auto empty = decode(request);
        expect(empty && manager.createRoom(sender, *empty) == battle::CreateRoomResult::Ok,
               "no follower is valid for every seat");
        expect(manager.cancelRoom(config.battleId) == battle::CancelRoomResult::Ok, "release no-follower control");
        for (auto& player : *request.mutable_players())
            player.mutable_appearance()->set_pet_id(valid);
        const auto control = decode(request);
        expect(control && manager.createRoom(sender, *control) == battle::CreateRoomResult::Ok,
               "registered followers admitted for the full roster");
        if (!control)
            continue;
        expect(manager.cancelRoom(config.battleId) == battle::CancelRoomResult::Ok, "release registered control");
        for (int index = 0; index < request.players_size(); ++index)
        {
            for (std::int32_t id : {-1, unknown, noSpine})
            {
                auto bad = request;
                bad.mutable_players(index)->mutable_appearance()->set_pet_id(id);
                const auto parsed = decode(bad);
                expect(parsed && parsed->players.size() == config.players.size() &&
                           parsed->players[index].appearance.pet_id() == id,
                       "invalid follower reaches creation unchanged");
                if (!parsed)
                    continue;
                expect(!battle::BattleRoom::create(sender, *parsed), "direct room creation rejects the bad seat");
                expect(manager.createRoom(sender, *parsed) == battle::CreateRoomResult::Rejected,
                       "invalid follower uses the existing setup rejection");
                expect(!manager.findRoom(config.battleId) && manager.roomCount() == 0 && manager.activeSessionCount() == 0,
                       "rejected follower leaves no room or session registrations");
                for (const auto& seat : config.players)
                    expect(!manager.findRoomBySession(seat.sessionId), "no seat retains a route");
                expect(manager.createRoom(sender, *control) == battle::CreateRoomResult::Ok,
                       "same room and sessions are immediately reusable");
                expect(manager.cancelRoom(config.battleId) == battle::CancelRoomResult::Ok, "release retry control");
            }
        }
        expect(sender.starts.empty() && sender.results.empty(), "no start or settlement for rejected or canceled rooms");
    }
}

void testWeaponRequestBoundary()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    const auto config = makeDuelConfig(88);
    const auto reject = [&](auto mutate, const char* reason) {
        auto request = createRequest(config);
        mutate(*request.mutable_players(0));
        PB::BattleInternal::BattleCreateReq decoded;
        expect(decoded.ParseFromString(request.SerializeAsString()), "malformed selection survives wire parse");
        const auto parsed = battle::battleRoomConfigFromRequest(decoded, 60.0f);
        expect(parsed && manager.createRoom(sender, *parsed) == battle::CreateRoomResult::Rejected, reason);
        expect(!manager.findRoom(config.battleId) && !manager.findRoomBySession(1001) && !manager.findRoomBySession(1002),
               "rejected selection publishes no room or routes");
    };
    reject([](auto& p) { p.clear_current_weapon_id(); }, "missing spec selection rejected");
    reject([](auto& p) { p.clear_appearance(); }, "missing appearance rejected");
    reject([](auto& p) { p.mutable_appearance()->clear_current_weapon_id(); }, "missing projection rejected");
    for (const int id : {-1, 99999999})
        reject([id](auto& p) {
            p.set_current_weapon_id(id);
            p.mutable_appearance()->set_current_weapon_id(id);
        }, "negative or unknown selection rejected even when projections match");
    reject([](auto& p) { p.mutable_appearance()->set_current_weapon_id(144001); }, "mismatched weapon rejected");
    reject([](auto& p) { p.mutable_appearance()->set_class_id(4); }, "mismatched appearance class rejected");
    reject([&](auto& p) { p.set_profession_id(config.players[1].professionId); }, "foreign profession rejected");
}

void testProfessionSkillAuthorizationBoundary()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    const auto defaults = makeDuelConfig(92);
    const auto decode = [](const PB::BattleInternal::BattleCreateReq& request) {
        PB::BattleInternal::BattleCreateReq wire;
        expect(wire.ParseFromString(request.SerializeAsString()), "authorization request decodes from wire");
        return battle::battleRoomConfigFromRequest(wire, 60.0f);
    };
    const auto reject = [&](const auto& request, const char* message) {
        const auto parsed = decode(request);
        expect(parsed && manager.createRoom(sender, *parsed) == battle::CreateRoomResult::Rejected, message);
        expect(manager.roomCount() == 0 && manager.activeSessionCount() == 0,
               "rejected authorization publishes no room or routes");
    };

    const auto empty = createRequest(defaults);
    const auto parsedEmpty = decode(empty);
    expect(parsedEmpty && parsedEmpty->players[0].confirmedProfessionSkillRuleIds &&
               parsedEmpty->players[0].confirmedProfessionSkillRuleIds->empty() &&
               manager.createRoom(sender, *parsedEmpty) == battle::CreateRoomResult::Ok,
           "explicit empty authorization survives wire and admits ordinary loadout");
    expect(manager.cancelRoom(defaults.battleId) == battle::CancelRoomResult::Ok, "release empty authorization room");
    auto missing = empty;
    missing.mutable_players(0)->clear_profession_skill_authorization();
    const auto parsedMissing = decode(missing);
    expect(parsedMissing && !parsedMissing->players[0].confirmedProfessionSkillRuleIds,
           "missing authorization remains absent after wire decoding");
    reject(missing, "missing authorization is not an explicit empty grant and cannot create a room");

    // 真实分支的资格从 spec 注入，不由栏位或外观推断。
    constexpr std::int32_t ruleId = 1;
    auto authorized = empty;
    auto& hero = *authorized.mutable_players(0);
    hero.set_class_id(1);
    hero.set_profession_id(11);
    hero.set_level(20);
    hero.mutable_appearance()->set_class_id(1);
    hero.mutable_appearance()->set_level(20);
    hero.clear_hotbar();
    auto* restricted = hero.add_hotbar();
    restricted->set_slot(1);
    restricted->set_leaf_id(11040);
    hero.mutable_profession_skill_authorization()->add_confirmed_rule_ids(ruleId);

    for (const auto& ids : std::vector<std::vector<std::int32_t>>{
             {0}, {-1}, {std::numeric_limits<std::int32_t>::max()}, {ruleId, ruleId}, {2, ruleId}})
    {
        auto tampered = authorized;
        auto* authorization = tampered.mutable_players(0)->mutable_profession_skill_authorization();
        authorization->clear_confirmed_rule_ids();
        for (const auto id : ids)
            authorization->add_confirmed_rule_ids(id);
        reject(tampered, "nonpositive, unknown, duplicate or descending rule ids reject the room");
    }
    auto tampered = authorized;
    tampered.mutable_players(0)->mutable_profession_skill_authorization()->clear_confirmed_rule_ids();
    reject(tampered, "explicit empty proof does not grant a restricted hotbar leaf");
    tampered = authorized;
    tampered.mutable_players(0)->set_profession_id(12);
    reject(tampered, "a permitted sibling branch still cannot equip this branch's restricted leaf");
    tampered = authorized;
    tampered.mutable_players(0)->mutable_appearance()->set_level(19);
    reject(tampered, "appearance level must agree with the frozen spec level");
    tampered.mutable_players(0)->set_level(19);
    tampered.mutable_players(0)->clear_hotbar();
    reject(tampered, "known rule below minimum level rejects even without a restricted hotbar leaf");
    tampered = empty;
    auto& otherClass = *tampered.mutable_players(0);
    otherClass.set_level(20);
    otherClass.mutable_appearance()->set_level(20);
    otherClass.clear_hotbar();
    otherClass.mutable_profession_skill_authorization()->add_confirmed_rule_ids(ruleId);
    reject(tampered, "known rule for another class rejects even without a restricted hotbar leaf");
    tampered = authorized;
    tampered.mutable_players(0)->set_profession_id(1);
    tampered.mutable_players(0)->clear_hotbar();
    reject(tampered, "known rule for an unqualified base profession rejects without a restricted hotbar leaf");

    const auto parsed = decode(authorized);
    const std::vector expectedIds{static_cast<mugen::conf::ProfessionSkillAccessRuleId>(ruleId)};
    expect(parsed && parsed->players[0].confirmedProfessionSkillRuleIds == expectedIds &&
               manager.createRoom(sender, *parsed) == battle::CreateRoomResult::Ok,
           "matching frozen class, profession, level and rule admit a restricted skill");
    auto* room = manager.findRoom(defaults.battleId);
    if (!room)
        return;
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    // 重入只改会话，不带新资格，也不能从变更后的原请求重新生成装配。
    hero.mutable_profession_skill_authorization()->clear_confirmed_rule_ids();
    manager.setSessionOnline(1001, false);
    expect(manager.rejoin(defaults.battleId, defaults.players[0].playerId, 2001) == battle::RejoinResult::Ok &&
               room->markReady(2001), "authorized Duel seat can rejoin with its original setup");
    mugen::sim::WorldSetup resumed;
    expect(sender.starts.size() == 3 && sender.starts.back().resume() &&
               sender.starts.back().setup() == sender.starts.front().setup() &&
               mugen::sim::net::decodeWorldSetup(sender.starts.back().setup(), resumed) &&
               resumed.players.size() == 2 && resumed.players[0].confirmedProfessionSkillRuleIds == expectedIds &&
               resumed.players[1].confirmedProfessionSkillRuleIds.empty(),
           "Duel resume repeats the original typed authorization for both seats");
    mugen::sim::World restored;
    if (!sender.snapshots.empty())
    {
        const auto& snapshot = sender.snapshots.back().world();
        mugen::ByteBuffer bytes(reinterpret_cast<const std::uint8_t*>(snapshot.data()),
                                static_cast<std::uint32_t>(snapshot.size()));
        expect(restored.deserialize(bytes) && restored.setup().players.size() == 2 &&
                   restored.setup().players[0].confirmedProfessionSkillRuleIds == expectedIds,
               "Duel resume snapshot retains original authorization");
    }
    else
        expect(false, "Duel resume snapshot is delivered");
}

void testRejectsInvalidClass()
{
    FakeSender sender;
    auto retiredFighter = makeDuelConfig(16);
    retiredFighter.players[0].classId = 3;
    retiredFighter.players[0].appearance.set_class_id(3);
    expect(battle::BattleRoom::create(sender, retiredFighter) == nullptr, "class 3 rejected");

    auto retiredPartner = makeDuelConfig(17);
    retiredPartner.players[1].classId = 5;
    retiredPartner.players[1].appearance.set_class_id(5);
    expect(battle::BattleRoom::create(sender, retiredPartner) == nullptr, "class 5 rejected");
}

// 游戏服下发的默认装配被接受，并按 hotbar_slot 表顺序展开进 WorldSetup。
void testAcceptsDefaultLoadout()
{
    FakeSender sender;
    const auto config = makeDuelConfig(18);
    auto room = battle::BattleRoom::create(sender, config);
    expect(room != nullptr, "default loadout accepted");
    if (!room)
        return;
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    expect(!sender.starts.empty(), "start push sent for default loadout room");
    if (sender.starts.empty())
        return;
    mugen::sim::WorldSetup setup;
    expect(mugen::sim::net::decodeWorldSetup(sender.starts[0].setup(), setup), "default loadout setup decodes");
    const auto slotCount = mugen::conf::Config::instance().table<mugen::conf::HotbarSlotConfig>().size();
    expect(setup.players.size() == 2, "default loadout setup has two players");
    for (std::size_t i = 0; i < setup.players.size(); ++i)
    {
        const auto& player = setup.players[i];
        const auto expected = mugen::loadout::defaultSetup(player.roleId);
        expect(player.professionId == expected.professionId, "profession copied from spec");
        expect(player.currentWeaponId == mugen::conf::WeaponId::None, "default Duel freezes zero weapon");
        expect(player.hotbarLeafIds.size() == slotCount, "hotbar is dense with hotbar_slot row count");
        expect(player.hotbarLeafIds == expected.hotbarLeafIds, "hotbar placed by HotbarSlotId");
    }
}

// 非法装配在建房边界被拒绝，不回退默认装配。
void testRejectsBadLoadout()
{
    FakeSender sender;

    auto unknownProfession = makeDuelConfig(19);
    unknownProfession.players[0].professionId = 9999;
    expect(battle::BattleRoom::create(sender, unknownProfession) == nullptr, "unknown profession rejected");

    auto mismatchedProfession = makeDuelConfig(20);
    mismatchedProfession.players[0].professionId = mismatchedProfession.players[1].professionId;
    expect(battle::BattleRoom::create(sender, mismatchedProfession) == nullptr,
           "profession of another class rejected");

    auto ordinary = makeDuelConfig(21);
    auto& entries = ordinary.players[0].hotbar;
    entries.resize(1);
    entries.front().set_slot(1);
    entries.front().set_leaf_id(ordinary.players[1].hotbar.front().leaf_id());
    expect(battle::BattleRoom::create(sender, ordinary) != nullptr, "foreign active leaf allowed in ordinary hotbar");
    entries.front().set_leaf_id(10090);
    expect(battle::BattleRoom::create(sender, ordinary) != nullptr, "ordinary PvP prohibition applies at cast, not seating");
    entries.front().set_leaf_id(99999999);
    expect(battle::BattleRoom::create(sender, ordinary) == nullptr, "unknown ordinary leaf rejected");

    auto duplicateSlot = makeDuelConfig(22);
    PB::Types::SkillSlotInfo repeated = duplicateSlot.players[0].hotbar[0];
    duplicateSlot.players[0].hotbar.push_back(repeated);
    expect(battle::BattleRoom::create(sender, duplicateSlot) == nullptr, "duplicate hotbar slot id rejected");

    const auto slotCount =
        static_cast<std::int32_t>(mugen::conf::Config::instance().table<mugen::conf::HotbarSlotConfig>().size());
    auto outOfRangeSlot = makeDuelConfig(23);
    PB::Types::SkillSlotInfo beyond;
    beyond.set_slot(slotCount + 1);
    beyond.set_leaf_id(0);
    outOfRangeSlot.players[1].hotbar.push_back(beyond);
    expect(battle::BattleRoom::create(sender, outOfRangeSlot) == nullptr, "out-of-range hotbar slot id rejected");

    auto zeroSlot = makeDuelConfig(24);
    PB::Types::SkillSlotInfo none;
    none.set_slot(0);
    zeroSlot.players[1].hotbar.push_back(none);
    expect(battle::BattleRoom::create(sender, zeroSlot) == nullptr, "hotbar slot id 0 rejected");

    auto duplicateLeaf = makeDuelConfig(25);
    expect(duplicateLeaf.players[0].hotbar.size() >= 2, "default loadout has two hotbar entries");
    duplicateLeaf.players[0].hotbar[1].set_leaf_id(duplicateLeaf.players[0].hotbar[0].leaf_id());
    expect(battle::BattleRoom::create(sender, duplicateLeaf) == nullptr, "duplicate hotbar leaf rejected");
}

// 首错按配置表顺序定位，整体错误不能沿用先前的栏位。
void testLoadoutErrorSlot()
{
    using mugen::conf::HotbarSlotId;
    using mugen::conf::SkillLeafId;
    using mugen::loadout::LoadoutError;
    const auto& slots = mugen::conf::Config::instance().table<mugen::conf::HotbarSlotConfig>();
    const auto config = makeDuelConfig(26);
    const auto cls = mugen::character_class::fromId(config.players.front().classId);
    auto setup = mugen::loadout::defaultSetup(*mugen::character_class::defaultRoleId(*cls));
    const auto validLeaf = static_cast<SkillLeafId>(config.players.front().hotbar.front().leaf_id());
    auto badSlot = slots.front().id;
    expect(mugen::loadout::validate(setup, &badSlot) == LoadoutError::Ok && badSlot == HotbarSlotId::None,
           "valid loadout clears the diagnostic slot");
    setup.hotbarLeafIds.assign(slots.size(), SkillLeafId::None);
    setup.hotbarLeafIds.front() = validLeaf;
    setup.hotbarLeafIds.back() = SkillLeafId{99999999};
    setup.currentWeaponId = mugen::conf::WeaponId{99999999};
    expect(mugen::loadout::validate(setup, &badSlot) == LoadoutError::UnknownLeaf && badSlot == slots.back().id,
           "last hotbar error precedes weapon rejection");
    setup.hotbarLeafIds[1] = validLeaf;
    expect(mugen::loadout::validate(setup, &badSlot) == LoadoutError::DuplicateLeaf && badSlot == slots[1].id,
           "earlier duplicate reports its second occurrence before a later invalid leaf");
    setup.hotbarLeafIds.assign(slots.size(), SkillLeafId::None);
    expect(mugen::loadout::validate(setup, &badSlot) == LoadoutError::InvalidWeapon &&
               badSlot == HotbarSlotId::None,
           "invalid weapon has no hotbar slot");
    setup.hotbarLeafIds.pop_back();
    badSlot = slots.back().id;
    expect(mugen::loadout::validate(setup, &badSlot) == LoadoutError::HotbarLengthMismatch &&
               badSlot == HotbarSlotId::None,
           "length mismatch precedes weapon rejection and clears the diagnostic slot");
}

// 入座结构在建房边界校验：空玩家、槽位越界 / 重复、会话 / 玩家重复、非法阵营、PVP 单边阵营都拒绝。
void testRejectsInvalidSeating()
{
    FakeSender sender;

    auto empty = makeDuelConfig(30);
    empty.players.clear();
    expect(battle::BattleRoom::create(sender, empty) == nullptr, "empty player list rejected");

    auto slotOutOfRange = makeDuelConfig(31);
    slotOutOfRange.players[1].slot = 2;
    expect(battle::BattleRoom::create(sender, slotOutOfRange) == nullptr, "slot >= player count rejected");

    auto negativeSlot = makeDuelConfig(32);
    negativeSlot.players[0].slot = -1;
    expect(battle::BattleRoom::create(sender, negativeSlot) == nullptr, "negative slot rejected");

    auto duplicateSlot = makeDuelConfig(33);
    duplicateSlot.players[1].slot = 0;
    expect(battle::BattleRoom::create(sender, duplicateSlot) == nullptr, "duplicate slot rejected");

    auto duplicateSession = makeDuelConfig(34);
    duplicateSession.players[1].sessionId = duplicateSession.players[0].sessionId;
    expect(battle::BattleRoom::create(sender, duplicateSession) == nullptr, "duplicate session rejected");

    auto duplicatePlayer = makeDuelConfig(35);
    duplicatePlayer.players[1].playerId = duplicatePlayer.players[0].playerId;
    expect(battle::BattleRoom::create(sender, duplicatePlayer) == nullptr, "duplicate player rejected");

    auto neutralCamp = makeDuelConfig(36);
    neutralCamp.players[0].camp = 1;  // EntityCamp::Neutral
    expect(battle::BattleRoom::create(sender, neutralCamp) == nullptr, "neutral camp rejected");

    auto zeroCamp = makeDuelConfig(37);
    zeroCamp.players[0].camp = 0;
    expect(battle::BattleRoom::create(sender, zeroCamp) == nullptr, "camp 0 rejected");

    auto multiBitCamp = makeDuelConfig(38);
    multiBitCamp.players[0].camp = 2 | 4;
    expect(battle::BattleRoom::create(sender, multiBitCamp) == nullptr, "multi-bit camp rejected");

    auto oneSided = makeDuelConfig(39);
    oneSided.players[1].camp = 4;  // EntityCamp::OurFriend：与挑战者同一方
    expect(battle::BattleRoom::create(sender, oneSided) == nullptr, "pvp with a single side rejected");

    auto swappedSlots = makeDuelConfig(40);
    swappedSlots.players[0].slot = 1;
    swappedSlots.players[1].slot = 0;
    expect(battle::BattleRoom::create(sender, swappedSlots) != nullptr, "any permutation of slots accepted");
}

// 重复 battle_id 返回错误，不复用已有房间，也不改动已有会话路由。
void testManagerRejectsDuplicateBattle()
{
    FakeSender sender;
    battle::BattleRoomManager manager(10, 20);
    expect(manager.createRoom(sender, makeDuelConfig(41)) == battle::CreateRoomResult::Ok, "first create ok");
    auto* room = manager.findRoom(41);

    auto again = makeDuelConfig(41);
    again.players[0].sessionId = 5001;
    again.players[1].sessionId = 5002;
    expect(manager.createRoom(sender, again) == battle::CreateRoomResult::DuplicateBattle,
           "duplicate battle id rejected");
    expect(manager.findRoom(41) == room, "existing room kept");
    expect(manager.findRoomBySession(5001) == nullptr && manager.findRoomBySession(5002) == nullptr,
           "sessions of the duplicate request not routed");
    expect(manager.activeSessionCount() == 2, "session count unchanged by duplicate");

    auto zeroId = makeDuelConfig(0);
    zeroId.players[0].sessionId = 5003;
    zeroId.players[1].sessionId = 5004;
    expect(manager.createRoom(sender, zeroId) == battle::CreateRoomResult::InvalidBattleId, "battle id 0 rejected");
}

// 会话已在其他战斗中、会话数 / 房间数超容量、参数非法时都不建房、不登记路由。
void testManagerCapacityAndSessionChecks()
{
    FakeSender sender;
    battle::BattleRoomManager manager(2, 3);
    expect(manager.createRoom(sender, makeDuelConfig(50)) == battle::CreateRoomResult::Ok, "first room ok");
    auto tooMany = makeDuelConfig(52);
    tooMany.players[0].sessionId = 6002;
    tooMany.players[1].sessionId = 6003;
    expect(manager.createRoom(sender, tooMany) == battle::CreateRoomResult::SessionLimit,
           "session cap enforced");
    expect(manager.findRoomBySession(6002) == nullptr, "session-capped room not routed");

    battle::BattleRoomManager roomy(2, 20);
    roomy.createRoom(sender, makeDuelConfig(50));
    auto reusedSession = makeDuelConfig(51);
    reusedSession.players[1].sessionId = 6001;
    expect(roomy.createRoom(sender, reusedSession) == battle::CreateRoomResult::SessionInUse,
           "session already in another battle rejected");
    expect(roomy.findRoomBySession(1001) == roomy.findRoom(50), "existing route kept");
    expect(roomy.findRoomBySession(6001) == nullptr, "rejected room's sessions not routed");

    auto invalid = makeDuelConfig(53);
    invalid.players[0].sessionId = 6004;
    invalid.players[1].sessionId = 6005;
    invalid.players[1].slot      = 0;
    expect(roomy.createRoom(sender, invalid) == battle::CreateRoomResult::Rejected, "invalid setup rejected");
    expect(roomy.findRoom(53) == nullptr && roomy.findRoomBySession(6004) == nullptr,
           "rejected setup leaves no room or route");

    auto second = makeDuelConfig(54);
    second.players[0].sessionId = 6006;
    second.players[1].sessionId = 6007;
    expect(roomy.createRoom(sender, second) == battle::CreateRoomResult::Ok, "second room ok");
    expect(roomy.createRoom(sender, invalid) == battle::CreateRoomResult::RoomLimit,
           "room cap still precedes seating validation");
    auto third = makeDuelConfig(55);
    third.players[0].sessionId = 6008;
    third.players[1].sessionId = 6009;
    expect(roomy.createRoom(sender, third) == battle::CreateRoomResult::RoomLimit, "room cap enforced");
    third.mode = static_cast<battle::BattleMode>(257);
    expect(roomy.createRoom(sender, third) == battle::CreateRoomResult::Rejected,
           "unknown mode is rejected before the room cap");
    third.battleId = second.battleId;
    expect(roomy.createRoom(sender, third) == battle::CreateRoomResult::DuplicateBattle,
           "duplicate battle id takes precedence over mode rejection");
    auto party = makePartyDungeonConfig(56);
    party.roomId = third.roomId;
    expect(roomy.createRoom(sender, party) == battle::CreateRoomResult::Rejected,
           "copy and starting room mismatch precedes capacity and session checks");
}

void testCancelWaitingRoomRemovesRoutesWithoutResult()
{
    FakeSender sender;
    battle::BattleRoomManager manager(2, 4);
    expect(manager.cancelRoom(70) == battle::CancelRoomResult::NoBattle, "unknown battle has distinct cancel result");
    expect(manager.createRoom(sender, makeDuelConfig(70)) == battle::CreateRoomResult::Ok, "cancel room created");

    auto other = makeDuelConfig(71);
    other.players[0].sessionId = 7001;
    other.players[1].sessionId = 7002;
    expect(manager.createRoom(sender, other) == battle::CreateRoomResult::Ok, "unrelated room created");
    manager.findRoom(70)->markReady(1001);
    expect(manager.cancelRoom(70) == battle::CancelRoomResult::Ok, "partly ready room can be cancelled");
    expect(manager.findRoom(70) == nullptr && manager.roomCount() == 1, "cancel removes only the requested room");
    expect(manager.findRoomBySession(1001) == nullptr && manager.findRoomBySession(1002) == nullptr,
           "cancel removes both session routes");
    expect(manager.findRoomBySession(7001) == manager.findRoom(71) && manager.activeSessionCount() == 2,
           "unrelated session routes remain");
    expect(sender.starts.empty() && sender.ends.empty() && sender.results.empty(),
           "cancel sends no start, end or battle result");
    expect(manager.cancelRoom(70) == battle::CancelRoomResult::NoBattle, "repeated cancel reports room missing");
    expect(manager.createRoom(sender, makeDuelConfig(72)) == battle::CreateRoomResult::Ok,
           "cancelled sessions and capacity can be reused immediately");
}

void testCancelRejectsRunningAndEndedRooms()
{
    FakeSender sender;
    battle::BattleRoomManager manager(2, 2);
    expect(manager.createRoom(sender, makeDuelConfig(73)) == battle::CreateRoomResult::Ok, "cancel test duel created");
    auto* room = manager.findRoom(73);
    expect(room != nullptr, "cancel test duel registered");
    if (!room)
        return;
    room->markReady(1001);
    room->markReady(1002);
    manager.tickAll(0.016f);

    expect(manager.cancelRoom(73) == battle::CancelRoomResult::NotWaitingReady, "running room rejects cancellation");
    expect(manager.findRoom(73) == room && manager.activeSessionCount() == 2 && !manager.canAcceptSession(),
           "running room retains both routes and fills the session limit");
    expect(sender.results.empty(), "rejected cancellation sends no battle result");
    if (manager.findRoom(73) != room)
        return;

    room->handleLeave(1001, makeLeave(73));
    expect(manager.findRoom(73) == room && room->finished() && sender.results.size() == 1,
           "surrender ends the duel without destroying its room");
    expect(!manager.findRoomBySession(1001) && !manager.findRoomBySession(1002) &&
               manager.activeSessionCount() == 0 && manager.canAcceptSession(),
           "surrender immediately releases both routes and session capacity without a tick");
    expect(manager.rejoin(73, 22, 3002) == battle::RejoinResult::Ended && !manager.findRoomBySession(3002),
           "retained duel rejects rejoin without reserving a session");
    expect(manager.createRoom(sender, makeDuelConfig(73)) == battle::CreateRoomResult::DuplicateBattle,
           "retained duel still reserves its battle id");
    expect(manager.cancelRoom(73) == battle::CancelRoomResult::NotWaitingReady, "ended room rejects cancellation");
    expect(manager.findRoom(73) == room && manager.roomCount() == 1 && manager.activeSessionCount() == 0,
           "ended room remains without routes until normal garbage collection");
    expect(sender.results.size() == 1, "rejected cancellation does not duplicate results");
    expect(manager.createRoom(sender, makePartyDungeonConfig(76)) == battle::CreateRoomResult::Ok &&
               manager.roomCount() == 2 && manager.activeSessionCount() == 2,
           "two session slots suffice for a new party dungeon while the ended duel is retained");
}

// 同一槽位冷却期内的重同步请求只下发一次快照；battle_id 不匹配的请求忽略。
void testResyncCooldown()
{
    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makeDuelConfig(60));
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    tickFor(*room, 0.5f);

    PB::Battle::BattleResyncReq req;
    req.set_battle_id(60);
    PB::Battle::BattleResyncReq wrong;
    wrong.set_battle_id(61);
    room->handleResync(1001, wrong);
    expect(sender.snapshots.empty(), "resync with mismatched battle_id ignored");

    const auto firstFrame = room->authority().currentFrame();
    room->handleResync(1001, req);
    room->handleResync(1001, req);
    room->handleResync(1001, req);
    expect(countTo(sender.snapshotTo, 1001) == 1, "repeated resync within cooldown sends one snapshot");
    room->handleResync(1002, req);
    expect(countTo(sender.snapshotTo, 1002) == 1, "cooldown is per slot");

    const auto eligibleFrame = firstFrame + battle::kResyncCooldownFrames;
    for (std::uint64_t i = 1; i < battle::kResyncCooldownFrames; ++i)
        room->tick(kDuelCallbackDt);
    expect(room->authority().currentFrame() == eligibleFrame - 1, "reach last blocked authority frame");
    room->handleResync(1001, req);
    expect(sender.snapshots.size() == 2, "resync one frame before cooldown expiry is ignored");

    room->tick(kDuelCallbackDt);
    expect(room->authority().currentFrame() == eligibleFrame, "reach first eligible authority frame");
    room->handleResync(1001, req);
    expect(sender.snapshots.size() == 3 && countTo(sender.snapshotTo, 1001) == 2 &&
               sender.snapshotTo.back() == 1001 && sender.snapshots.back().frame() == eligibleFrame,
           "blocked request does not delay resync at the exact cooldown boundary");
    room->handleResync(1001, req);
    expect(sender.snapshots.size() == 3, "accepted boundary request starts a fresh cooldown");
}

// 同一冗余窗口含过期按下和较新的松开；只发送客户端真实保留的最近六帧，不人工重提旧帧。
void testMixedAgeRedundantInputBatch()
{
    using namespace mugen::sim;
    using namespace mugen::sim::net;
    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makeDuelConfig(63));
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    while (room->authority().currentFrame() < 20)
        room->tick(0.033f);
    expect(room->authority().currentFrame() == 20, "mixed-age batch arrives at authority frame 20");
    WorldSetup setup;
    expect(decodeWorldSetup(sender.starts[0].setup(), setup), "decode mixed-age client setup");
    World world;
    expect(!bootstrapBattle(world, setup).empty(), "bootstrap redundant-input client");
    NetBattleSync sync(0, 2, {});
    sync.start(std::move(world), 1000, 1000);
    InputSampler sampler;
    auto sample = [&](uint64_t frame) {
        if (frame == 7 || frame == 13)
            sampler.setKey(InputKey::Attack, true);
        if (frame == 10 || frame == 16)
            sampler.setKey(InputKey::Attack, false);
        sync.submitLocalInput(frame, sampler.sample(0));
    };
    auto resend = [&] {
        std::vector<std::pair<uint64_t, PlayerInput>> pending;
        sync.collectPendingInputs(pending);
        PB::Battle::BattleInputPush push;
        push.set_battle_id(63);
        for (const auto& [frame, input] : pending)
        {
            auto* encoded = push.add_inputs();
            encoded->set_frame(static_cast<std::uint32_t>(frame));
            encoded->set_input(encodePlayerInput(input));
        }
        room->submitInput(1001, push);
        return pending;
    };
    for (uint64_t frame = 1; frame <= 12; ++frame)
        sample(frame);
    const auto firstBatch = resend();
    expect(firstBatch.size() == 6 && firstBatch.front().first == 7 && firstBatch.back().first == 12,
           "real resend ring contains source frames 7 through 12");
    expect(!room->authority().needsInput(0, 12), "entire mixed-age batch accepted before any authority advance");
    room->tick(0.034f);
    expect(room->authority().inputStats(0).lateInputs == 6, "all six first arrivals counted exactly once");
    expect(room->authority().inputStats(0).droppedInputs == 2, "stale press and unreplayable release drop only edges");
    for (uint64_t frame = 13; frame <= 24; ++frame)
    {
        sample(frame);
        const auto pending = resend();
        expect(pending.size() == 6 && pending.front().first == frame - 5,
               "old mixed-age sources leave the bounded resend ring");
        expect(!room->authority().needsInput(0, frame), "later source frame accepted without retrying its predecessor");
        room->tick(0.034f);
    }
    const auto& worldState = room->authority().world();
    const auto hero = worldState.ecs().singleton<PlayerSlots>().entities.at(0);
    expect(worldState.ecs().get<PlayerInputStateComponent>(hero).held == InputKey::None,
           "client release baseline stays live after original sources leave resend history");
}

// 对账重同步也会丢弃本地待发输入：服务端已收的未来帧不能继续占用帧号或施加旧边沿。
void testDesyncResyncRebasesAcceptedFutureInputs()
{
    using namespace mugen::sim;
    using namespace mugen::sim::net;
    FakeSender sender;
    auto config = makeDuelConfig(64);
    selectWeapon(config.players[0], 144001);
    auto room = battle::BattleRoom::create(sender, config);
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    tickFor(*room, 0.2f);
    const auto snapshotFrame = room->authority().currentFrame();
    WorldSetup setup;
    expect(decodeWorldSetup(sender.starts[0].setup(), setup), "decode desync client setup");
    World world;
    expect(!bootstrapBattle(world, setup).empty(), "bootstrap desync client");
    NetBattleSync sync(0, 2, {});
    sync.start(std::move(world), 1000, 1000);
    InputSampler sampler;
    sampler.setKey(InputKey::Attack, true);
    PB::Battle::BattleInputPush future;
    future.set_battle_id(64);
    for (uint64_t frame = snapshotFrame + 1; frame <= snapshotFrame + 10; ++frame)
    {
        if (frame == snapshotFrame + 10)
            sampler.setDirectionKey(DirectionKey::Right, true);
        const auto input = sampler.sample(0);
        sync.submitLocalInput(frame, input);
        auto* encoded = future.add_inputs();
        encoded->set_frame(static_cast<std::uint32_t>(frame));
        encoded->set_input(encodePlayerInput(input));
    }
    room->submitInput(1001, future);
    expect(!room->authority().needsInput(0, snapshotFrame + 10), "authority already accepted beyond snapshot frame");
    auto peerInput = makeRunInput(*room, 64, 1, static_cast<std::uint32_t>(snapshotFrame + 10));
    room->submitInput(1002, peerInput);
    PB::Battle::BattleResyncReq req;
    req.set_battle_id(64);
    room->handleResync(1001, req);
    expect(sender.snapshots.size() == 1 && sender.snapshots.back().frame() == snapshotFrame,
           "desync sends current snapshot without reconnecting");
    expect(room->authority().needsInput(0, snapshotFrame + 1), "snapshot reopens next source frame");
    expect(!room->authority().needsInput(1, snapshotFrame + 10), "snapshot leaves peer submission chain intact");
    mugen::ByteBuffer snapshot;
    for (const char byte : sender.snapshots.back().world())
        snapshot.writeByte(static_cast<std::uint8_t>(byte));
    snapshot.writeFinish();
    expect(sync.resync(snapshotFrame, snapshot, sampler), "client resync resets sampler to snapshot held state");
    expect(sync.session().world().setup().players[0].currentWeaponId == mugen::conf::WeaponId{144001} &&
               sync.session().hash() == room->authority().world().hash(), "resync restores frozen weapon and hash");
    std::vector<std::pair<uint64_t, PlayerInput>> pending;
    sync.collectPendingInputs(pending);
    expect(pending.empty(), "client discards all pre-snapshot pending input");
    sampler.setDirectionKey(DirectionKey::Right, false);
    for (uint64_t frame = snapshotFrame + 1; frame <= snapshotFrame + 12; ++frame)
    {
        if (frame == snapshotFrame + 2)
            sampler.setKey(InputKey::Attack, false);
        const auto input = sampler.sample(0);
        if (frame == snapshotFrame + 1)
            expect(input.pressed == InputKey::Attack, "still-held physical key presses against snapshot baseline");
        sync.submitLocalInput(frame, input);
        PB::Battle::BattleInputPush push;
        push.set_battle_id(64);
        auto* encoded = push.add_inputs();
        encoded->set_frame(static_cast<std::uint32_t>(frame));
        encoded->set_input(encodePlayerInput(input));
        room->submitInput(1001, push);
        expect(!room->authority().needsInput(0, frame), "resampled input accepted below former future watermark");
        while (room->authority().currentFrame() < frame)
            room->tick(0.033f);
        for (const auto& confirmed : sender.frames.back().frames())
        {
            FrameInput decoded;
            expect(decodeFrameInput(confirmed.input(), decoded), "decode post-resync authority frame");
            for (const auto& player : decoded.players)
                sync.confirmInput(decoded.frame, player.slot, player);
        }
        expect(sync.session().advanceTo(frame), "client advances after desync resync");
        expect(sync.session().hash() == room->authority().world().hash(), "post-resync client hash matches authority");
    }
    const auto& current = room->authority().world();
    const auto hero = current.ecs().singleton<PlayerSlots>().entities.at(0);
    expect(current.ecs().get<PlayerInputStateComponent>(hero).held == InputKey::None &&
               current.ecs().get<PlayerInputStateComponent>(hero).direction == InputDirection::Neutral,
           "pre-snapshot future held keys and direction never return");
}

// 权威哈希只保留最近窗口；不可信的客户端哈希对账只查已记录哈希。
void testHashWindowBounded()
{
    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makeDuelConfig(61));
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    tickFor(*room, 40.0f);
    const auto& authority = room->authority();
    const auto window     = mugen::sim::net::kHashHistoryFrames / mugen::sim::net::kHashInterval;
    expect(authority.currentFrame() > mugen::sim::net::kHashHistoryFrames, "ran past the hash window");
    expect(authority.hashes().size() <= window, "recorded hashes bounded to the window");
    expect(authority.recordedHashAt(mugen::sim::net::kHashInterval) == 0, "old hash dropped");
    expect(authority.recordedHashAt(authority.hashes().rbegin()->first) != 0, "recent hash kept");
    expect(authority.recordedHashAt(authority.currentFrame() + 1) == 0, "future frame has no recorded hash");
}

// 合法走跑码写入 WorldSetup；未知码在建房边界拒绝，不收窄、不替代。
void testAcceptsClickRunModesAndRejectsUnknown()
{
    FakeSender sender;
    auto legal = makeDuelConfig(80);
    legal.players[0].clickRunModeCode = 0;
    legal.players[1].clickRunModeCode = 1;
    auto room = battle::BattleRoom::create(sender, legal);
    expect(room != nullptr, "legal click run modes accepted");
    if (!room)
        return;
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    expect(!sender.starts.empty(), "start push sent for click run room");
    if (sender.starts.empty())
        return;
    mugen::sim::WorldSetup setup;
    expect(mugen::sim::net::decodeWorldSetup(sender.starts[0].setup(), setup), "click run setup decodes");
    expect(setup.players.size() == 2, "click run setup has two players");
    expect(setup.players[0].clickRunMode == mugen::sim::ClickRunMode::Run, "slot 0 keeps Run");
    expect(setup.players[1].clickRunMode == mugen::sim::ClickRunMode::WalkThenRun, "slot 1 keeps WalkThenRun");

    auto unknown2 = makeDuelConfig(81);
    unknown2.players[0].clickRunModeCode = 2;
    expect(battle::BattleRoom::create(sender, unknown2) == nullptr, "click run mode 2 rejected");

    auto unknownNeg = makeDuelConfig(82);
    unknownNeg.players[0].clickRunModeCode = -1;
    expect(battle::BattleRoom::create(sender, unknownNeg) == nullptr, "click run mode -1 rejected");

    auto unknown257 = makeDuelConfig(83);
    unknown257.players[0].clickRunModeCode = 257;
    expect(battle::BattleRoom::create(sender, unknown257) == nullptr, "click run mode 257 rejected");
}

// 两种走跑码生成不同世界哈希；解码后的 setup 能复现同模式哈希。
void testClickRunModeFinalHashesIndependent()
{
    auto runCfg = makeDuelConfig(84);
    runCfg.players[0].clickRunModeCode = 0;
    runCfg.players[1].clickRunModeCode = 0;
    auto walkCfg = runCfg;
    walkCfg.players[0].clickRunModeCode = 1;
    walkCfg.players[1].clickRunModeCode = 1;

    FakeSender runSender;
    auto runRoom = battle::BattleRoom::create(runSender, runCfg);
    expect(runRoom != nullptr, "Run room created");

    FakeSender walkSender;
    auto walkRoom = battle::BattleRoom::create(walkSender, walkCfg);
    expect(walkRoom != nullptr, "WalkThenRun room created");
    if (!runRoom || !walkRoom)
        return;

    const auto runHash  = runRoom->authority().world().hash();
    const auto walkHash = walkRoom->authority().world().hash();
    expect(runHash != walkHash, "click run modes produce distinct hashes");

    mugen::sim::WorldSetup runDecoded;
    expect(mugen::sim::net::decodeWorldSetup(
               mugen::sim::net::encodeWorldSetup(runRoom->authority().world().setup()), runDecoded),
           "Run setup codec round-trips");
    expect(runDecoded.players[0].clickRunMode == mugen::sim::ClickRunMode::Run, "decoded Run slot 0");
    expect(runDecoded.players[1].clickRunMode == mugen::sim::ClickRunMode::Run, "decoded Run slot 1");
    mugen::sim::World replayedRun;
    expect(!mugen::sim::bootstrapBattle(replayedRun, runDecoded).empty(), "decoded Run setup bootstraps");
    expect(replayedRun.hash() == runHash, "decoded Run setup reproduces its world hash");

    mugen::sim::WorldSetup walkDecoded;
    expect(mugen::sim::net::decodeWorldSetup(
               mugen::sim::net::encodeWorldSetup(walkRoom->authority().world().setup()), walkDecoded),
           "WalkThenRun setup codec round-trips");
    expect(walkDecoded.players[0].clickRunMode == mugen::sim::ClickRunMode::WalkThenRun,
           "decoded WalkThenRun slot 0");
    expect(walkDecoded.players[1].clickRunMode == mugen::sim::ClickRunMode::WalkThenRun,
           "decoded WalkThenRun slot 1");
    mugen::sim::World replayedWalk;
    expect(!mugen::sim::bootstrapBattle(replayedWalk, walkDecoded).empty(),
           "decoded WalkThenRun setup bootstraps");
    expect(replayedWalk.hash() == walkHash, "decoded WalkThenRun setup reproduces its world hash");
}

// 决出胜负的 tick 先广播最后的确认帧，再发 BattleEndPush；结束帧即最后广播的帧。
void testFinalFramesSentBeforeEnd()
{
    FakeSender sender;
    const auto config = makeDuelConfig(62);
    auto room = battle::BattleRoom::create(sender, config);
    room->markReady(1001);
    room->markReady(1002);
    room->tick(0.016f);
    for (int i = 0; i < 30 * 200 && !room->finished(); ++i)
        room->tick(1.0f / 30.0f);
    expect(room->finished(), "pvp duel ends by timeout");
    expectDuelSettlement(sender, config, 0);
    expect(sender.endsAfterFrames.size() == 2, "end delivery order recorded for both sessions");
    if (sender.ends.empty() || sender.frames.empty() || sender.endsAfterFrames.empty())
        return;
    const auto endFrame = sender.ends[0].end_frame();
    std::uint32_t lastBroadcast = 0;
    for (std::size_t i = 0; i < sender.endsAfterFrames[0]; ++i)
        for (const auto& frame : sender.frames[i].frames())
            lastBroadcast = std::max(lastBroadcast, frame.frame());
    expect(sender.ends[0].reason() == static_cast<int32_t>(battle::BattleEndReason::Timeout), "reason=Timeout");
    expect(lastBroadcast == endFrame, "final frame broadcast before end push");
    expect(sender.endsAfterFrames[0] == sender.frames.size(), "no frames after end push");
}

}  // namespace

void runBattleRoomTests()
{
    testCancelWaitingRoomRemovesRoutesWithoutResult();
    testCancelRejectsRunningAndEndedRooms();
    testReadyFlowAndFrames();
    testSurrenderForfeit();
    testNoReadyAbort();
    testDisconnectForfeit();
    testSimultaneousDuelDisconnects();
    testWaitingOfflineThenLastCallbackRejoin();
    testManagerRouting();
    testDuelToPartySessionHandoff();
    testOfflineKeepsBattleRunningAndStandsStill();
    testRejoinWhileWaitingRequiresNewReady();
    testBothWaitingSlotsRejoin();
    testDuelRejoinBeforeReadyRequests();
    testRejoinWithinGraceRestoresInput();
    testRejoinWithinGraceRestoresInput(17102);
    testForfeitAfterConfiguredGrace();
    testRejoinRejectedAfterEnd();
    testLateReadySlotGetsStartAndSnapshot();
    testStartCarriesAppearance();
    testFollowerRequestBoundary();
    testWeaponRequestBoundary();
    testProfessionSkillAuthorizationBoundary();
    testRejectsInvalidClass();
    testAcceptsDefaultLoadout();
    testRejectsBadLoadout();
    testLoadoutErrorSlot();
    testRejectsInvalidSeating();
    testManagerRejectsDuplicateBattle();
    testManagerCapacityAndSessionChecks();
    testResyncCooldown();
    testMixedAgeRedundantInputBatch();
    testDesyncResyncRebasesAcceptedFutureInputs();
    testHashWindowBounded();
    testFinalFramesSentBeforeEnd();
    testAcceptsClickRunModesAndRejectsUnknown();
    testClickRunModeFinalHashesIndependent();
}
