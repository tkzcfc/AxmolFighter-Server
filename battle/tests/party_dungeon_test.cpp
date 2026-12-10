// 房间边界与权威副本终局测试，不依赖网络或客户端结算请求。
#include "test_support.h"

#include "battle/BattleRoomManager.h"
#include "mugen/sim/combat/HealthRules.h"
#include "mugen/sim/input/InputSampler.h"
#include "mugen/sim/Singletons.h"
#include "mugen/sim/view/WorldView.h"
#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/room/RoomRules.h"

#include <algorithm>

namespace
{
using namespace battle_test;

void startParty(battle::BattleRoom& room)
{
    for (std::uint32_t slot = 0; slot < room.authority().slotCount(); ++slot)
        room.markReady(1001 + slot);
    room.tick(0.0f);
}

void advanceToProcess(battle::BattleRoom& room)
{
    for (int frame = 0; frame < 180 &&
                        room.authority().world().ecs().singleton<mugen::sim::RoomState>().state != mugen::RoomState::Process;
         ++frame)
        room.tick(0.034f);
}

PB::Battle::BattleInputPush makePartyRunInput(const battle::BattleRoom& room, std::uint32_t slot,
                                               std::uint32_t frame)
{
    const auto& world = room.authority().world();
    const auto hero = mugen::sim::view::playerEntity(world, slot);
    const int toward = world.ecs().get<mugen::sim::TransformComponent>(hero).towardX;
    mugen::sim::InputSampler sampler;
    sampler.setDirectionKey(toward > 0 ? mugen::sim::DirectionKey::Right : mugen::sim::DirectionKey::Left, true);
    const auto input = sampler.sample(slot);
    PB::Battle::BattleInputPush push;
    push.set_battle_id(room.battleId());
    auto* encoded = push.add_inputs();
    encoded->set_frame(frame);
    encoded->set_input(mugen::sim::net::encodePlayerInput(input));
    return push;
}

float partyHeroX(const battle::BattleRoom& room, std::uint32_t slot)
{
    const auto& world = room.authority().world();
    const auto hero = mugen::sim::view::playerEntity(world, slot);
    return world.ecs().get<mugen::sim::TransformComponent>(hero).position.x.toFloatForRender();
}

void testProtocolCorrelation()
{
    PB::BattleInternal::BattleCreateReq request;
    request.set_battle_id(100);
    request.set_mode(PB::BattleInternal::BATTLE_MODE_PARTY_DUNGEON);
    request.set_copy_id(101);
    request.set_party_dungeon_id(9000000001ULL);
    PB::BattleInternal::BattleCreateReq decoded;
    expect(decoded.ParseFromString(request.SerializeAsString()), "party create protocol decodes");
    expect(decoded.mode() == PB::BattleInternal::BATTLE_MODE_PARTY_DUNGEON && decoded.copy_id() == 101 &&
               decoded.party_dungeon_id() == 9000000001ULL && !decoded.pvp(),
           "party create protocol preserves mode, copy and 64-bit correlation");

    PB::BattleInternal::BattleResultReq result;
    result.set_mode(request.mode());
    result.set_copy_id(request.copy_id());
    result.set_party_dungeon_id(request.party_dungeon_id());
    result.set_pve_result(PB::BattleInternal::PVE_RESULT_VICTORY);
    PB::BattleInternal::BattleResultReq decodedResult;
    expect(decodedResult.ParseFromString(result.SerializeAsString()) &&
               decodedResult.mode() == result.mode() && decodedResult.copy_id() == result.copy_id() &&
               decodedResult.party_dungeon_id() == result.party_dungeon_id() &&
               decodedResult.pve_result() == PB::BattleInternal::PVE_RESULT_VICTORY,
           "typed PvE result and correlation round-trip");

    request.set_pvp(false);
    request.set_room_id(makePartyDungeonConfig(100).roomId);
    for (std::uint32_t slot = 0; slot < 4; ++slot)
    {
        auto* player = request.add_players();
        player->set_session_id(1001 + slot);
        player->set_player_id(11 + slot * 11);
        player->set_slot(static_cast<std::int32_t>(slot));
        player->set_camp(static_cast<std::int32_t>(slot == 0 ? mugen::EntityCamp::Our : mugen::EntityCamp::OurFriend));
    }
    const auto parsed = battle::battleRoomConfigFromRequest(request, 15.0f);
    expect(parsed && parsed->mode == battle::BattleMode::PartyDungeon && parsed->copyId == 101 &&
               parsed->partyDungeonId == 9000000001ULL && parsed->roomId == makePartyDungeonConfig(100).roomId &&
               parsed->players.size() == 4 && parsed->players[3].sessionId == 1004 && parsed->players[3].slot == 3,
           "request conversion preserves all four player slots and PvE correlation");
    request.set_pvp(true);
    expect(!battle::battleRoomConfigFromRequest(request, 15.0f), "party request rejects duel pvp flag mismatch");
    PB::BattleInternal::BattleCreateReq duel;
    expect(duel.mode() == PB::BattleInternal::BATTLE_MODE_DUEL && duel.copy_id() == 0 &&
               duel.party_dungeon_id() == 0,
           "duel protocol retains default mode and no copy correlation");
}

void testRejectsModeAndCopyMismatch()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    auto rejected = [&](const battle::BattleRoomConfig& config, const char* message) {
        expect(battle::BattleRoom::create(sender, config) == nullptr, message);
        expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Rejected,
               "manager rejects invalid party setup");
        expect(manager.roomCount() == 0 && manager.activeSessionCount() == 0,
               "invalid party setup leaves no rooms or routes");
    };

    auto config = makePartyDungeonConfig(101);
    config.mode = static_cast<battle::BattleMode>(257);
    rejected(config, "unknown battle mode rejected without narrowing");
    config = makePartyDungeonConfig(101);
    config.copyId = 0;
    rejected(config, "party dungeon requires selected copy");
    config.copyId = -1;
    rejected(config, "negative party copy rejected");
    config.copyId = 2147483647;
    rejected(config, "unknown party copy rejected");
    config = makePartyDungeonConfig(101);
    config.partyDungeonId = 0;
    rejected(config, "party dungeon requires correlation id");
    config = makePartyDungeonConfig(101);
    config.roomId = 30002;
    rejected(config, "party copy must match configured starting room");
    config = makePartyDungeonConfig(101);
    config.players[1].camp = static_cast<std::int32_t>(mugen::EntityCamp::Enemy);
    rejected(config, "party dungeon rejects an enemy player");
    config = makePartyDungeonConfig(101, 0);
    rejected(config, "party dungeon rejects an empty roster");
    config = makePartyDungeonConfig(101, 5);
    rejected(config, "party dungeon rejects more than four members");
    config = makeDuelConfig(101);
    config.copyId = 101;
    rejected(config, "duel cannot select a PvE copy");
    config = makeDuelConfig(101);
    config.partyDungeonId = 1;
    rejected(config, "duel cannot carry party correlation");
    expect(sender.results.empty(), "creation rejection never publishes results");
}

void testPartySetupAndExplicitReadiness()
{
    FakeSender sender;
    const auto config = makePartyDungeonConfig(102);
    auto room = battle::BattleRoom::create(sender, config);
    expect(room != nullptr, "party dungeon room created");
    if (!room)
        return;
    expect(!room->markReady(9999), "unknown party session cannot become ready");
    room->markReady(1001);
    room->tick(1.0f);
    expect(room->waitingReady() && sender.starts.empty() && room->authority().currentFrame() == 0,
           "party stays at frame zero until every member explicitly readies");
    room->markReady(1002);
    room->tick(0.0f);
    expect(sender.starts.size() == 2 && !room->waitingReady(), "all party members ready starts both slots");
    if (sender.starts.empty())
        return;
    mugen::sim::WorldSetup setup;
    expect(mugen::sim::net::decodeWorldSetup(sender.starts.front().setup(), setup), "party world setup decodes");
    expect(!setup.pvp && setup.aiEnabled && setup.copyId == config.copyId && setup.roomId == config.roomId &&
               setup.players.size() == 2,
           "party world setup preserves selected copy and enables PvE AI");
    expect(room->authority().world().setup().copyId == config.copyId, "authority receives selected PvE copy");

    FakeSender partialSender;
    auto partial = battle::BattleRoom::create(partialSender, makePartyDungeonConfig(103));
    partial->markReady(1001);
    partial->tick(battle::kReadyTimeoutSeconds + 1.0f);
    expect(partial->finished() && partialSender.starts.empty() && partial->authority().currentFrame() == 0,
           "partly ready party aborts on timeout instead of starting");
    expect(partialSender.results.size() == 1 &&
               partialSender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_ABORTED &&
               partialSender.results.front().winner_camp() == 0,
           "readiness timeout reports typed abort with no winning teammate");
    partial->tick(1.0f);
    partial->markReady(1002);
    expect(partialSender.results.size() == 1 && partialSender.starts.empty(), "ended party cannot start or report twice");
}

void testOneToFourMembersEachControlTheirHero()
{
    for (const std::size_t count : {1u, 2u, 3u, 4u})
    {
        FakeSender sender;
        const auto config = makePartyDungeonConfig(112 + static_cast<std::uint32_t>(count), count);
        auto room = battle::BattleRoom::create(sender, config);
        expect(room != nullptr, "one-to-four member party room creates");
        if (!room)
            continue;
        startParty(*room);
        expect(sender.starts.size() == count && room->authority().slotCount() == count,
               "each party player receives a distinct battle slot");
        if (sender.starts.size() == count)
        {
            std::vector<bool> seen(count, false);
            for (const auto& start : sender.starts)
            {
                mugen::sim::WorldSetup setup;
                expect(mugen::sim::net::decodeWorldSetup(start.setup(), setup) && setup.players.size() == count,
                       "each party start carries the complete player roster");
                if (start.local_slot() < count)
                    seen[start.local_slot()] = true;
            }
            expect(std::all_of(seen.begin(), seen.end(), [](bool value) { return value; }),
                   "party starts cover every local slot exactly once");
        }

        advanceToProcess(*room);
        const auto movingSlot = static_cast<std::uint32_t>(count - 1);
        const auto movingSession = 1001 + movingSlot;
        const float before = partyHeroX(*room, movingSlot);
        const auto frame = static_cast<std::uint32_t>(room->authority().currentFrame() + 1);
        room->submitInput(movingSession, makePartyRunInput(*room, movingSlot, frame));
        for (int tick = 0; tick < 30; ++tick)
            room->tick(0.034f);
        expect(partyHeroX(*room, movingSlot) != before,
               "party session input moves its own hero slot");
        expect(!room->finished(), "remaining party combat keeps room authoritative");
    }
}

void testOfflineReadinessAndRejoin()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    manager.createRoom(sender, makePartyDungeonConfig(104));
    auto* room = manager.findRoom(104);
    room->markReady(1001);
    room->markReady(1002);
    room->setSessionOnline(1002, false);
    expect(!room->markReady(1002), "offline party session cannot become ready");
    room->tick(0.0f);
    expect(room->waitingReady() && sender.starts.empty(), "offline ready member blocks party start");
    expect(manager.rejoin(104, 22, 2002) == battle::RejoinResult::Ok, "waiting party member rejoins with new session");
    room->tick(0.0f);
    expect(room->waitingReady(), "party rejoin does not reuse readiness from replaced session");
    room->markReady(2002);
    room->tick(0.0f);
    expect(sender.starts.size() == 2 && manager.findRoomBySession(1002) == nullptr,
           "fresh readiness starts party and old session route is gone");
    room->setSessionOnline(2002, false);
    expect(manager.rejoin(104, 22, 3002) == battle::RejoinResult::Ok, "running party member rejoins");
    const auto startsBefore = sender.starts.size();
    room->tick(0.034f);
    expect(sender.starts.size() == startsBefore, "running party rejoin waits for explicit ready");
    room->markReady(3002);
    expect(sender.starts.size() == startsBefore + 1 && sender.starts.back().resume() && sender.snapshots.size() == 1,
           "party rejoin sends resume start and current authoritative snapshot");
    mugen::sim::WorldSetup setup;
    expect(mugen::sim::net::decodeWorldSetup(sender.starts.back().setup(), setup) && setup.copyId == 101,
           "party resume retains selected copy");
}

// 设置已排队的权威房间阶段，由下一帧真正生成胜负事实；不经过客户端结果声明。
void queueRoomState(battle::BattleRoom& room, mugen::RoomState next, mugen::EnumRoomType type)
{
    auto& world = const_cast<mugen::sim::World&>(room.authority().world());
    auto& state = world.ecs().singleton<mugen::sim::RoomState>();
    state.roomType = type;
    state.pending = {next};
    state.state = mugen::RoomState::Check;
    state.waitMs = {};
}

void testAuthoritativePveCompletion()
{
    FakeSender sender;
    const auto config = makePartyDungeonConfig(105);
    auto room = battle::BattleRoom::create(sender, config);
    startParty(*room);
    queueRoomState(*room, mugen::RoomState::FightVictory, mugen::EnumRoomType::Normal);
    room->tick(0.1f);
    expect(!room->finished() && sender.results.empty(), "ordinary room victory does not finish entire party dungeon");
    queueRoomState(*room, mugen::RoomState::FightVictory, mugen::EnumRoomType::StageBoss);
    room->tick(0.1f);
    expect(!room->finished() && sender.results.empty(), "stage boss victory does not finish entire party dungeon");

    const auto beforeFinal = room->authority().currentFrame();
    queueRoomState(*room, mugen::RoomState::FightVictory, mugen::EnumRoomType::FinalBoss);
    room->tick(0.2f);
    expect(room->finished() && sender.results.size() == 1 && sender.ends.size() == 2,
           "authoritative final boss victory finishes party once");
    expect(room->authority().currentFrame() == beforeFinal + 1, "PvE completion stops catch-up at first terminal frame");
    if (sender.results.empty())
        return;
    const auto& result = sender.results.front();
    expect(result.mode() == PB::BattleInternal::BATTLE_MODE_PARTY_DUNGEON &&
               result.pve_result() == PB::BattleInternal::PVE_RESULT_VICTORY && result.copy_id() == config.copyId &&
               result.party_dungeon_id() == config.partyDungeonId,
           "party result reports selected copy, run correlation and typed victory");
    expect(result.winner_camp() == 0 && result.players_size() == 2 && result.players(0).win() && result.players(1).win(),
           "PvE victory marks every teammate winner without inventing a winning camp");
    expect(sender.ends.front().players(0).win() && sender.ends.front().players(1).win(),
           "client end result also marks every teammate winner");
    std::uint32_t lastFrame = 0;
    for (std::size_t i = 0; i < sender.endsAfterFrames.front(); ++i)
        for (const auto& frame : sender.frames[i].frames())
            lastFrame = std::max(lastFrame, frame.frame());
    expect(result.end_frame() == lastFrame && sender.ends.front().end_frame() == lastFrame &&
               sender.endsAfterFrames.front() == sender.frames.size(),
           "final PvE confirmed frame is sent before end with identical end_frame");
    room->tick(1.0f);
    expect(sender.results.size() == 1 && room->authority().currentFrame() == beforeFinal + 1,
           "ended PvE room never advances or publishes another result");
}

void testSlotZeroDeathDoesNotEndLivingParty()
{
    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makePartyDungeonConfig(118, 2));
    startParty(*room);
    advanceToProcess(*room);

    auto& world = const_cast<mugen::sim::World&>(room->authority().world());
    auto& players = world.ecs().singleton<mugen::sim::PlayerSlots>().entities;
    for (const auto& [slot, entity] : players)
    {
        (void)slot;
        world.ecs().get<mugen::sim::TransformComponent>(entity).position = {
            mugen::Fixed::fromInt(950), {}, mugen::Fixed::fromInt(600)};
    }
    const auto lead = players.at(0);
    const auto leadHp = world.ecs().get<mugen::sim::HealthComponent>(lead).hp;
    mugen::sim::health::rules::applyDelta(world, lead, -leadHp, mugen::sim::HpCause::Hit, lead);
    for (int frame = 0; frame < 360 && !world.ecs().get<mugen::sim::RoleStateComponent>(lead).deathCompleted;
         ++frame)
        room->tick(0.034f);

    const auto survivor = players.at(1);
    expect(world.ecs().get<mugen::sim::RoleStateComponent>(lead).deathCompleted,
           "slot zero death completes through the authoritative sim");
    expect(!world.ecs().get<mugen::sim::HealthComponent>(survivor).dead && !room->finished() &&
               sender.results.empty() && !room->authority().outcome(),
           "living nonzero party hero keeps PvE room running without a duel outcome");

    const auto frame = static_cast<std::uint32_t>(room->authority().currentFrame() + 1);
    room->submitInput(1002, makePartyRunInput(*room, 1, frame));
    const float before = partyHeroX(*room, 1);
    for (int tick = 0; tick < 30; ++tick)
        room->tick(0.034f);
    expect(partyHeroX(*room, 1) != before && sender.results.empty(),
           "surviving teammate continues controlling its hero after slot zero dies");
}

void testPartyWaitingRoomCancel()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(119, 4);
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok, "four-member party registers all routes");
    auto* room = manager.findRoom(config.battleId);
    room->markReady(1001);
    room->markReady(1002);
    room->markReady(1003);
    room->tick(0.0f);
    expect(room->waitingReady() && sender.starts.empty(), "three of four ready cannot start party");
    expect(manager.cancelRoom(config.battleId) == battle::CancelRoomResult::Ok,
           "game cancellation removes a waiting party room");
    expect(manager.roomCount() == 0 && manager.activeSessionCount() == 0 && sender.results.empty() &&
               sender.ends.empty(),
           "party cancel frees all routes without publishing a terminal result");
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok,
           "cancelled party sessions are reusable for a replacement room");
}

void testPveFailureAndAbort()
{
    FakeSender failureSender;
    auto failed = battle::BattleRoom::create(failureSender, makePartyDungeonConfig(106));
    startParty(*failed);
    queueRoomState(*failed, mugen::RoomState::FightFailure, mugen::EnumRoomType::Normal);
    failed->tick(0.2f);
    expect(failed->finished() && failureSender.results.size() == 1 &&
               failureSender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_FAILURE,
           "authoritative failure ends PvE without waiting for a PvP outcome or End stage");
    if (!failureSender.results.empty())
        expect(!failureSender.results.front().players(0).win() && !failureSender.results.front().players(1).win() &&
                   failureSender.results.front().winner_camp() == 0,
               "PvE failure does not award a surviving teammate victory");

    FakeSender leaveSender;
    auto left = battle::BattleRoom::create(leaveSender, makePartyDungeonConfig(107));
    startParty(*left);
    PB::Battle::BattleLeaveReq leave;
    leave.set_battle_id(107);
    left->handleLeave(1001, leave);
    expect(left->finished() && leaveSender.results.size() == 1 &&
               leaveSender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_ABORTED &&
               leaveSender.results.front().winner_camp() == 0,
           "party leave aborts rather than awarding teammate a duel win");

    FakeSender offlineSender;
    auto offline = battle::BattleRoom::create(offlineSender, makePartyDungeonConfig(108));
    startParty(*offline);
    offline->setSessionOnline(1002, false);
    offline->tick(battle::kDefaultReconnectGraceSeconds + 1.0f);
    expect(offlineSender.results.size() == 1 &&
               offlineSender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_FAILURE &&
               offlineSender.results.front().winner_camp() == 0,
           "party disconnect expiry reports typed failure with no winning teammate");

    FakeSender duelSender;
    auto duel = battle::BattleRoom::create(duelSender, makeDuelConfig(109));
    leave.set_battle_id(109);
    duel->handleLeave(1001, leave);
    expect(duelSender.results.size() == 1 && duelSender.results.front().winner_camp() == 8 &&
               duelSender.results.front().mode() == PB::BattleInternal::BATTLE_MODE_DUEL &&
               duelSender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_NONE &&
               duelSender.results.front().copy_id() == 0 && duelSender.results.front().party_dungeon_id() == 0,
           "duel result semantics and empty PvE fields remain unchanged");
}

// 死亡经生命入口和正常帧推进，保留真实复活等待与预算事实。
void wipeParty(battle::BattleRoom& room)
{
    advanceToProcess(room);
    auto& world = const_cast<mugen::sim::World&>(room.authority().world());
    for (const auto& [slot, entity] : world.ecs().singleton<mugen::sim::PlayerSlots>().entities)
    {
        (void)slot;
        world.ecs().get<mugen::sim::TransformComponent>(entity).position = {
            mugen::Fixed::fromInt(950), {}, mugen::Fixed::fromInt(600)};
        mugen::sim::health::rules::applyDelta(world, entity,
            -world.ecs().get<mugen::sim::HealthComponent>(entity).hp, mugen::sim::HpCause::Hit, entity);
    }
    for (int frame = 0; frame < 360 && !world.ecs().singleton<mugen::sim::RoomState>().reviving; ++frame)
        room.tick(0.034f);
    // 最后一个死亡演出也完成后才发送复活请求。
    for (int frame = 0; frame < 360; ++frame)
    {
        bool complete = true;
        for (const auto& [slot, entity] : world.ecs().singleton<mugen::sim::PlayerSlots>().entities)
        {
            (void)slot;
            complete = complete && world.ecs().get<mugen::sim::RoleStateComponent>(entity).deathCompleted;
        }
        if (complete)
            break;
        room.tick(0.034f);
    }
    expect(world.ecs().singleton<mugen::sim::RoomState>().reviving && !room.finished(),
           "real all-party wipe waits for network revive without ending battle");
}

PB::Battle::BattleReviveReq makeRevive(std::uint32_t battleId)
{
    PB::Battle::BattleReviveReq request;
    request.set_battle_id(battleId);
    return request;
}

// 请求边界只可入队，拒绝的请求不进入任何确认帧。
void expectNoReviveCommands(battle::BattleRoom& room, FakeSender& sender, const char* message)
{
    sender.frames.clear();
    sender.framesTo.clear();
    room.tick(0.1f);
    bool empty = true;
    for (const auto& push : sender.frames)
        for (const auto& encoded : push.frames())
        {
            mugen::sim::FrameInput frame;
            const bool decoded = mugen::sim::net::decodeFrameInput(encoded.input(), frame);
            empty = empty && decoded && frame.systemCommands.empty();
        }
    expect(!sender.frames.empty() && empty, message);
}

void testReviveRequestBoundaries()
{
    PB::Battle::BattleReviveReq decoded;
    const auto request = makeRevive(120);
    expect(PB::Battle::BattleReviveReq::Id == 20018 && decoded.ParseFromString(request.SerializeAsString()) &&
               decoded.battle_id() == 120,
           "typed network revive request uses 20018 and round-trips battle id");

    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makePartyDungeonConfig(120));
    room->handleRevive(1001, request);
    startParty(*room);
    expectNoReviveCommands(*room, sender, "waiting room revive request is ignored");
    room->handleRevive(1001, request);
    expectNoReviveCommands(*room, sender, "alive running party cannot request all-wipe revive");
    wipeParty(*room);
    const auto& world = room->authority().world();
    const auto used = world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives;
    room->handleRevive(9999, request);
    room->handleRevive(1001, makeRevive(121));
    room->setSessionOnline(1002, false);
    room->handleRevive(1002, request);
    room->setSessionOnline(1002, true);
    room->handleRevive(1002, request);
    expectNoReviveCommands(*room, sender,
        "unknown, wrong-battle, disconnected and online-but-unready revive requests are ignored");
    expect(world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives == used &&
               world.ecs().singleton<mugen::sim::RoomState>().reviving,
           "invalid requests preserve shared budget and wipe wait");

    // 构造耗尽预算边界；处理器不可借由入队请求恢复已经用完的次数。
    auto& mutableWorld = const_cast<mugen::sim::World&>(world);
    mutableWorld.ecs().singleton<mugen::sim::CopyRunState>().usedRevives =
        mugen::sim::room::rules::maxRevives(world);
    room->handleRevive(1001, request);
    expectNoReviveCommands(*room, sender, "exhausted shared revive budget rejects request");

    PB::Battle::BattleLeaveReq leave;
    leave.set_battle_id(120);
    room->handleLeave(1001, leave);
    const auto endFrame = room->authority().currentFrame();
    room->handleRevive(1001, request);
    room->tick(0.1f);
    expect(sender.results.size() == 1 && room->authority().currentFrame() == endFrame,
           "leave still aborts wiped party and ended room rejects revive");

    FakeSender duelSender;
    auto duel = battle::BattleRoom::create(duelSender, makeDuelConfig(121));
    startParty(*duel);
    duel->handleRevive(1002, makeRevive(121));
    expectNoReviveCommands(*duel, duelSender, "duel ignores PvE revive request");
}

void testConfirmedPartyReviveReplay()
{
    for (const std::size_t count : {2u, 4u})
    for (const bool simultaneous : {false, true})
    {
        FakeSender sender;
        const auto config = makePartyDungeonConfig(122 + static_cast<std::uint32_t>(count), count);
        auto room = battle::BattleRoom::create(sender, config);
        startParty(*room);
        wipeParty(*room);
        const auto& world = room->authority().world();
        expect(mugen::sim::room::rules::canRevive(world), "real selected copy provides shared revive budget");
        std::vector<mugen::sim::World> clients(count);
        for (auto& client : clients)
        {
            mugen::ByteBuffer snapshot;
            world.serialize(snapshot);
            snapshot.resetPosition();
            expect(client.deserialize(snapshot) && client.hash() == world.hash(),
                   "each client restores the same authoritative all-wipe snapshot");
        }
        const auto beforeFrame = room->authority().currentFrame();
        const auto beforeHash = world.hash();
        const auto beforeUsed = world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives;
        const auto request = makeRevive(config.battleId);
        room->handleRevive(1001 + static_cast<std::uint32_t>(count - 1), request);
        if (simultaneous)
            room->handleRevive(1001, request);
        expect(world.hash() == beforeHash && room->authority().currentFrame() == beforeFrame,
               "revive requests queue commands without directly mutating authority");
        sender.frames.clear();
        sender.framesTo.clear();
        room->tick(0.1f);
        std::vector<std::size_t> commandCounts(count, 0);
        std::vector<bool> sawNextFrame(count, false);
        bool decodedAll = true;
        bool callerSlotsPreserved = true;
        for (std::size_t i = 0; i < sender.frames.size(); ++i)
        {
            const auto slot = static_cast<std::size_t>(sender.framesTo[i] - 1001);
            if (slot >= clients.size())
                continue;
            for (const auto& encoded : sender.frames[i].frames())
            {
                mugen::sim::FrameInput frame;
                if (!mugen::sim::net::decodeFrameInput(encoded.input(), frame))
                {
                    decodedAll = false;
                    continue;
                }
                if (frame.frame == beforeFrame + 1)
                {
                    sawNextFrame[slot] = true;
                    commandCounts[slot] = frame.systemCommands.size();
                    const auto* nonzero = frame.systemCommands.empty() ? nullptr :
                        std::get_if<mugen::sim::ReviveCommand>(&frame.systemCommands.front());
                    const auto* zero = frame.systemCommands.size() < 2 ? nullptr :
                        std::get_if<mugen::sim::ReviveCommand>(&frame.systemCommands[1]);
                    callerSlotsPreserved = callerSlotsPreserved && nonzero && nonzero->slot == count - 1 &&
                        (!simultaneous || (zero && zero->slot == 0));
                }
                else
                    decodedAll = decodedAll && frame.systemCommands.empty();
                clients[slot].tick(frame);
            }
        }
        expect(decodedAll && callerSlotsPreserved &&
                   std::all_of(sawNextFrame.begin(), sawNextFrame.end(), [](bool seen) { return seen; }) &&
                   std::all_of(commandCounts.begin(), commandCounts.end(), [&](std::size_t n) {
                       return n == (simultaneous ? 2u : 1u);
                   }),
               "all clients receive accepted typed revive commands only in the next confirmed frame");
        expect(world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives == beforeUsed + 1 &&
                   !world.ecs().singleton<mugen::sim::RoomState>().reviving && sender.results.empty(),
               "single or simultaneous party requests consume exactly one shared revive and resume combat");
        bool allAlive = true;
        for (const auto& [slot, entity] : world.ecs().singleton<mugen::sim::PlayerSlots>().entities)
        {
            (void)slot;
            const auto& health = world.ecs().get<mugen::sim::HealthComponent>(entity);
            allAlive = allAlive && !health.dead && health.hp == health.maxHp;
        }
        expect(allAlive, "network all-wipe revive restores every controlled hero");
        expect(std::all_of(clients.begin(), clients.end(), [&](const auto& client) {
                   return client.hash() == world.hash() && client.frame() == world.frame();
               }), "every client replays confirmed revive frames to identical authoritative hash");
        room->handleRevive(1002, request);
        expectNoReviveCommands(*room, sender, "repeated request after revive does not enqueue or consume again");
        expect(world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives == beforeUsed + 1,
               "shared revive remains a single budget charge after repeated requests");
    }
}
}  // namespace

void runPartyDungeonTests()
{
    testProtocolCorrelation();
    testRejectsModeAndCopyMismatch();
    testPartySetupAndExplicitReadiness();
    testOneToFourMembersEachControlTheirHero();
    testOfflineReadinessAndRejoin();
    testAuthoritativePveCompletion();
    testSlotZeroDeathDoesNotEndLivingParty();
    testPartyWaitingRoomCancel();
    testPveFailureAndAbort();
    testReviveRequestBoundaries();
    testConfirmedPartyReviveReplay();
}
