// 房间边界与权威副本终局测试，不依赖网络或客户端结算请求。
#include "test_support.h"

#include "battle/BattleRoomManager.h"
#include "battle/PhaseOneWire.h"
#include "battle/PhaseOneGoodsAudit.h"
#include "framework/Protocol.h"
#include "mugen/avatar/MotionPlayer.h"
#include "mugen/conf/MainCopyRules.h"
#include "mugen/conf/ReflectedConfig.h"
#include "mugen/sim/anim/HitboxRules.h"
#include "mugen/sim/combat/HealthRules.h"
#include "mugen/sim/input/InputSampler.h"
#include "mugen/sim/Singletons.h"
#include "mugen/sim/view/HudView.h"
#include "mugen/sim/view/WorldView.h"
#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/room/GoodsRules.h"
#include "mugen/sim/room/RoomRules.h"
#include "mugen/sim/room/RoomSpawnRules.h"

#include <algorithm>
#include <functional>
#include <limits>
#include <optional>
#include <set>
#include <utility>

namespace
{
using namespace battle_test;

constexpr auto kWithdraw = PB::Types::PARTY_DEPARTURE_INTENT_WITHDRAW_DUNGEON;
constexpr auto kReturn = PB::Types::PARTY_DEPARTURE_INTENT_RETURN_AFTER_VICTORY;

// 留场时间与模拟推进独立；合法零起点和故障分开表示。
struct PartyClock
{
    std::optional<std::uint64_t> now = 0;
    std::optional<std::uint64_t> operator()() const { return now; }
};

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

PB::Battle::BattleInputPush partyMove(const battle::BattleRoom& room, std::uint32_t slot,
                                     std::uint32_t frame, mugen::sim::DirectionKey direction)
{
    mugen::sim::InputSampler sampler;
    sampler.setDirectionKey(direction, true);
    const auto input = sampler.sample(slot);
    PB::Battle::BattleInputPush push;
    push.set_battle_id(room.battleId());
    auto* encoded = push.add_inputs();
    encoded->set_frame(frame);
    encoded->set_input(mugen::sim::net::encodePlayerInput(input));
    return push;
}

PB::Battle::BattleInputPush makePartyRunInput(const battle::BattleRoom& room, std::uint32_t slot,
                                              std::uint32_t frame)
{
    const auto& world = room.authority().world();
    const auto hero = mugen::sim::view::playerEntity(world, slot);
    const int toward = world.ecs().get<mugen::sim::TransformComponent>(hero).towardX;
    return partyMove(room, slot, frame, toward > 0 ? mugen::sim::DirectionKey::Right : mugen::sim::DirectionKey::Left);
}

float partyHeroX(const battle::BattleRoom& room, std::uint32_t slot)
{
    const auto& world = room.authority().world();
    const auto hero = mugen::sim::view::playerEntity(world, slot);
    return world.ecs().get<mugen::sim::TransformComponent>(hero).position.x.toFloatForRender();
}

std::vector<std::pair<std::int32_t, std::uint32_t>> partyMonsterRoster(const mugen::sim::World& world)
{
    std::vector<std::pair<std::int32_t, std::uint32_t>> roster;
    world.ecs().each<mugen::sim::IdentityComponent>([&](mugen::Entity, const mugen::sim::IdentityComponent& identity) {
        if (!identity.playerSlot && identity.kind == mugen::sim::SpawnKind::Role &&
            identity.roleType >= mugen::EntityRoleType::kMonster &&
            identity.roleType <= mugen::EntityRoleType::kBoss)
            roster.emplace_back(identity.configId, identity.ordinal);
    });
    return roster;
}

bool sawParticipantDespawn(const mugen::sim::World& world, mugen::Entity participant)
{
    for (const auto& event : mugen::sim::view::worldEvents(world))
        if (event.entity == participant && std::holds_alternative<mugen::sim::EntityDespawned>(event.payload))
            return true;
    return false;
}

void expectPartyFailureAfterRemoval(battle::BattleRoom& room, FakeSender& sender,
                                    const battle::BattleRoomConfig& initialConfig)
{
    auto& world = const_cast<mugen::sim::World&>(room.authority().world());
    auto& run = world.ecs().singleton<mugen::sim::CopyRunState>();
    run.usedRevives = mugen::sim::room::rules::maxRevives(world);
    std::vector<mugen::Entity> survivors;
    for (const auto& [slot, entity] : world.ecs().singleton<mugen::sim::PlayerSlots>().entities)
    {
        (void)slot;
        survivors.push_back(entity);
    }
    for (const auto entity : survivors)
    {
        const auto hp = world.ecs().get<mugen::sim::HealthComponent>(entity).hp;
        mugen::sim::health::rules::applyDelta(world, entity, -hp, mugen::sim::HpCause::Hit, entity);
    }
    for (int frame = 0; frame < 600 && !room.finished(); ++frame)
        room.tick(0.034f);
    expect(room.finished() && sender.results.size() == 1 && sender.results.front().players_size() ==
               static_cast<int>(initialConfig.players.size()) &&
                sender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_FAILURE,
            "remaining party reaches one normal failure result with the frozen initial roster");
    if (!sender.results.empty())
    {
        bool originalRoster = sender.results.front().players_size() == static_cast<int>(initialConfig.players.size());
        for (std::size_t index = 0; index < initialConfig.players.size() && originalRoster; ++index)
        {
            const auto& expected = initialConfig.players[index];
            const auto& actual = sender.results.front().players(static_cast<int>(index));
            originalRoster = actual.player_id() == expected.playerId && actual.slot() == expected.slot && !actual.win();
        }
        expect(originalRoster, "party failure result retains every original player id and slot");
        const auto resultCount = sender.results.size();
        const auto endCount = sender.ends.size();
        const auto frame = room.authority().currentFrame();
        room.tick(1.0f);
        expect(sender.results.size() == resultCount && sender.ends.size() == endCount &&
                   room.authority().currentFrame() == frame,
               "normal failure after participant removal remains exactly once");
    }
}

void expectRemovePartyMember(battle::BattleRoomManager& manager, const battle::BattleRoomConfig& config,
                             std::size_t slot, battle::PartyMemberRemovalCode expected, const char* message)
{
    const auto& player = config.players[slot];
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId, player.playerId, player.sessionId, kWithdraw) ==
               expected,
           message);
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

    request = createRequest(makePartyDungeonConfig(100, 4));
    request.mutable_players(3)->set_character_id(5000000042LL);
    const auto parsed = battle::battleRoomConfigFromRequest(request, 15.0f);
    expect(parsed && parsed->mode == battle::BattleMode::PartyDungeon && parsed->copyId == 101 &&
               parsed->partyDungeonId == 9000000001ULL && parsed->roomId == makePartyDungeonConfig(100).roomId &&
               parsed->players.size() == 4 && parsed->players[3].sessionId == 1004 && parsed->players[3].slot == 3 &&
               parsed->players[3].characterId == 5000000042LL,
           "request conversion preserves original character id, slots and PvE correlation");
    request.set_pvp(true);
    expect(!battle::battleRoomConfigFromRequest(request, 15.0f), "party request rejects duel pvp flag mismatch");
    PB::BattleInternal::BattleCreateReq duel;
    expect(duel.mode() == PB::BattleInternal::BATTLE_MODE_DUEL && duel.copy_id() == 0 &&
               duel.party_dungeon_id() == 0,
           "duel protocol retains default mode and no copy correlation");
}

// 只用局部章节行验证归属，不替换已加载的配置。
void testVisibleMainCopyMembership()
{
    std::vector<mugen::conf::ChapterConfig> chapters(2);
    chapters[0].isHide = 1;
    chapters[0].mainCopys = {10106, 20106};
    chapters[1].isHide = 0;
    chapters[1].copys = {10106};
    chapters[1].mainCopys = {20106, 106};
    expect(!mugen::conf::isVisibleMainCopy(chapters, 10106),
           "hidden main copy and visible non-main listing do not grant admission");
    expect(mugen::conf::isVisibleMainCopy(chapters, 20106), "hidden listing does not veto a visible main copy");
    expect(mugen::conf::isVisibleMainCopy(chapters, 106), "synthetic visible chapter can own copy 106");
    chapters[1].isHide = 2;
    expect(!mugen::conf::isVisibleMainCopy(chapters, 106), "only hide flag zero grants main copy membership");
}

// 从章节生成期望集合；独立遍历全部副本走正式准入，不为目录逐项创建世界。
void testPackedPartyCopyAdmission()
{
    const auto& tables = mugen::conf::Config::instance();
    std::set<std::pair<std::int32_t, std::int32_t>> expected;
    for (const auto& chapter : tables.table<mugen::conf::ChapterConfig>())
    {
        if (chapter.isHide != 0)
            continue;
        for (const auto copyId : chapter.mainCopys)
        {
            const auto& copy = tables.get<mugen::conf::CopyConfig>(copyId);
            expected.emplace(copyId, tables.get<mugen::conf::StageConfig>(copy.stageId).roomId);
        }
    }
    expect(expected.size() == 640, "packed visible chapters own 640 distinct copy and starting room pairs");

    std::set<std::pair<std::int32_t, std::int32_t>> admitted;
    auto config = makePartyDungeonConfig(150, 1);
    for (const auto& copy : tables.table<mugen::conf::CopyConfig>())
    {
        config.copyId = copy.id;
        config.roomId = tables.get<mugen::conf::StageConfig>(copy.stageId).roomId;
        if (battle::validateBattleModeAndCopy(config))
            admitted.emplace(config.copyId, config.roomId);
    }
    expect(admitted == expected, "party admission matches exactly the packed visible copy and starting room pairs");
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
    expect(!battle::validateBattleModeAndCopy(config), "visible membership does not override a wrong starting room");
    rejected(config, "party copy must match configured starting room");
    config.roomId = 0;
    rejected(config, "party copy requires a starting room");
    config.roomId = -1;
    rejected(config, "negative party room rejected");
    config.copyId = 106;
    config.roomId = 2010601;
    mugen::sim::WorldSetup setup;
    setup.copyId = config.copyId;
    setup.roomId = config.roomId;
    std::string error;
    expect(mugen::sim::validateWorldSetup(setup, error), "copy 106 still has a valid world setup");
    expect(!battle::validateBattleModeAndCopy(config), "copy 106 is outside the packed visible party catalog");
    rejected(config, "party rejects unlisted copy 106 even with its configured starting room");
    expect(sender.starts.empty() && sender.ends.empty() && sender.results.empty(),
           "rejected party copies publish no starts, ends or results");
    config = makePartyDungeonConfig(101);
    config.players[1].camp = static_cast<std::int32_t>(mugen::EntityCamp::Enemy);
    rejected(config, "party dungeon rejects an enemy player");
    config = makePartyDungeonConfig(101, 0);
    rejected(config, "party dungeon rejects an empty roster");
    config = makePartyDungeonConfig(101, 5);
    rejected(config, "party dungeon rejects more than four members");
    config = makeDuelConfig(101);
    expect(battle::validateBattleModeAndCopy(config), "duel admission does not require chapter membership");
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
        auto config = makePartyDungeonConfig(112 + static_cast<std::uint32_t>(count), count);
        selectWeapon(config.players.back(), 144001);
        PB::BattleInternal::BattleCreateReq request;
        expect(request.ParseFromString(createRequest(config).SerializeAsString()), "party roster decodes");
        const auto parsed = battle::battleRoomConfigFromRequest(request, 15.0f);
        expect(parsed.has_value(), "party roster converts");
        if (!parsed)
            continue;
        auto room = battle::BattleRoom::create(sender, *parsed);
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
                for (std::size_t slot = 0; slot < count; ++slot)
                {
                    const auto id = *config.players[slot].currentWeaponId;
                    expect(setup.players.size() == count && setup.players[slot].currentWeaponId == mugen::conf::WeaponId{id} &&
                               start.players_size() == static_cast<int>(count) &&
                               start.players(slot).appearance().has_current_weapon_id() &&
                               start.players(slot).appearance().current_weapon_id() == id,
                           "all party clients receive each frozen selection and appearance");
                }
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

void testOfflineReadinessAndNoRejoin()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    manager.createRoom(sender, makePartyDungeonConfig(104));
    auto* room = manager.findRoom(104);
    room->markReady(1001);
    room->markReady(1002);
    manager.setSessionOnline(1002, false);
    expect(!room->markReady(1002), "offline party session cannot become ready");
    expect(room->waitingReady() && manager.rejoin(104, 22, 2002) == battle::RejoinResult::NoPlayer &&
               !manager.findRoomBySession(2002) && sender.starts.empty() && sender.snapshots.empty(),
           "party rejoin is rejected before the waiting room processes its first tick");
    room->tick(0.0f);
    expect(!room->waitingReady() && sender.starts.size() == 1 && sender.starts.front().local_slot() == 0,
           "waiting party starts with the remaining ready members after disconnect");
    expect(manager.rejoin(104, 22, 2002) == battle::RejoinResult::NoPlayer,
           "departed waiting party member cannot rejoin with a new session");
    expect(manager.findRoomBySession(1002) == nullptr && manager.findRoomBySession(2002) == nullptr,
           "waiting departure removes the original route and does not bind a replacement");
    const auto startsBefore = sender.starts.size();
    room->tick(0.034f);
    expect(sender.starts.size() == startsBefore && sender.snapshots.empty(),
           "running party disconnect does not send a replacement start or snapshot");
    expect(!room->authority().world().ecs().singleton<mugen::sim::PlayerSlots>().entities.contains(1),
           "running party disconnect removes the participant slot from the authoritative world");
    expect(manager.findRoomBySession(1002) == nullptr && room->hasSession(1002),
           "disconnected party seat remains in the frozen roster but its route is gone");
    mugen::sim::WorldSetup setup;
    expect(mugen::sim::net::decodeWorldSetup(sender.starts.front().setup(), setup) && setup.copyId == 101,
           "party initial setup retains selected copy after participant removal");
}

void testGameRemovalBeforeReadyDoesNotBlockRemainingMembers()
{
    FakeSender sender;
    const auto config = makePartyDungeonConfig(128);
    battle::BattleRoomManager manager;
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok,
           "party leave-before-ready room creates");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    const auto originalSetup = mugen::sim::net::encodeWorldSetup(room->authority().world().setup());
    room->markReady(1001);
    expectRemovePartyMember(manager, config, 1, battle::PartyMemberRemovalCode::Accepted,
                            "Game removes a waiting member using the original party identity");
    room->tick(0.0f);
    expect(!room->waitingReady() && sender.starts.size() == 1 && sender.starts.front().local_slot() == 0 &&
               sender.starts.front().setup() == originalSetup && sender.results.empty(),
           "remaining ready member starts with the original setup bytes after pre-start removal");
    room->tick(0.034f);
    const auto& world = room->authority().world();
    expect(!world.ecs().singleton<mugen::sim::PlayerSlots>().entities.contains(1) && !room->finished() &&
               sender.results.empty(),
            "pre-start Game removal removes its hero on the first authoritative frame without aborting the party");
    expect(world.setup().players.size() == config.players.size() &&
                mugen::sim::net::encodeWorldSetup(world.setup()) == originalSetup &&
                room->authority().slotCount() == config.players.size() &&
                manager.findRoomBySession(config.players[1].sessionId) == nullptr,
             "pre-start departure preserves frozen setup and lockstep slots while dropping the old route");
}

void testWaitingPartyAllMembersDepartEventuallyAborts()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(141, 2);
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok,
           "all-departed waiting party creates");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    expectRemovePartyMember(manager, config, 0, battle::PartyMemberRemovalCode::Accepted,
                            "Game removes first waiting party member");
    expectRemovePartyMember(manager, config, 1, battle::PartyMemberRemovalCode::Accepted,
                            "Game removes final waiting party member");
    expect(manager.activeSessionCount() == 0 && room->partyMemberDeparted(1001) && room->partyMemberDeparted(1002) &&
               room->authority().currentFrame() == 0 &&
               room->authority().world().ecs().singleton<mugen::sim::PlayerSlots>().entities.size() == 2,
           "frame-zero departures drop both routes before either simulation command can run");
    room->tick(0.0f);
    expect(room->waitingReady() && sender.starts.empty() && sender.results.empty(),
           "empty waiting roster does not start or abort before the readiness timeout");
    room->tick(battle::kReadyTimeoutSeconds + 1.0f);
    expect(room->finished() && sender.starts.empty() && sender.ends.empty() && sender.results.size() == 1 &&
               sender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_ABORTED &&
               sender.results.front().players_size() == static_cast<int>(config.players.size()),
           "all-departed waiting party eventually aborts with the frozen original result roster");
    expect(sender.results.size() == 1 && sender.results.front().withdrawn_player_ids_size() == 2 &&
               sender.results.front().withdrawn_player_ids(0) == config.players[0].playerId &&
               sender.results.front().withdrawn_player_ids(1) == config.players[1].playerId,
           "startup timeout records both accepted withdrawals in initial roster order");
    expect(room->authority().currentFrame() == 0 && sender.frames.empty() && sender.results.size() == 1 &&
               sender.results.front().end_frame() == 0,
           "empty waiting party times out without manufacturing a confirmation frame");
    const auto frame = room->authority().currentFrame();
    room->tick(1.0f);
    expect(sender.results.size() == 1 && room->authority().currentFrame() == frame,
           "all-departed waiting party reports exactly one abort");
}

void testGameRemovalCorrelationAndRetry()
{
    FakeSender sender;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(134, 2);
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok,
           "correlated removal room creates");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;

    const auto& removed = config.players[1];
    expect(manager.removePartyMember(config.battleId + 1, config.partyDungeonId, removed.playerId,
                                     removed.sessionId, kWithdraw) == battle::PartyMemberRemovalCode::BattleNotFound,
           "Game removal rejects a wrong battle id");
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId + 1, removed.playerId,
                                     removed.sessionId, kWithdraw) == battle::PartyMemberRemovalCode::InvalidMember,
           "Game removal rejects a wrong party-run correlation");
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId, removed.playerId + 1,
                                     removed.sessionId, kWithdraw) == battle::PartyMemberRemovalCode::InvalidMember,
           "Game removal rejects a wrong player id");
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId, removed.playerId,
                                     removed.sessionId + 1, kWithdraw) == battle::PartyMemberRemovalCode::InvalidMember,
           "Game removal rejects a non-original session id");
    expect(manager.findRoomBySession(removed.sessionId) == room && sender.results.empty(),
           "correlation failures leave original route and room unchanged");

    expectRemovePartyMember(manager, config, 1, battle::PartyMemberRemovalCode::Accepted,
                            "Game removal accepts the exact original battle, run, player and session");
    expectRemovePartyMember(manager, config, 1, battle::PartyMemberRemovalCode::Accepted,
                            "exact Game removal retry is idempotently accepted");
    manager.setSessionOnline(removed.sessionId, false);
    expect(manager.findRoomBySession(removed.sessionId) == nullptr && room->hasSession(removed.sessionId) &&
               sender.results.empty(),
           "offline retry after voluntary removal cannot restore its route or duplicate the result");

    room->markReady(config.players[0].sessionId);
    room->tick(0.0f);
    room->tick(0.034f);
    std::size_t removalCommands = 0;
    for (std::size_t index = 0; index < sender.frames.size(); ++index)
        for (const auto& encoded : sender.frames[index].frames())
        {
            mugen::sim::FrameInput frame;
            if (!mugen::sim::net::decodeFrameInput(encoded.input(), frame))
                continue;
            for (const auto& command : frame.systemCommands)
                if (const auto* removal = std::get_if<mugen::sim::RemoveParticipantCommand>(&command);
                    removal && removal->slot == static_cast<std::uint32_t>(removed.slot))
                    ++removalCommands;
        }
    expect(removalCommands == 1 && manager.findRoomBySession(removed.sessionId) == nullptr,
           "duplicate removal retries produce one confirmed removal and no replacement route");

    FakeSender offlineSender;
    battle::BattleRoomManager offlineManager;
    const auto offlineConfig = makePartyDungeonConfig(140, 2);
    expect(offlineManager.createRoom(offlineSender, offlineConfig) == battle::CreateRoomResult::Ok,
           "offline-then-Game-removal room creates");
    auto* offlineRoom = offlineManager.findRoom(offlineConfig.battleId);
    if (!offlineRoom)
        return;
    startParty(*offlineRoom);
    const auto& offlineMember = offlineConfig.players[1];
    offlineManager.setSessionOnline(offlineMember.sessionId, false);
    expect(offlineManager.removePartyMember(offlineConfig.battleId, offlineConfig.partyDungeonId,
                                            offlineMember.playerId, offlineMember.sessionId, kWithdraw) ==
               battle::PartyMemberRemovalCode::DepartureConflict,
           "automatic offline removal cannot acknowledge a voluntary withdrawal");
    const auto offlineFrame = offlineRoom->authority().currentFrame() + 1;
    offlineRoom->tick(0.034f);
    std::size_t offlineRemovalCommands = 0;
    for (const auto& push : offlineSender.frames)
        for (const auto& encoded : push.frames())
        {
            mugen::sim::FrameInput frame;
            if (!mugen::sim::net::decodeFrameInput(encoded.input(), frame) || frame.frame != offlineFrame)
                continue;
            for (const auto& command : frame.systemCommands)
                if (const auto* removal = std::get_if<mugen::sim::RemoveParticipantCommand>(&command);
                    removal && removal->slot == static_cast<std::uint32_t>(offlineMember.slot))
                    ++offlineRemovalCommands;
        }
    expect(offlineRemovalCommands == 1 && offlineManager.findRoomBySession(offlineMember.sessionId) == nullptr &&
               offlineRoom->hasSession(offlineMember.sessionId),
           "offline notification plus rejected withdrawal confirms one removal and retains the original seat");
}

void testPartyParticipantRemovalKeepsRemainingMembersRunning()
{
    struct Case
    {
        std::size_t memberCount;
        std::uint32_t removedSlot;
        bool disconnect;
    };
    const std::vector<Case> cases{{2, 1, false}, {4, 3, false}, {2, 0, true}, {4, 0, true}, {4, 3, true}};
    std::uint32_t battleId = 135;
    for (const auto& testCase : cases)
    {
        FakeSender sender;
        const auto config = makePartyDungeonConfig(battleId, testCase.memberCount);
        battle::BattleRoomManager manager;
        expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok,
               "party participant-removal room creates");
        auto* room = manager.findRoom(battleId);
        if (!room)
        {
            ++battleId;
            continue;
        }
        startParty(*room);
        advanceToProcess(*room);
        const auto& beforeWorld = room->authority().world();
        const auto removedEntity = mugen::sim::view::playerEntity(beforeWorld, testCase.removedSlot);
        auto& mutableBeforeWorld = const_cast<mugen::sim::World&>(beforeWorld);
        const auto ownedEntity = mutableBeforeWorld.ecs().create();
        mugen::sim::IdentityComponent ownedIdentity;
        ownedIdentity.kind = mugen::sim::SpawnKind::Effect;
        ownedIdentity.owner = removedEntity;
        ownedIdentity.rootOwner = removedEntity;
        mutableBeforeWorld.ecs().add(ownedEntity, ownedIdentity);
        const auto initialSetup = mugen::sim::net::encodeWorldSetup(beforeWorld.setup());
        const auto initialMonsters = partyMonsterRoster(beforeWorld);
        const auto initialRoomId = beforeWorld.ecs().singleton<mugen::sim::RoomState>().roomId;
        const auto initialRoomConfigId = beforeWorld.ecs().singleton<mugen::sim::RoomState>().config.id;
        const auto initialBattleRule = beforeWorld.ecs().singleton<mugen::sim::RoomState>().battleRuleType;
        const auto remainingSlot = testCase.removedSlot == 0 ? 1u : 0u;
        const float remainingBefore = partyHeroX(*room, remainingSlot);
        const auto removedSession = 1001 + testCase.removedSlot;
        const std::size_t framesBeforeRemoval = sender.frames.size();
        mugen::ByteBuffer worldBeforeRemoval;
        beforeWorld.serialize(worldBeforeRemoval);
        worldBeforeRemoval.resetPosition();
        mugen::sim::World replayedRemoval;
        const bool restoredBeforeRemoval = replayedRemoval.deserialize(worldBeforeRemoval);
        expect(restoredBeforeRemoval && replayedRemoval.hash() == beforeWorld.hash(),
               "pre-removal snapshot restores the same authoritative world hash");
        if (testCase.disconnect)
            manager.setSessionOnline(removedSession, false);
        else
        {
            expectRemovePartyMember(manager, config, testCase.removedSlot, battle::PartyMemberRemovalCode::Accepted,
                                    "Game removal accepts a voluntary participant departure");
            expectRemovePartyMember(manager, config, testCase.removedSlot, battle::PartyMemberRemovalCode::Accepted,
                                    "voluntary participant removal retry is idempotent");
        }

        expect(!room->finished() && sender.results.empty(),
               testCase.disconnect ? "party disconnect does not end the entire battle" :
                                      "Game voluntary removal does not end the entire battle");
        std::uint32_t oldSessionId = 0;
        expect(room->rejoin(config.players[testCase.removedSlot].playerId, 9000 + battleId, oldSessionId) ==
                   battle::RejoinResult::NoPlayer && oldSessionId == 0,
               "running party dungeon cannot rejoin or add a participant");
        room->submitInput(removedSession, makePartyRunInput(*room, testCase.removedSlot,
                                                            static_cast<std::uint32_t>(room->authority().currentFrame() + 1)));
        room->tick(0.034f);

        const auto& afterRemoval = room->authority().world();
        bool replayedConfirmedRemoval = restoredBeforeRemoval;
        for (std::size_t index = framesBeforeRemoval;
             index < sender.frames.size() && replayedConfirmedRemoval; ++index)
        {
            for (const auto& encoded : sender.frames[index].frames())
            {
                mugen::sim::FrameInput frame;
                if (!mugen::sim::net::decodeFrameInput(encoded.input(), frame))
                {
                    replayedConfirmedRemoval = false;
                    break;
                }
                replayedRemoval.tick(frame);
            }
            break;
        }
        expect(replayedConfirmedRemoval && replayedRemoval.hash() == afterRemoval.hash(),
               "confirmed participant-removal frames replay to the same remaining-world hash");
        std::vector<mugen::sim::VisualEntityView> visible;
        mugen::sim::view::collectVisualEntities(afterRemoval, visible);
        expect(!afterRemoval.ecs().alive(removedEntity) && !afterRemoval.ecs().alive(ownedEntity) &&
                   !afterRemoval.ecs().singleton<mugen::sim::PlayerSlots>().entities.contains(testCase.removedSlot) &&
                   std::none_of(visible.begin(), visible.end(), [&](const auto& entity) {
                       return entity.entity == removedEntity;
                   }) && sawParticipantDespawn(afterRemoval, removedEntity),
               "removed participant disappears from authority, player slots, and presentation");
        expect(afterRemoval.setup().players.size() == testCase.memberCount &&
                   mugen::sim::net::encodeWorldSetup(afterRemoval.setup()) == initialSetup &&
                   room->authority().slotCount() == testCase.memberCount &&
                   afterRemoval.ecs().singleton<mugen::sim::RoomState>().roomId == initialRoomId &&
                   afterRemoval.ecs().singleton<mugen::sim::RoomState>().config.id == initialRoomConfigId &&
                   afterRemoval.ecs().singleton<mugen::sim::RoomState>().battleRuleType == initialBattleRule &&
                   partyMonsterRoster(afterRemoval) == initialMonsters,
               "departure preserves initial roster, room parameters, and spawned monster roster");
        expect(room->hasSession(removedSession) && manager.findRoomBySession(removedSession) == nullptr &&
                   sender.results.empty(),
               "removed party seat remains in the room roster without an active session route");

        const auto survivorInputFrame = static_cast<std::uint32_t>(room->authority().currentFrame() + 1);
        room->submitInput(1001 + remainingSlot, makePartyRunInput(*room, remainingSlot, survivorInputFrame));
        for (int tick = 0; tick < 30; ++tick)
            room->tick(0.034f);
        expect(!room->finished() && sender.results.empty() && partyHeroX(*room, remainingSlot) != remainingBefore,
               "remaining online teammate continues to control its hero after participant removal");
        expectPartyFailureAfterRemoval(*room, sender, config);
        expect(sender.results.size() == 1 &&
                   sender.results.front().withdrawn_player_ids_size() == (testCase.disconnect ? 0 : 1) &&
                   (testCase.disconnect || sender.results.front().withdrawn_player_ids(0) ==
                                               config.players[testCase.removedSlot].playerId),
               "failure evidence distinguishes one accepted withdrawal from automatic disconnect");
        ++battleId;
    }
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

// 终局边界夹具只保留受控队员，排除初始房间的 AI 与传送；胜利与拾取仍由真实模拟帧提交。
void prepareFinalBossVictory(battle::BattleRoom& room)
{
    // 出生事实须先由完整权威帧消费，才能回收仍被这些事实引用的初始房间实体。
    room.tick(0.034f);
    auto& world = const_cast<mugen::sim::World&>(room.authority().world());
    std::vector<mugen::Entity> removed;
    world.ecs().each<mugen::sim::IdentityComponent>(
        [&](mugen::Entity entity, const mugen::sim::IdentityComponent& identity) {
            if (!identity.playerSlot)
                removed.push_back(entity);
        });
    for (const auto entity : removed)
        world.ecs().destroy(entity);
    world.ecs().flushDestroyed();
    for (const auto& [slot, entity] : world.ecs().singleton<mugen::sim::PlayerSlots>().entities)
    {
        (void)slot;
        world.ecs().get<mugen::sim::TransformComponent>(entity).position = {
            mugen::Fixed::fromInt(950), {}, mugen::Fixed::fromInt(600)};
    }
    // 同一夹具可能已演练过普通房胜利，不能把旧标记当作终房已经进入胜利。
    world.ecs().singleton<mugen::sim::RoomState>().victory = false;
    queueRoomState(room, mugen::RoomState::FightVictory, mugen::EnumRoomType::FinalBoss);
}

// 复用模拟的世界盒求交，确认远端夹具没有物理拾取接触。
bool goodsTouchParty(const mugen::sim::World& world, mugen::Entity goods)
{
    const auto& position = world.ecs().get<mugen::sim::TransformComponent>(goods).position;
    const auto radius = world.ecs().get<mugen::sim::HitboxesComponent>(goods).radius;
    const auto span = radius * mugen::Fixed::fromInt(2);
    const mugen::sim::WorldBox goodsBox{
        {position.x - radius, position.z - radius, position.y}, {span, span, span}};
    for (const auto& [slot, entity] : world.ecs().singleton<mugen::sim::PlayerSlots>().entities)
    {
        (void)slot;
        for (const auto& body : world.ecs().get<mugen::sim::HitboxesComponent>(entity).damage)
            if (mugen::sim::worldBoxesOverlap(goodsBox, body, nullptr))
                return true;
    }
    return false;
}

void testAuthoritativePveCompletion()
{
    FakeSender sender;
    const auto config = makePartyDungeonConfig(105);
    PartyClock clock;
    auto room = battle::BattleRoom::create(sender, config, {}, std::ref(clock));
    startParty(*room);
    queueRoomState(*room, mugen::RoomState::FightVictory, mugen::EnumRoomType::Normal);
    room->tick(0.1f);
    expect(!room->finished() && sender.results.empty(), "ordinary room victory does not finish entire party dungeon");
    queueRoomState(*room, mugen::RoomState::FightVictory, mugen::EnumRoomType::StageBoss);
    room->tick(0.1f);
    expect(!room->finished() && sender.results.empty(), "stage boss victory does not finish entire party dungeon");
    expect(std::none_of(sender.frames.begin(), sender.frames.end(), [](const auto& push) {
               return push.has_victory_window();
           }) && !room->partyVictoryEvidence(),
           "ordinary and stage boss confirmations produce no final victory evidence");

    prepareFinalBossVictory(*room);
    const auto beforeFinal = room->authority().currentFrame();
    const auto firstLockedPush = sender.frames.size();
    room->tick(0.2f);
    expect(!room->finished() && sender.results.empty() && sender.ends.empty(),
           "final boss victory opens a stay even without remaining goods");
    expect(sender.frames.size() == firstLockedPush + 2 && std::all_of(sender.frames.begin() + firstLockedPush,
               sender.frames.end(), [&](const auto& push) {
                   return push.has_victory_window() && push.victory_window().lock_frame() == beforeFinal + 1 &&
                          push.victory_window().remaining_ms() == 60000 && push.server_frame() > beforeFinal + 1;
                }), "catch-up reports the actual first locked frame, not the batch head");
    expect(room->partyVictoryEvidence() && room->partyVictoryEvidence()->lockFrame == beforeFinal + 1,
           "personal qualification is frozen on the first confirmed lock, not the catch-up batch head");
    expect(room->authority().currentFrame() > beforeFinal,
           "PvE completion keeps advancing while automatic collection is pending");
    for (int tick = 0; tick < 120 && !room->finished(); ++tick)
        room->tick(0.034f);
    expect(room->authority().world().ecs().singleton<mugen::sim::RoomState>().autoPickRemainingMs < mugen::Fixed{} &&
               !room->finished() && sender.results.empty(), "idle pickup timer does not settle a locked victory");
    clock.now = 59999;
    room->tick(0.034f);
    expect(!room->finished() && !sender.frames.empty() && sender.frames.back().victory_window().lock_frame() == beforeFinal + 1 &&
               sender.frames.back().victory_window().remaining_ms() == 1, "one millisecond remains on the original deadline");
    const auto atDeadline = room->authority().currentFrame();
    clock.now = 60000;
    room->tick(0.0f);
    expect(room->finished() && sender.results.size() == 1 && sender.ends.size() == 2 &&
               room->authority().currentFrame() == atDeadline,
           "zero dt at the real deadline settles party victory without an extra frame");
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
    const auto endFrame = room->authority().currentFrame();
    room->tick(1.0f);
    expect(sender.results.size() == 1 && room->authority().currentFrame() == endFrame,
           "ended PvE room never advances or publishes another result");
}

// 无动作文件时，收集已提交但物品仍存活；模拟拾取到期不是留场截止点。
void testFinalBossCollectWithoutMotion()
{
    FakeSender sender;
    PartyClock clock;
    auto room = battle::BattleRoom::create(sender, makePartyDungeonConfig(135), {}, std::ref(clock));
    expect(room != nullptr, "motionless automatic collection room creates");
    if (!room)
        return;
    startParty(*room);
    prepareFinalBossVictory(*room);
    room->tick(0.034f);
    auto& world = const_cast<mugen::sim::World&>(room->authority().world());
    const auto& state = world.ecs().singleton<mugen::sim::RoomState>();
    expect(state.victory && state.autoPickRemainingMs == mugen::sim::room::rules::kPlotSceneAutoPickMs &&
               !room->finished(), "motionless fixture starts with the full automatic pickup delay");
    const auto id = mugen::conf::Config::instance().goodsDropId(mugen::conf::GoodsDropRole::HpPotion);
    mugen::sim::TransformComponent transform;
    transform.position = {mugen::Fixed::fromInt(1600), {}, mugen::Fixed::fromInt(100)};
    const auto goods = mugen::sim::room::rules::spawnGoods(world, id, transform, false);
    world.ecs().get<mugen::sim::MotionStateComponent>(goods).motionFile.clear();
    expect(!goodsTouchParty(world, goods), "motionless goods start outside physical pickup range");
    const auto dt = mugen::sim::kLogicDtMs.raw;
    const auto deadline = world.frame() + (state.autoPickRemainingMs.raw + dt - 1) / dt;
    for (int tick = 0; tick < 180 && !room->finished() && world.frame() < deadline; ++tick)
        room->tick(0.033f);
    const auto* collected = world.ecs().tryGet<mugen::sim::GoodsStateComponent>(goods);
    expect(collected && collected->phase == mugen::sim::GoodsPhase::Collect &&
               collected->collector == mugen::sim::view::playerEntity(world, 0) &&
               !mugen::sim::room::rules::hasPendingGoodsCollect(world),
           "motionless goods commit collection without requiring a completion pulse");
    expect(state.autoPickRemainingMs < mugen::Fixed{} && !room->finished() && world.frame() == deadline &&
               sender.results.empty(), "motionless collection commits at pickup time without ending the stay");
    clock.now = 3600000;
    room->tick(30.0f);
    expect(room->finished() && world.frame() == deadline && sender.results.size() == 1 &&
               sender.results.front().end_frame() == deadline &&
               sender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_VICTORY,
           "sleep crossing the victory deadline settles before any catch-up frame");
}

// BattleRoom 必须跨过自动准入与 Collect 尾段；每个会话重放同一批确认帧。
void testFinalBossAutomaticCollectionReplay()
{
    FakeSender sender;
    const auto config = makePartyDungeonConfig(127);
    PartyClock clock;
    auto room = battle::BattleRoom::create(sender, config, {}, std::ref(clock));
    expect(room != nullptr, "final boss automatic collection room creates");
    if (!room)
        return;
    startParty(*room);
    prepareFinalBossVictory(*room);
    auto& world = const_cast<mugen::sim::World&>(room->authority().world());
    const auto& goodsTable = mugen::conf::Config::instance().table<mugen::conf::GoodsConfig>();
    const auto keyRow = std::find_if(goodsTable.begin(), goodsTable.end(), [](const auto& row) {
        return row.portalKey > 0 && row.resSpineId > 0;
    });
    expect(keyRow != goodsTable.end(), "configured goods provide an observable automatic pickup grant");
    if (keyRow == goodsTable.end())
        return;

    // 远端抛射物走真实收集与动作回收，钥匙余额是收集已提交的可观察事实。
    mugen::sim::TransformComponent transform;
    transform.position = {mugen::Fixed::fromInt(1600), {}, mugen::Fixed::fromInt(100)};
    const auto goods = mugen::sim::room::rules::spawnGoods(world, keyRow->id, transform, true);
    mugen::MotionPlayer collectMotion;
    const auto& motion = world.ecs().get<mugen::sim::MotionStateComponent>(goods);
    const bool hasCollectMotion = collectMotion.bind(motion.motionFile) && collectMotion.play("death", "", false);
    expect(hasCollectMotion && mugen::Fixed::fromInt(collectMotion.getDurationMs()) > mugen::sim::kLogicDtMs,
           "configured dropped goods have a real Collect motion requiring future sim frames");
    if (!hasCollectMotion)
        return;
    const auto beforeKeys = world.ecs().singleton<mugen::sim::CopyRunState>().portalKeys;
    mugen::ByteBuffer snapshot;
    world.serialize(snapshot);
    std::vector<mugen::sim::World> clients(config.players.size());
    bool restoredAll = true;
    for (auto& client : clients)
    {
        snapshot.resetPosition();
        restoredAll = client.deserialize(snapshot) && client.hash() == world.hash() && restoredAll;
    }
    expect(restoredAll, "every client restores the controlled authoritative final boss world");
    if (!restoredAll)
        return;

    std::size_t replayedPushes = sender.frames.size();
    room->tick(0.034f);
    const auto victoryFrame = room->authority().currentFrame();
    expect(world.ecs().singleton<mugen::sim::RoomState>().victory &&
               world.ecs().singleton<mugen::sim::RoomState>().autoPickRemainingMs ==
                   mugen::sim::room::rules::kPlotSceneAutoPickMs && !room->finished() && sender.results.empty(),
           "real victory entry arms the sim pickup timer and leaves BattleRoom running");
    expect(world.ecs().get<mugen::sim::GoodsStateComponent>(goods).phase == mugen::sim::GoodsPhase::Spurt &&
               world.ecs().get<mugen::sim::GoodsStateComponent>(goods).collector.value == 0 &&
               !goodsTouchParty(world, goods),
           "remote dropped goods start uncollected outside party contact");

    bool decodedAll = true;
    bool sequentialFrames = true;
    bool waitedForTimer = true;
    bool waitedForCollection = true;
    bool grantCommitted = false;
    std::uint64_t collectFrame = 0;
    std::vector<std::uint64_t> completedFrames(clients.size(), 0);
    for (int tick = 0; tick < 240; ++tick)
    {
        for (std::size_t i = replayedPushes; i < sender.frames.size(); ++i)
        {
            const auto slot = static_cast<std::size_t>(sender.framesTo[i] - 1001);
            for (const auto& encoded : sender.frames[i].frames())
            {
                mugen::sim::FrameInput frame;
                if (!mugen::sim::net::decodeFrameInput(encoded.input(), frame))
                {
                    decodedAll = false;
                    continue;
                }
                if (frame.frame != clients[slot].frame() + 1)
                {
                    sequentialFrames = false;
                    continue;
                }
                clients[slot].tick(frame);
                if (!clients[slot].ecs().alive(goods) && completedFrames[slot] == 0)
                    completedFrames[slot] = frame.frame;
            }
        }
        replayedPushes = sender.frames.size();

        const auto& state = world.ecs().singleton<mugen::sim::RoomState>();
        if (state.autoPickRemainingMs >= mugen::Fixed{})
        {
            waitedForTimer = waitedForTimer && !room->finished() && sender.results.empty() &&
                world.ecs().get<mugen::sim::GoodsStateComponent>(goods).phase != mugen::sim::GoodsPhase::Collect &&
                world.ecs().singleton<mugen::sim::CopyRunState>().portalKeys == beforeKeys &&
                !goodsTouchParty(world, goods);
        }
        if (const auto* collecting = world.ecs().tryGet<mugen::sim::GoodsStateComponent>(goods);
            collecting && collecting->phase == mugen::sim::GoodsPhase::Collect)
        {
            if (collectFrame == 0)
                collectFrame = room->authority().currentFrame();
            grantCommitted = collecting->collector == mugen::sim::view::playerEntity(world, 0) &&
                world.ecs().singleton<mugen::sim::CopyRunState>().portalKeys == beforeKeys + keyRow->portalKey;
            waitedForCollection = waitedForCollection && !room->finished() && sender.results.empty();
        }
        if (room->finished() || !world.ecs().alive(goods))
            break;
        room->tick(0.033f);
    }
    expect(waitedForTimer && collectFrame > victoryFrame,
           "remote drop stays uncollected and result-free until the sim pickup deadline");
    expect(grantCommitted && waitedForCollection && !world.ecs().alive(goods) &&
               room->authority().currentFrame() > collectFrame &&
               world.ecs().singleton<mugen::sim::CopyRunState>().portalKeys == beforeKeys + keyRow->portalKey,
           "automatic grant and Collect tail complete through future sim ticks before victory ends");
    expect(!room->finished() && sender.results.empty(), "completed Collect motion cannot close the victory window");
    clock.now = 60000;
    room->tick(0.0f);
    expect(room->finished() && sender.results.size() == 1 && sender.ends.size() == config.players.size() &&
               sender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_VICTORY,
           "the real deadline after collection publishes exactly one party victory result");
    expect(decodedAll && sequentialFrames && std::all_of(clients.begin(), clients.end(), [&](const auto& client) {
               return client.frame() == world.frame() && client.hash() == world.hash();
           }), "every client replays all confirmed pickup and collection frames to the authoritative final hash");

    const auto endFrame = room->authority().currentFrame();
    bool framesBeforeEnd = sender.ends.size() == config.players.size();
    for (std::size_t slot = 0; slot < sender.ends.size(); ++slot)
    {
        std::uint32_t lastFrame = 0;
        for (std::size_t i = 0; i < sender.endsAfterFrames[slot]; ++i)
            if (sender.framesTo[i] == config.players[slot].sessionId)
                for (const auto& frame : sender.frames[i].frames())
                    lastFrame = std::max(lastFrame, frame.frame());
        framesBeforeEnd = framesBeforeEnd && lastFrame == endFrame && sender.ends[slot].end_frame() == endFrame;
    }
    expect(framesBeforeEnd && !sender.results.empty() && sender.results.front().end_frame() == endFrame &&
               std::all_of(completedFrames.begin(), completedFrames.end(), [&](auto frame) { return frame == endFrame; }),
           "every teammate receives the final confirmed collection frame before the matching end push");
    const auto framePushes = sender.frames.size();
    room->tick(1.0f);
    expect(sender.results.size() == 1 && sender.ends.size() == config.players.size() &&
               sender.frames.size() == framePushes && room->authority().currentFrame() == endFrame,
           "completed final boss room stops advancing and never publishes duplicate results");
}

// 共用发送端不记录 End 收件人；只在本组测试额外捕获目标会话。
class PartyResultSender final : public battle::IBattleSender
{
public:
    FakeSender sent;
    std::vector<std::uint32_t> endTo;
    std::function<void()> onResult;
    std::function<void()> onFrames;

    void sendStart(std::uint32_t id, const PB::Battle::BattleStartPush& push) override { sent.sendStart(id, push); }
    void sendFrames(std::uint32_t id, const PB::Battle::BattleFramesPush& push) override
    {
        sent.sendFrames(id, push);
        if (onFrames)
            onFrames();
    }
    void sendSnapshot(std::uint32_t id, const PB::Battle::BattleSnapshotPush& push) override
    {
        sent.sendSnapshot(id, push);
    }
    void sendEnd(std::uint32_t id, const PB::Battle::BattleEndPush& push) override
    {
        endTo.push_back(id);
        sent.sendEnd(id, push);
    }
    void sendResult(const PB::BattleInternal::BattleResultReq& result) override
    {
        sent.sendResult(result);
        if (onResult)
            onResult();
    }
};

void expectPartySettlement(battle::BattleRoom& room, const PartyResultSender& sender,
                           const battle::BattleRoomConfig& config, bool won,
                           const std::vector<std::uint32_t>& recipients)
{
    const auto& sent = sender.sent;
    const auto frame = room.authority().currentFrame();
    if (!sent.results.empty())
        std::printf("[Settlement] copy=%d frame=%u end=%u reason=%d pve=%d ends=%zu results=%zu\n", config.copyId,
                    static_cast<unsigned>(frame), static_cast<unsigned>(sent.results.front().end_frame()),
                    sent.results.front().reason(), sent.results.front().pve_result(), sent.ends.size(), sent.results.size());
    const auto reason = static_cast<std::int32_t>(won ? battle::BattleEndReason::Ko : battle::BattleEndReason::Abort);
    const auto matches = [&](const auto& message) {
        if (message.battle_id() != config.battleId || message.end_frame() != frame || message.reason() != reason ||
            message.winner_camp() != 0 || message.players_size() != static_cast<int>(config.players.size()))
            return false;
        for (int i = 0; i < message.players_size(); ++i)
        {
            const auto& expected = config.players[i];
            const auto& actual = message.players(i);
            if (actual.player_id() != expected.playerId || actual.slot() != expected.slot ||
                actual.camp() != expected.camp || actual.win() != won)
                return false;
        }
        return true;
    };
    expect(room.finished() && PB::BattleInternal::BattleResultReq::Id == 60002 && sent.results.size() == 1 &&
               matches(sent.results.front()) && sent.results.front().copy_id() == config.copyId &&
               sent.results.front().party_dungeon_id() == config.partyDungeonId &&
               sent.results.front().mode() == PB::BattleInternal::BATTLE_MODE_PARTY_DUNGEON &&
               sent.results.front().pve_result() == (won ? PB::BattleInternal::PVE_RESULT_VICTORY :
                                                          PB::BattleInternal::PVE_RESULT_FAILURE),
           "one typed 60002 retains the entire initial roster, run identity and authoritative outcome");
    bool aligned = std::is_permutation(sender.endTo.begin(), sender.endTo.end(), recipients.begin(), recipients.end());
    for (std::size_t i = 0; i < sent.ends.size(); ++i)
    {
        std::uint32_t last = 0;
        for (std::size_t j = 0; j < sent.endsAfterFrames[i]; ++j)
            if (sent.framesTo[j] == sender.endTo[i])
                for (const auto& confirmed : sent.frames[j].frames())
                    last = confirmed.frame();
        aligned = aligned && last == frame && matches(sent.ends[i]);
    }
    expect(aligned, "only connected members receive End after their final confirmation with the frozen roster");
    const auto pushes = sent.frames.size();
    room.tick(1.0f);
    expect(room.authority().currentFrame() == frame && sent.frames.size() == pushes &&
               sent.results.size() == 1 && sent.ends.size() == recipients.size(),
           "finished party never advances or repeats End or 60002");
}

// 建房名单顺序、模拟槽号与正在路由的会话是三种不同身份。
void testShuffledPartySeatsAndRemovalRetry()
{
    PartyResultSender sender;
    FakeSender nextSender;
    battle::BattleRoomManager manager;
    auto config = makePartyDungeonConfig(142, 3);
    std::rotate(config.players.begin(), config.players.begin() + 2, config.players.end()); // 2, 0, 1
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok, "shuffled party seats create");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    const auto setup = mugen::sim::net::encodeWorldSetup(room->authority().world().setup());
    const auto& removed = config.players[1];
    using Code = battle::PartyMemberRemovalCode;
    expectRemovePartyMember(manager, config, 1, Code::Accepted, "remove slot zero at roster index one");
    room->setSessionOnline(removed.sessionId, true);
    expect(room->partyMemberDeparted(removed.sessionId) && !room->markReady(removed.sessionId) &&
               room->hasSession(removed.sessionId) && !manager.findRoomBySession(removed.sessionId),
           "the original seat remains departed despite a late online notification");

    auto next = makePartyDungeonConfig(143, 1);
    ++next.partyDungeonId;
    next.players.front() = removed;
    expect(manager.createRoom(nextSender, next) == battle::CreateRoomResult::Ok,
           "departed session enters another run before the old one starts");
    auto* replacement = manager.findRoom(next.battleId);
    expectRemovePartyMember(manager, config, 1, Code::Accepted, "retry on the old live room remains idempotent");
    expect(replacement && manager.findRoomBySession(removed.sessionId) == replacement &&
               !replacement->partyMemberDeparted(removed.sessionId), "old retry preserves the new seat and route");

    room->markReady(1002);
    room->markReady(1003);
    room->tick(0.0f);
    const auto& sent = sender.sent;
    bool frozen = sent.startTo == std::vector<std::uint32_t>{1003, 1002} && sent.starts.size() == 2;
    for (std::size_t i = 0; i < sent.starts.size() && frozen; ++i)
    {
        const auto& start = sent.starts[i];
        frozen = start.slot_count() == 3 && start.players_size() == 3 && start.setup() == setup &&
                 start.local_slot() == (i == 0 ? 2u : 1u);
        for (int j = 0; j < start.players_size() && frozen; ++j)
        {
            const auto& original = config.players[j];
            const auto& actual = start.players(j);
            frozen = actual.slot() == static_cast<std::uint32_t>(original.slot) &&
                     actual.player_id() == original.playerId && actual.name() == original.name &&
                     actual.appearance().SerializeAsString() == original.appearance.SerializeAsString();
        }
    }
    expect(frozen, "Start keeps all original appearances in roster order and targets only the remaining seats");
    PB::Battle::BattleResyncReq resync;
    resync.set_battle_id(config.battleId);
    room->handleResync(removed.sessionId, resync);
    room->submitInput(removed.sessionId, partyMove(*room, 0, 1, mugen::sim::DirectionKey::Right));
    expect(sent.snapshots.empty() && room->authority().needsInput(0, 1),
           "departed slot cannot submit or resync before the queued removal commits");
    room->tick(0.034f);
    const auto& slots = room->authority().world().ecs().singleton<mugen::sim::PlayerSlots>().entities;
    expect(slots.size() == 2 && slots.contains(1) && slots.contains(2) && sent.framesTo == sent.startTo,
           "first confirmed frame removes the simulation slot, not the roster index");
    queueRoomState(*room, mugen::RoomState::FightFailure, mugen::EnumRoomType::Normal);
    room->tick(0.034f);
    expectPartySettlement(*room, sender, config, false, {1003, 1002});
    expectRemovePartyMember(manager, config, 1, Code::Accepted, "ended departed seat still acknowledges retry");
    expectRemovePartyMember(manager, config, 0, Code::BattleEnded, "ended active seat was not removed");
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId, removed.playerId, 1002, kWithdraw) ==
               Code::InvalidMember, "wrong original session is rejected before idempotence and Ended");
    expect(manager.findRoomBySession(removed.sessionId) == replacement && manager.activeSessionCount() == 1,
           "ending the old run and retrying removal preserve the replacement route");
    manager.tickAll(battle::kEndDestroySeconds);
    manager.collectGarbage();
    expectRemovePartyMember(manager, config, 1, Code::BattleNotFound, "collected run no longer acknowledges removal");
    expect(replacement && manager.findRoomBySession(removed.sessionId) == replacement &&
               manager.roomCount() == 1 && nextSender.results.empty(), "old GC leaves the new run intact");
}

battle::BattleRoomConfig selectedPartyCopy(std::uint32_t battleId, std::int32_t copyId)
{
    auto config = makePartyDungeonConfig(battleId);
    const auto& tables = mugen::conf::Config::instance();
    config.copyId = copyId;
    const auto stage = tables.get<mugen::conf::CopyConfig>(copyId).stageId;
    config.roomId = tables.get<mugen::conf::StageConfig>(stage).roomId;
    return config;
}

// 只在等待就绪时读取权威世界，验证共用首房没有合并副本或等级加成。
void testSharedPartyStartingRoom()
{
    const auto check = [](std::int32_t copyId, std::int32_t bonus) {
        FakeSender sender;
        const auto config = selectedPartyCopy(151, copyId);
        auto room = battle::BattleRoom::create(sender, config);
        expect(room && room->waitingReady() && room->authority().currentFrame() == 0,
               "visible party copy sharing a starting room is admitted at frame zero");
        if (!room)
            return;
        const auto& world = room->authority().world();
        const auto* copy = mugen::sim::room::rules::selectedCopy(world);
        const auto* stage = mugen::sim::room::rules::selectedStage(world);
        expect(world.setup().copyId == copyId && world.setup().roomId == 2010601 && copy && copy->id == copyId &&
                   stage && stage->id == copy->stageId && stage->roomId == world.setup().roomId,
               "shared starting room retains the selected copy and its own stage");
        expect(mugen::sim::room::rules::monsterLevelBonus(world) == bonus,
               "shared starting room retains the selected copy's monster level bonus");
    };
    check(10106, 230);
    check(20106, 370);
}

mugen::Entity defenseObjective(const mugen::sim::World& world)
{
    using namespace mugen::sim;
    mugen::Entity target{};
    world.ecs().each<IdentityComponent>([&](mugen::Entity entity, const IdentityComponent& identity) {
        if (identity.configId == 5005 && identity.roleType == mugen::EntityRoleType::kAthena &&
            identity.camp == mugen::EntityCamp::OurFriend)
            target = entity;
    });
    return target;
}

void testDefenseTargetDeathFailure()
{
    using namespace mugen::sim;
    PartyResultSender sender;
    const auto config = selectedPartyCopy(128, 1306);
    const auto stage = mugen::conf::Config::instance().get<mugen::conf::CopyConfig>(config.copyId).stageId;
    auto room = battle::BattleRoom::create(sender, config);
    expect(room && stage == 40716 && config.roomId == 2071601, "party defense uses the configured 1306 entry");
    if (!room)
        return;
    startParty(*room);
    advanceToProcess(*room);
    auto& world = const_cast<World&>(room->authority().world());
    const auto& state = world.ecs().singleton<RoomState>();
    const auto& players = world.ecs().singleton<PlayerSlots>().entities;
    const auto heroesAlive = [&] {
        return players.size() == 2 && std::all_of(players.begin(), players.end(), [&](const auto& player) {
            return !world.ecs().get<HealthComponent>(player.second).dead;
        });
    };
    const auto target = defenseObjective(world);
    expect(world.setup().aiEnabled && state.state == mugen::RoomState::Process && state.roomId == config.roomId &&
               state.battleRuleType == mugen::EnumBattleRule::Defense &&
               heroesAlive() && partyMonsterRoster(world).empty() && target.value != 0 &&
               !world.ecs().get<HealthComponent>(target).dead && sender.sent.results.empty(),
           "1306 starts with two living heroes and friendly Athena before the first enemy wave");
    if (!target.value)
        return;

    // 仅合成一次致死伤害。非英雄完成死亡会同帧回收，以 DeathEnd 专属的 RoleDeath 观察完成。
    health::rules::applyDelta(world, target, -world.ecs().get<HealthComponent>(target).hp, HpCause::Hit, target);
    bool announced = false;
    bool completed = false;
    bool registered = false;
    bool ordered = world.ecs().get<HealthComponent>(target).dead;
    for (int tick = 0; tick < 360 && !room->finished(); ++tick)
    {
        room->tick(0.033f);
        const bool recorded = std::find(state.recorded.begin(), state.recorded.end(), mugen::RoomState::FightFailure) !=
                              state.recorded.end();
        if (world.ecs().alive(target))
        {
            const auto& role = world.ecs().get<RoleStateComponent>(target);
            announced |= role.deathAnnounced && !role.deathCompleted;
            ordered &= !recorded && !state.failure;
        }
        else if (!completed)
        {
            for (const auto& event : view::worldEvents(world))
                if (event.entity == target && std::holds_alternative<RoleDeath>(event.payload))
                    completed = announced;
        }
        ordered &= !recorded || completed;
        if (!state.failure)
        {
            ordered &= !room->finished() && sender.sent.results.empty() && sender.sent.ends.empty();
            registered |= completed && recorded;
        }
        ordered &= heroesAlive() && !state.reviving && !state.victory;
    }
    expect(ordered && announced && completed && registered && state.failure && mugen::sim::room::rules::canRevive(world),
           "only completed Athena death registers FightFailure before failure despite living heroes and revive budget");
    expectPartySettlement(*room, sender, config, false, {1001, 1002});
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
    battle::BattleRoomManager leaveManager;
    const auto leaveConfig = makePartyDungeonConfig(107);
    leaveManager.createRoom(leaveSender, leaveConfig);
    auto* left = leaveManager.findRoom(107);
    startParty(*left);
    advanceToProcess(*left);
    const auto leftFrame = left->authority().currentFrame();
    const float leftBefore = partyHeroX(*left, 0);
    PB::Battle::BattleLeaveReq leave;
    leave.set_battle_id(107);
    left->handleLeave(1002, leave);
    left->tick(0.034f);
    expect(!left->finished() && leaveSender.results.empty() &&
                left->authority().world().ecs().singleton<mugen::sim::PlayerSlots>().entities.contains(1) &&
                leaveManager.findRoomBySession(1002) == left,
            "direct client PvE leave cannot bypass Game-managed Town return");
    const auto leftInputFrame = static_cast<std::uint32_t>(left->authority().currentFrame() + 1);
    left->submitInput(1001, makePartyRunInput(*left, 0, leftInputFrame));
    for (int tick = 0; tick < 30; ++tick)
        left->tick(0.034f);
    expect(left->authority().currentFrame() > leftFrame && partyHeroX(*left, 0) != leftBefore &&
               leaveSender.results.empty(),
            "remaining party member continues after a rejected direct client leave");
    std::uint32_t leftOldSession = 0;
    expect(left->rejoin(22, 3007, leftOldSession) == battle::RejoinResult::NoPlayer,
            "party dungeon never exposes Battle rejoin to a client leave request");

    FakeSender offlineSender;
    auto offline = battle::BattleRoom::create(offlineSender, makePartyDungeonConfig(108));
    startParty(*offline);
    advanceToProcess(*offline);
    const auto offlineFrame = offline->authority().currentFrame();
    const float offlineBefore = partyHeroX(*offline, 0);
    offline->setSessionOnline(1002, false);
    offline->tick(0.034f);
    expect(!offline->finished() && offlineSender.results.empty() &&
               !offline->authority().world().ecs().singleton<mugen::sim::PlayerSlots>().entities.contains(1),
           "party disconnect immediately removes only the participant without grace failure");
    const auto offlineInputFrame = static_cast<std::uint32_t>(offline->authority().currentFrame() + 1);
    offline->submitInput(1001, makePartyRunInput(*offline, 0, offlineInputFrame));
    for (int tick = 0; tick < 30; ++tick)
        offline->tick(0.034f);
    expect(offline->authority().currentFrame() > offlineFrame && partyHeroX(*offline, 0) != offlineBefore &&
               offlineSender.results.empty(),
           "remaining party member still receives input after another member disconnects");
    std::uint32_t offlineOldSession = 0;
    expect(offline->rejoin(22, 3008, offlineOldSession) == battle::RejoinResult::NoPlayer,
            "party dungeon disconnect cannot rejoin a departed participant");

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
void inflictPartyWipe(battle::BattleRoom& room)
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
}

void wipeParty(battle::BattleRoom& room)
{
    inflictPartyWipe(room);
    const auto& world = room.authority().world();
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

std::vector<mugen::Entity> livingEnemies(const mugen::sim::World& world)
{
    using namespace mugen::sim;
    const auto hero = view::playerEntity(world, 0);
    const auto hostile = world.ecs().get<IdentityComponent>(hero).hostileMask;
    std::vector<mugen::Entity> enemies;
    world.ecs().each<IdentityComponent, HealthComponent>(
        [&](mugen::Entity entity, const IdentityComponent& identity, const HealthComponent& health) {
            if (identity.kind == SpawnKind::Role && hasAny(hostile, identity.camp) && !health.dead &&
                !world.ecs().has<InactiveComponent>(entity) && !world.ecs().has<DespawningComponent>(entity))
                enemies.push_back(entity);
        });
    return enemies;
}

// 只通过 HP 入口合成致死伤害，动作完成、退场与胜负由后续权威帧决定。
void lethalPartyHit(mugen::sim::World& world, mugen::Entity entity, mugen::Entity source)
{
    using namespace mugen::sim;
    health::rules::applyDelta(world, entity, -world.ecs().get<HealthComponent>(entity).hp, HpCause::Hit, source);
}

void inflictLethalHitsOnEnemies(mugen::sim::World& world)
{
    const auto enemies = livingEnemies(world);
    expect(!enemies.empty(), "configured copy room has live hostile roles to defeat");
    for (const auto entity : enemies)
        lethalPartyHit(world, entity, mugen::sim::view::playerEntity(world, 0));
}

bool partyRecorded(const mugen::sim::RoomState& state, mugen::RoomState phase)
{
    return std::find(state.recorded.begin(), state.recorded.end(), phase) != state.recorded.end();
}

void finishPartyVictory(battle::BattleRoom& room, const PartyResultSender& sender,
                        const battle::BattleRoomConfig& config, PartyClock& clock)
{
    const auto& state = room.authority().world().ecs().singleton<mugen::sim::RoomState>();
    bool waited = false;
    bool noEarlyResult = true;
    for (int i = 0; i < 600 && !room.finished(); ++i)
    {
        waited |= state.victory && state.autoPickRemainingMs >= mugen::Fixed{};
        noEarlyResult &= sender.sent.ends.empty() && sender.sent.results.empty() && !state.failure;
        if (waited && state.autoPickRemainingMs < mugen::Fixed{} &&
            !mugen::sim::room::rules::hasPendingGoodsCollect(room.authority().world()))
            break;
        room.tick(0.033f);
    }
    expect(waited && noEarlyResult && state.victory && !state.failure && state.autoPickRemainingMs < mugen::Fixed{} &&
               state.roomType == mugen::EnumRoomType::FinalBoss && state.roomId == config.roomId,
           "single-room FinalBoss stays open through automatic collection");
    expect(!room.finished() && mugen::sim::view::isFinalVictoryLocked(room.authority().world()),
           "real single-room victory remains locked until its deadline");
    clock.now = 60000;
    room.tick(0.0f);
    expectPartySettlement(room, sender, config, true, {1001, 1002});
}

void testPartySurvive(std::int32_t copyId, std::int32_t roomId, int seconds, bool earlyClear)
{
    using namespace mugen::sim;
    PartyResultSender sender;
    const auto config = selectedPartyCopy(131, copyId);
    PartyClock clock;
    auto room = battle::BattleRoom::create(sender, config, {}, std::ref(clock));
    expect(room && config.roomId == roomId, "party Survive uses the configured initial room");
    if (!room)
        return;
    startParty(*room);
    advanceToProcess(*room);
    auto& world = const_cast<World&>(room->authority().world());
    const auto& state = world.ecs().singleton<RoomState>();
    const auto& run = world.ecs().singleton<CopyRunState>();
    const auto limit = mugen::Fixed::fromInt(seconds);
    expect(world.setup().aiEnabled && state.roomId == roomId && state.state == mugen::RoomState::Process &&
               state.roomType == mugen::EnumRoomType::FinalBoss && state.battleRuleType == mugen::EnumBattleRule::Survive &&
               state.limitSeconds == limit && !livingEnemies(world).empty(),
           "real party Survive enters combat with AI, living enemies and the authored time limit");
    if (earlyClear)
        inflictLethalHitsOnEnemies(world);
    std::uint64_t crossed = 0;
    int reviveRequests = 0;
    bool clean = true;
    for (int i = 0; i < 1800 && !room->finished() && !partyRecorded(state, mugen::RoomState::FightVictory); ++i)
    {
        const auto before = run.elapsedSeconds;
        // 跨限分支只通过会话输入上下错位移动；团灭后按真实共享预算请求复活。
        if (!earlyClear && state.reviving && mugen::sim::room::rules::canRevive(world))
        {
            room->handleRevive(1002, makeRevive(config.battleId));
            ++reviveRequests;
        }
        if (!earlyClear && i % 15 == 0)
            for (const auto& player : config.players)
            {
                const auto direction = (i / 15 + player.slot) % 2 == 0 ? DirectionKey::Up : DirectionKey::Down;
                room->submitInput(player.sessionId, partyMove(*room, player.slot, room->authority().currentFrame() + 1,
                                                             direction));
            }
        room->tick(0.033f);
        if (before < limit && run.elapsedSeconds >= limit)
            crossed = world.frame();
        clean &= !state.failure && !state.victory && sender.sent.results.empty() && sender.sent.ends.empty();
        if (!earlyClear)
            clean &= !livingEnemies(world).empty();
    }
    std::printf("[Survive] copy=%d early=%d crossed=%llu stop=%llu living=%zu usedRevives=%d\n", copyId, earlyClear,
                static_cast<unsigned long long>(crossed), static_cast<unsigned long long>(world.frame()),
                livingEnemies(world).size(), run.usedRevives);
    expect(clean && !state.reviving && reviveRequests == run.usedRevives && state.wave == 0 &&
               partyRecorded(state, mugen::RoomState::FightVictory) &&
               (earlyClear ? run.elapsedSeconds < limit && partyMonsterRoster(world).empty() :
                             crossed != 0 && world.frame() == crossed + 1),
           "Survive registers only after early clearance or one frame after crossing with enemies still alive");
    finishPartyVictory(*room, sender, config, clock);
}

// 逐波等待实际出生，末波只保留一名活敌，避免其他死亡完成抢先触发防守失败。
void testPartyDefenseTerminal(bool protect, int targetOffset)
{
    using namespace mugen::sim;
    PartyResultSender sender;
    const auto config = selectedPartyCopy(132, 1306);
    PartyClock clock;
    auto room = battle::BattleRoom::create(sender, config, {}, std::ref(clock));
    expect(room != nullptr, "party 1306 creates for last-wave settlement");
    if (!room)
        return;
    startParty(*room);
    advanceToProcess(*room);
    auto& world = const_cast<World&>(room->authority().world());
    const auto& state = world.ecs().singleton<RoomState>();
    const auto target = defenseObjective(world);
    const std::vector<std::int32_t> waves{2071602, 2071603, 2071604};
    const bool ready = world.setup().aiEnabled && state.roomId == 2071601 && state.state == mugen::RoomState::Process &&
                       state.roomType == mugen::EnumRoomType::FinalBoss && state.battleRuleType == mugen::EnumBattleRule::Defense &&
                       state.config.battleRuleParam == waves && target.value != 0;
    expect(ready, "party defense starts in the real FinalBoss with Athena and three wave templates");
    if (!ready)
        return;
    mugen::Entity last{};
    for (const auto id : waves)
    {
        for (int i = 0; i < 600 && !room->finished() && livingEnemies(world).empty(); ++i)
            room->tick(0.033f);
        const auto enemies = livingEnemies(world);
        std::vector<std::int32_t> ids;
        for (const auto enemy : enemies)
            ids.push_back(world.ecs().get<IdentityComponent>(enemy).configId);
        const bool spawned = !enemies.empty() && ids == mugen::conf::Config::instance().get<mugen::conf::RoomConfig>(id).monsterIds &&
                             !partyRecorded(state, mugen::RoomState::FightVictory) && !state.failure && state.roomId == config.roomId;
        expect(spawned, "defense spawns the ordered configured wave without winning or changing rooms");
        if (!spawned)
            return;
        if (id == waves.back())
            last = enemies.back();
        for (const auto enemy : enemies)
            if (enemy != last)
                lethalPartyHit(world, enemy, view::playerEntity(world, 0));
    }
    for (int i = 0; i < 360 && !room->finished() && partyMonsterRoster(world).size() > 1; ++i)
        room->tick(0.033f);
    const bool isolated = partyMonsterRoster(world).size() == 1 && livingEnemies(world) == std::vector<mugen::Entity>{last} &&
                          world.ecs().alive(target) && !world.ecs().get<HealthComponent>(target).dead &&
                          !room->finished() && sender.sent.ends.empty() && sender.sent.results.empty();
    expect(isolated, "all other enemies have retired before the last hostile and objective boundary");
    if (!isolated)
        return;

    std::uint64_t enemyHit = 0, targetHit = 0, enemyEnd = 0, targetEnd = 0, victory = 0, failure = 0;
    bool ordered = true;
    for (int i = 0; i < 600 && !room->finished(); ++i)
    {
        if (i == std::max(0, -targetOffset))
        {
            lethalPartyHit(world, last, view::playerEntity(world, 0));
            enemyHit = world.frame() + 1;
            ordered &= world.ecs().get<HealthComponent>(last).dead;
        }
        if (!protect && i == std::max(0, targetOffset))
        {
            lethalPartyHit(world, target, last);
            targetHit = world.frame() + 1;
            ordered &= world.ecs().get<HealthComponent>(target).dead;
        }
        room->tick(0.033f);
        ordered &= !state.reviving && !state.victory &&
                   (state.failure || (sender.sent.ends.empty() && sender.sent.results.empty()));
        for (const auto& event : view::worldEvents(world))
            if (std::holds_alternative<RoleDeath>(event.payload))
            {
                if (event.entity == last)
                    enemyEnd = world.frame();
                if (event.entity == target)
                    targetEnd = world.frame();
            }
        if (!victory && partyRecorded(state, mugen::RoomState::FightVictory))
            victory = world.frame();
        if (!failure && partyRecorded(state, mugen::RoomState::FightFailure))
            failure = world.frame();
        if (protect && victory)
            break;
    }
    std::printf("[Defense] protect=%d offset=%d enemyHit=%llu targetHit=%llu enemyEnd=%llu targetEnd=%llu "
                "victory=%llu failure=%llu stop=%llu\n", protect, targetOffset,
                static_cast<unsigned long long>(enemyHit), static_cast<unsigned long long>(targetHit),
                static_cast<unsigned long long>(enemyEnd), static_cast<unsigned long long>(targetEnd),
                static_cast<unsigned long long>(victory), static_cast<unsigned long long>(failure),
                static_cast<unsigned long long>(world.frame()));
    if (protect)
    {
        expect(ordered && enemyEnd > enemyHit && victory == enemyEnd && !failure && !targetEnd,
               "last enemy retirement registers protected defense victory");
        finishPartyVictory(*room, sender, config, clock);
        expect(world.ecs().alive(target) && !world.ecs().get<HealthComponent>(target).dead,
               "Athena survives all three waves and the final pickup deadline");
    }
    else
    {
        // 本末敌的死亡动作比目标多一帧。目标先受击时，停帧前末敌还未完成，不能补造事件。
        const bool unfinished = targetOffset == -1;
        const auto completionGap = static_cast<std::int64_t>(targetEnd) - static_cast<std::int64_t>(enemyEnd);
        const bool completionOrder = unfinished
            ? !enemyEnd && world.ecs().alive(last) && world.ecs().get<HealthComponent>(last).dead
            : enemyEnd > enemyHit && completionGap == targetOffset - 1;
        expect(ordered && targetEnd > targetHit && completionOrder &&
                   static_cast<std::int64_t>(targetHit) - static_cast<std::int64_t>(enemyHit) == targetOffset,
               "defense distinguishes lethal hit timing from observed death completions through End");
        expect(failure == (unfinished ? targetEnd : std::min(targetEnd, enemyEnd)) && state.failure && !victory &&
                   world.frame() == failure + 1,
               "first completed death with a dead objective registers failure and stops on the next frame");
        expectPartySettlement(*room, sender, config, false, {1001, 1002});
    }
}

bool reachCopy101FinalRoom(battle::BattleRoom& room, const FakeSender& sent)
{
    using namespace mugen::sim;
    startParty(room);
    advanceToProcess(room);
    auto& world = const_cast<World&>(room.authority().world());
    const auto& state = world.ecs().singleton<RoomState>();
    expect(world.setup().copyId == 101 && state.roomId == 2010101 && state.roomType == mugen::EnumRoomType::Normal &&
               state.state == mugen::RoomState::Process, "copy 101 enters its normal room in combat");
    inflictLethalHitsOnEnemies(world);
    for (int i = 0; i < 900 && !room.finished() && state.state != mugen::RoomState::End; ++i)
        room.tick(0.033f);
    mugen::Entity portal{};
    world.ecs().each<PortalStateComponent>([&](mugen::Entity entity, const PortalStateComponent& gate) {
        if (gate.roomId == 2010102 && gate.phase == PortalPhase::Active)
            portal = entity;
    });
    expect(portal.value && state.victory && !room.finished() && sent.results.empty() && sent.ends.empty(),
           "normal room victory opens the configured exit without publishing a dungeon result");
    if (!portal.value || room.finished())
        return false;
    world.ecs().get<TransformComponent>(view::playerEntity(world, 0)).position =
        world.ecs().get<TransformComponent>(portal).position;
    room.tick(0.033f);
    expect(state.roomId == 2010101 && state.transferRoom == 2010102 && !room.finished(),
           "portal contact queues transfer while the party remains in the ordinary room");
    room.tick(0.033f);
    advanceToProcess(room);
    const auto& finalRoom = world.ecs().singleton<RoomState>();
    const bool entered = finalRoom.roomId == 2010102 && finalRoom.roomType == mugen::EnumRoomType::FinalBoss &&
                         finalRoom.state == mugen::RoomState::Process && !finalRoom.victory && !room.finished() &&
                          world.ecs().singleton<PlayerSlots>().entities.size() == room.authority().slotCount() &&
                          sent.results.empty() && sent.ends.empty();
    expect(entered, "all party members transfer to the real final boss without carrying over victory");
    return entered;
}

namespace isolated
{
using namespace battle::phase_one;

// 仅为隔离读回夹具。原始判胜必须由真实建房、过门和终房导演产生，不由此夹具签发。
class TestAuthority final : public Authority
{
public:
    explicit TestAuthority(const FrozenRun& run) : m_admitted(run) {}
    std::optional<FrozenRun> consume(const FrozenRun& requested) override
    {
        if (m_used || requested != m_admitted)
            return std::nullopt;
        m_used = true;
        return m_admitted;
    }
    std::optional<ZeroReadback> verifyZero(const ZeroReview& review, const GoodsFindings& findings) override
    {
        ++reviews;
        if (!reviewZero)
            return std::nullopt;
        m_findings = findings;
        return reviewZero(review, *m_findings);
    }
    std::optional<GroupWrapUp> wrapUp(const Terminal& terminal, const SeatSeal& seal, std::uint64_t frame) override
    {
        ++wraps;
        auto result = GroupWrapUp{terminal, seal, frame, 55};
        if (wrongWrap)
            ++result.seal.seat.occupancyGeneration;
        return result;
    }
    std::function<ZeroReadback(const ZeroReview&, const GoodsFindings&)> reviewZero;
    bool wrongWrap = false;
    int reviews = 0;
    int wraps = 0;

private:
    FrozenRun m_admitted;
    std::optional<GoodsFindings> m_findings;
    bool m_used = false;
};

ZeroReadback auditedFixture(const ZeroReview& review, const GoodsFindings& findings)
{
    return {review, 51, 52, 53, 0, 0, 0, findings.localGoods};
}

PB::BattleInternal::BattleCreateReq soloRequest()
{
    auto config = makePartyDungeonConfig(177, 1);
    config.players.front().characterId = 5100000001LL;
    return createRequest(config);
}

const Runtime kRuntime{7, {{9}, 4}, {8}, 101, 40101, Difficulty::Normal};

FrozenRun openingFor(const PB::BattleInternal::BattleCreateReq& request)
{
    const auto& player = request.players(0);
    return {{{request.battle_id(), request.party_dungeon_id()}, battle::kServiceIdBattle, 7, 101,
             Difficulty::Normal, kRuntime.release, 30},
            {player.player_id(), player.character_id(), player.slot(), 33}, request.room_id(), request.random_seed(),
            kRuntime.inputsDigest, 34, FirstAdmission{35}, player.SerializeAsString()};
}

void testGoodsAuditBoundaries()
{
    using namespace mugen::sim;
    const auto& tables = mugen::conf::Config::instance();
    const auto hp = tables.goodsDropId(mugen::conf::GoodsDropRole::HpPotion);
    const auto ep = tables.goodsDropId(mugen::conf::GoodsDropRole::EpPotion);
    const auto& potion = tables.get<mugen::conf::GoodsConfig>(hp);
    expect(localGoodsEffect(potion) && localGoodsEffect(tables.get<mugen::conf::GoodsConfig>(ep)),
           "both packed potion effects are classified through their executable operations");
    auto unknown = potion;
    unknown.dropRole = mugen::conf::GoodsDropRole::EpPotion;
    expect(!localGoodsEffect(unknown), "declared energy drop cannot carry a different resource effect");
    unknown = potion;
    unknown.buffId = -1;
    expect(!localGoodsEffect(unknown), "a drop role alone cannot classify an empty goods effect");
    unknown = potion;
    unknown.specialabilityId = 1;
    expect(!localGoodsEffect(unknown), "extra ability path cannot inherit potion approval");
    unknown = potion;
    unknown.summonId = 1;
    expect(!localGoodsEffect(unknown), "extra summon path cannot inherit potion approval");
    unknown = potion;
    unknown.buffId = std::numeric_limits<std::int32_t>::max();
    expect(!localGoodsEffect(unknown), "unknown buff cannot prove local pickup");

    FakeSender sender;
    const auto request = soloRequest();
    const auto run = openingFor(request);
    auto room = battle::BattleRoom::createIsolated(sender, request, run, kRuntime, std::make_shared<TestAuthority>(run));
    expect(room != nullptr, "audit stream fixture admits a real room");
    if (!room)
        return;
    const auto& world = room->authority().world();
    const auto& finalRoom = tables.get<mugen::conf::RoomConfig>(2010102);
    ZeroReview review{{run, 1, battle::phase_one::Failure{}}, 1, {run.firstRoom, finalRoom.id}, {hp, ep}};
    for (const auto id : finalRoom.goodIds)
        if (id > 0)
            review.goods.insert(id);
    GoodsAuditor initial(run);
    initial.observe(world, world.goodsAudit());
    startParty(*room);
    room->tick(0.034f);
    const auto batch = world.goodsAudit();
    auto good = initial;
    good.observe(world, batch);
    expect(good.findings(review) != nullptr, "frame zero and first confirmed frame reconcile");
    auto mismatch = review;
    mismatch.goods.erase(ep);
    expect(!good.findings(mismatch), "unobserved but reachable potion must still be covered");
    mismatch = review;
    mismatch.rooms.erase(finalRoom.id);
    expect(!good.findings(mismatch), "unvisited destination cannot be omitted from audit");
    good.observe(world, batch);
    expect(!good.findings(review), "duplicate frame invalidates an otherwise complete audit");
    GoodsAuditor gap(run);
    gap.observe(world, batch);
    expect(!gap.findings(review), "missing bootstrap cannot be repaired with an empty tick");
    const auto rejected = [&](GoodsAuditFrame bad, const char* reason) {
        auto auditor = initial;
        auditor.observe(world, bad);
        expect(!auditor.findings(review), reason);
        auditor.observe(world, batch);
        expect(!auditor.findings(review), "replaying a valid batch cannot repair prior invalid facts");
    };
    auto bad = batch;
    bad.stream.reset();
    rejected(bad, "missing stream is not an empty event list");
    bad = batch;
    ++bad.frame;
    rejected(bad, "a skipped frame cannot be accepted as the next published batch");
    bad = batch;
    bad.stream = std::make_shared<GoodsAuditStream>();
    rejected(bad, "different stream cannot resume the same frame counter");
    bad = batch;
    bad.complete = false;
    rejected(bad, "incomplete facts cannot be interpreted as zero events");
    GoodsAuditEvent birth;
    birth.frame = batch.frame;
    birth.roomId = run.firstRoom;
    birth.entity.value = 0x100123;
    birth.configId = hp;
    auto pickup = birth;
    pickup.kind = GoodsAuditKind::Collect;
    pickup.collector = world.ecs().singleton<PlayerSlots>().entities.at(0);
    pickup.collectorSlot = 0;
    pickup.mode = GoodsAuditCollectMode::Physical;
    auto removed = birth;
    removed.kind = GoodsAuditKind::Despawn;
    auto sameFrame = batch;
    sameFrame.events = {birth, pickup, removed};
    auto sample = initial;
    sample.observe(world, sameFrame);
    const auto* recorded = sample.findings(review);
    expect(recorded && recorded->births.size() == 1 && recorded->pickups.size() == 1 && recorded->removals.size() == 1 &&
               recorded->order == std::vector<GoodsAuditKind>{GoodsAuditKind::Spawn, GoodsAuditKind::Collect,
                                                              GoodsAuditKind::Despawn} &&
               !recorded->remainingLocal, "ordered same-frame facts survive an empty final ECS sample");
    bad = sameFrame;
    ++bad.events[1].frame;
    rejected(bad, "event frame must agree with its published batch");
    bad = sameFrame;
    bad.events.erase(bad.events.begin());
    rejected(bad, "missing birth cannot be inferred from a pickup");
    bad = sameFrame;
    bad.events.insert(bad.events.begin() + 2, pickup);
    rejected(bad, "one instance cannot be collected twice");
    bad = sameFrame;
    bad.events[1].collectorSlot.reset();
    rejected(bad, "missing slot is not explicit slot zero");
    bad = sameFrame;
    bad.events[1].mode.reset();
    rejected(bad, "unknown pickup mode is not physical contact");
    bad = sameFrame;
    bad.events[1].portalKeyDelta = 1;
    rejected(bad, "unexpected grant does not match the approved goods effect");
    bad = sameFrame;
    for (auto& event : bad.events)
        event.configId = std::numeric_limits<std::int32_t>::max();
    rejected(bad, "unknown same-frame goods remain visible to the auditor after retirement");
    bad = sameFrame;
    bad.events[1].roomId = finalRoom.id;
    rejected(bad, "a reachable future room cannot collect the current room's goods");
    bad = sameFrame;
    bad.events[1].enteredFrame = batch.frame;
    rejected(bad, "a new visit cannot inherit a prior instance");
    bad = sameFrame;
    bad.events[1].mode = GoodsAuditCollectMode::Automatic;
    rejected(bad, "automatic collection is not a normal-room reward path");
    bad = sameFrame;
    bad.events[1].entity.value += 1u << mugen::Entity::kIndexBits;
    rejected(bad, "another generation cannot collect an earlier instance");
    bad = sameFrame;
    bad.events[2].kind = GoodsAuditKind::RoomCleanup;
    rejected(bad, "room cleanup requires an actual room transition");
    bad = sameFrame;
    bad.events.pop_back();
    rejected(bad, "unreported destruction conflicts with the world inventory");

    FakeSender restarted;
    auto authority = std::make_shared<TestAuthority>(run);
    authority->reviewZero = auditedFixture;
    auto restored = battle::BattleRoom::createIsolated(restarted, request, run, kRuntime, authority);
    expect(restored != nullptr, "stream discontinuity fixture starts from a real opening");
    if (!restored)
        return;
    startParty(*restored);
    auto& replaced = const_cast<World&>(restored->authority().world());
    replaced = replaced.clone();
    queueRoomState(*restored, mugen::RoomState::FightFailure, mugen::EnumRoomType::Normal);
    restored->tick(0.2f);
    const auto originals = restored->phaseOneOriginals();
    expect(originals->terminal() && !originals->zeroProof() && !originals->seal() && !originals->wrapUp() &&
               !authority->reviews && !authority->wraps,
           "a cloned world preserves the terminal but cannot reach the zero authority or seal the seat");
}

void testControlledDelivery(const std::string& bytes, const FrozenRun& run);
void testControlledAbort(const std::string& bytes, const FrozenRun& run);
void testControlledLifecycle(const std::string& bytes, const FrozenRun& run);

void testIsolatedOpeningWire()
{
    FakeSender sender;
    const auto request = soloRequest();
    const auto frozen = openingFor(request);
    auto room = battle::BattleRoom::createIsolated(sender, request, frozen, kRuntime,
                                                   std::make_shared<TestAuthority>(frozen));
    expect(room != nullptr, "wire fixture uses a real isolated room");
    if (!room)
        return;
    const auto initial = encodeOriginals(*room->phaseOneOriginals());
    expect(initial && initial->has_run() && !initial->has_terminal() && !initial->has_zero() && !initial->has_seal() &&
               !initial->has_wrap_up(), "admitted room exports only its immutable opening before decision");
    if (!initial)
        return;
    PB::BattleInternal::PhaseOneOpening wire;
    *wire.mutable_run() = initial->run();
    *wire.mutable_create() = request;
    wire.set_pvp(false);
    const auto bytes = wire.SerializeAsString();
    const auto decoded = decodeOpening(bytes, kRuntime);
    expect(decoded && decoded->run == frozen && decoded->create.SerializeAsString() == request.SerializeAsString(),
           "explicit false and slot zero survive strict opening decoding with exact spec bytes");
    testControlledDelivery(bytes, frozen);
    testControlledAbort(bytes, frozen);
    testControlledLifecycle(bytes, frozen);
    expect(!decodeOpening(bytes + bytes, kRuntime) && !decodeOpening(bytes.substr(0, bytes.size() - 1), kRuntime),
           "merged or truncated opening envelopes are rejected");
    auto withoutPvp = wire;
    withoutPvp.clear_pvp();
    const std::string explicitFalse("\x18\x00", 2);
    expect(decodeOpening(explicitFalse + withoutPvp.SerializeAsString(), kRuntime).has_value() &&
               !decodeOpening(explicitFalse + bytes, kRuntime),
           "opening field order is immaterial but duplicate explicit false is rejected");
    const auto reject = [&](auto change, const char* reason) {
        auto bad = wire;
        change(bad);
        expect(!decodeOpening(bad.SerializeAsString(), kRuntime), reason);
    };
    reject([](auto& msg) { msg.clear_run(); }, "missing original run rejected");
    reject([](auto& msg) { msg.clear_create(); }, "missing actual Create rejected");
    reject([](auto& msg) { msg.clear_pvp(); }, "absent PvP confirmation is not false");
    reject([](auto& msg) { msg.set_pvp(true); }, "opening cannot disagree with actual PvP flag");
    reject([](auto& msg) { msg.mutable_run()->clear_slot(); }, "absent original slot is not slot zero");
    reject([](auto& msg) { msg.mutable_run()->clear_history(); }, "missing admission history rejected");
    reject([](auto& msg) { msg.mutable_run()->set_first_admission_record(0); }, "zero history reference rejected");
    reject([](auto& msg) { msg.mutable_run()->clear_admission_record(); }, "absent admission record rejected");
    reject([](auto& msg) { msg.mutable_run()->set_inputs_digest(std::string(32, '\0')); }, "zero digest rejected");
    reject([](auto& msg) { msg.mutable_run()->set_release_fingerprint(std::string(31, 'a')); }, "short fingerprint rejected");
    reject([](auto& msg) { msg.mutable_run()->set_difficulty(static_cast<PB::BattleInternal::PhaseOneDifficulty>(89)); },
           "unknown difficulty rejected");
    reject([](auto& msg) { msg.mutable_run()->set_occupancy_generation(0); }, "zero occupancy generation rejected");
    reject([](auto& msg) { msg.mutable_create()->mutable_players(0)->set_session_id(901); }, "changed session rejected");
    reject([](auto& msg) { msg.mutable_create()->mutable_players(0)->mutable_hotbar()->SwapElements(0, 1); },
           "equivalent loadout in a different repeated-field order is not the original spec");
    reject([](auto& msg) { msg.mutable_run()->mutable_player_spec()->append("\x30\x00", 2); },
           "redundant default slot changes original spec bytes");
    auto runtime = kRuntime;
    runtime.battleInstance = 0;
    wire.mutable_run()->set_battle_instance(0);
    expect(decodeOpening(wire.SerializeAsString(), runtime).has_value(), "explicit Battle instance zero is valid");
    wire.mutable_run()->clear_battle_instance();
    expect(!decodeOpening(wire.SerializeAsString(), runtime), "absent instance cannot alias zero");
    wire.mutable_run()->set_battle_instance(kRuntime.battleInstance);
    auto* prior = wire.mutable_run()->mutable_prior_release();
    prior->set_battle_id(176);
    prior->set_party_dungeon_id(9000000000ULL);
    prior->set_character_id(frozen.seat.characterId);
    prior->set_release_version(kRuntime.release.version);
    prior->set_release_fingerprint(initial->run().release_fingerprint());
    prior->set_occupancy_generation(32);
    prior->set_close_record(42);
    prior->set_release_record(43);
    const auto later = decodeOpening(wire.SerializeAsString(), kRuntime);
    expect(later && std::holds_alternative<PriorRelease>(later->run.history), "verified predecessor projection decodes");
    reject([](auto& msg) { msg.mutable_run()->mutable_prior_release()->clear_close_record(); }, "missing prior close rejected");
    reject([](auto& msg) { msg.mutable_run()->mutable_prior_release()->set_release_record(0); }, "zero prior release rejected");
    reject([](auto& msg) { msg.mutable_run()->mutable_prior_release()->set_occupancy_generation(33); },
           "predecessor cannot reuse the current occupancy generation");
    reject([](auto& msg) { msg.mutable_run()->mutable_prior_release()->set_character_id(1); },
           "prior release for another character rejected");
    if (!later)
        return;
    auto next = battle::BattleRoom::createIsolated(sender, later->create, later->run, kRuntime,
                                                   std::make_shared<TestAuthority>(later->run));
    expect(next != nullptr, "admission with prior release creates an isolated room");
    if (!next)
        return;
    next->tick(battle::kReadyTimeoutSeconds);
    const auto aborted = encodeOriginals(*next->phaseOneOriginals());
    expect(aborted && aborted->run().SerializeAsString() == wire.run().SerializeAsString() &&
               aborted->terminal().has_aborted() && aborted->terminal().has_decision_frame() &&
               aborted->terminal().decision_frame() == 0 && !aborted->has_zero() && !aborted->has_seal() &&
               !aborted->has_wrap_up(), "startup abort exports explicit frame zero and retains prior release without Z");
}

void testIsolatedCreate()
{
    FakeSender sender;
    const auto request = soloRequest();
    const auto opening = openingFor(request);
    const auto create = [&](const auto& actual, const FrozenRun& credential, const Runtime& runtime) {
        return battle::BattleRoom::createIsolated(sender, actual, credential, runtime,
                                                std::make_shared<TestAuthority>(opening));
    };
    expect(!battle::BattleRoom::createIsolated(sender, request, opening, kRuntime, {}),
           "no independent authority means no isolated Create");
    const auto ordinary = battle::BattleRoom::create(sender, *battle::battleRoomConfigFromRequest(request, 60.0f));
    expect(ordinary && !ordinary->phaseOneOriginals(), "ordinary solo Create cannot enable original production");
    auto changed = request;
    changed.set_random_seed(0);
    expect(!create(changed, opening, kRuntime), "isolated Create never normalizes an absent seed");
    changed = request;
    changed.mutable_players(0)->set_character_id(9001);
    expect(!create(changed, opening, kRuntime), "character mismatch rejects the actual Create");
    changed = request;
    changed.mutable_players(0)->mutable_appearance()->set_name("Changed");
    expect(!create(changed, opening, kRuntime), "even presentation fields are part of the frozen original spec");
    changed = request;
    changed.mutable_players(0)->clear_profession_skill_authorization();
    expect(!create(changed, opening, kRuntime), "missing presence does not equal a confirmed empty authorization");
    changed = request;
    *changed.add_players() = request.players(0);
    expect(!create(changed, opening, kRuntime), "extra player cannot enter the isolated solo room");
    auto runtime = kRuntime;
    ++runtime.battleInstance;
    expect(!create(request, opening, runtime), "wrong local Battle instance rejects Create");
    runtime = kRuntime;
    ++runtime.inputsDigest[0];
    expect(!create(request, opening, runtime), "different runtime inputs reject Create");
    runtime = kRuntime;
    ++runtime.release.version;
    expect(!create(request, opening, runtime), "wrong release rejects Create");
    runtime = kRuntime;
    ++runtime.configuredStage;
    expect(!create(request, opening, runtime), "target must agree with the actual packed stage");
    auto changedOpening = opening;
    ++changedOpening.binding.runGeneration;
    expect(!create(request, changedOpening, kRuntime), "matching Create cannot reuse another run generation");
    changedOpening = opening;
    changedOpening.history = PriorRelease{opening.binding.key, opening.seat.characterId, kRuntime.release, 5, 6, 7};
    expect(!battle::BattleRoom::createIsolated(sender, request, changedOpening, kRuntime,
                                               std::make_shared<TestAuthority>(changedOpening)),
           "a run cannot be its own predecessor");
    expect(sender.starts.empty() && sender.results.empty(), "denied Create publishes no legacy start or result");
}

// 只脚本化命令完成顺序，不实现数据库、耐久证明、重送或收件。
class ScriptPending final : public PendingResult
{
public:
    explicit ScriptPending(std::optional<StoreReply>& reply) : m_reply(reply) {}
    std::optional<StoreReply> poll() override { return std::exchange(m_reply, std::nullopt); }
private:
    std::optional<StoreReply>& m_reply;
};

class ScriptStore final : public ResultStorePort
{
public:
    std::unique_ptr<PendingResult> retain(OriginalKey key, PB::BattleInternal::PhaseOneOriginals prefix) override
    {
        writes.push_back(key);
        bodies.push_back(std::move(prefix));
        return std::make_unique<ScriptPending>(reply);
    }
    std::unique_ptr<PendingResult> battleRead(OriginalKey key) override
    {
        reads.push_back(key);
        return std::make_unique<ScriptPending>(reply);
    }
    StoreReply readback() const
    {
        const auto& body = bodies.back();
        PB::BattleInternal::PhaseOneOriginals projection;
        *projection.mutable_run() = body.run();
        std::uint64_t record = 81;
        switch (reads.back().fact)
        {
        case Fact::Terminal: *projection.mutable_terminal() = body.terminal(); break;
        case Fact::Seal:
            *projection.mutable_seal() = body.seal();
            record = body.seal().authority_record();
            break;
        case Fact::Wrap:
            *projection.mutable_wrap_up() = body.wrap_up();
            record = body.wrap_up().authority_record();
            break;
        }
        const auto row = 80 + static_cast<int>(reads.back().fact);
        return {reads.back(), ReadOriginal{record, row, row + 100, body, projection.SerializeAsString()}};
    }
    std::vector<OriginalKey> writes, reads;
    std::vector<PB::BattleInternal::PhaseOneOriginals> bodies;
    std::optional<StoreReply> reply;
};

void testControlledDelivery(const std::string& bytes, const FrozenRun& run)
{
    using battle::CreateRoomResult;
    using battle::PartyMemberRemovalCode;
    FakeSender sender;
    const auto authority = std::make_shared<TestAuthority>(run);
    authority->reviewZero = auditedFixture;
    const auto store = std::make_shared<ScriptStore>();
    const auto create = [&](battle::BattleRoomManager& target) {
        return target.createIsolated(sender, bytes, kRuntime, authority, store);
    };
    battle::BattleRoomManager full(0, 1), noSession(1, 0), manager;
    expect(create(full) == CreateRoomResult::RoomLimit && create(noSession) == CreateRoomResult::SessionLimit &&
               manager.createIsolated(sender, bytes, kRuntime, authority, {}) == CreateRoomResult::Rejected &&
               create(manager) == CreateRoomResult::Ok && create(manager) == CreateRoomResult::DuplicateBattle,
           "capacity and port checks precede exclusive consumption; duplicate rooms cannot replace the producer");
    const auto key = run.binding.key;
    auto* room = manager.findRoom(key.battleId);
    expect(room && manager.findRoomBySession(1001) == room && !room->phaseOneOriginals(),
           "controlled room routes the original session without lending unproven originals");
    if (!room || !reachCopy101FinalRoom(*room, sender))
        return;
    inflictLethalHitsOnEnemies(const_cast<mugen::sim::World&>(room->authority().world()));
    for (int i = 0; i < 900 && store->writes.empty(); ++i)
        manager.tickAll(0.1f);
    const auto remove = [&](auto intent) {
        return manager.removePartyMember(key.battleId, key.partyDungeonId, run.seat.playerId, 1001, intent);
    };
    const OriginalKey terminal{key, run.binding.runGeneration, Fact::Terminal};
    const OriginalKey seal{key, run.binding.runGeneration, Fact::Seal};
    const OriginalKey wrap{key, run.binding.runGeneration, Fact::Wrap};
    const auto step = [&] { manager.tickAll(0.1f); };
    step();
    expect(store->writes == std::vector{terminal} && store->reads.empty() &&
               store->bodies.front().terminal().has_victory() && !store->bodies.front().has_zero() &&
               !store->bodies.front().has_seal() && !store->bodies.front().has_wrap_up() &&
               !room->partyVictoryEvidence() && remove(kWithdraw) == PartyMemberRemovalCode::CommandRejected &&
               remove(kReturn) == PartyMemberRemovalCode::CommandRejected,
           "one pending terminal cannot publish victory through queries or departure replies");
    if (store->writes.empty())
        return;
    const auto lock = store->bodies.front().terminal().decision_frame();
    const auto priorBatches = sender.frames.size();
    PB::Battle::BattleResyncReq resync;
    resync.set_battle_id(key.battleId);
    room->handleResync(1001, resync);
    expect(sender.snapshots.empty() && priorBatches && sender.frames.back().server_frame() < lock &&
               std::ranges::none_of(sender.frames, [](const auto& p) { return p.has_victory_window(); }),
           "pending terminal withholds the full final batch and snapshot");
    const auto finishAndDispatch = [&](StoreReply reply) {
        store->reply = std::move(reply);
        step();
        step();
    };
    finishAndDispatch({terminal, StoreError::Unknown});
    finishAndDispatch({terminal, StoreError::NotReady});
    finishAndDispatch({terminal, StoreError::Unproven});
    expect(store->reads == std::vector{terminal, terminal, terminal} && store->writes.size() == 1,
           "uncertain commit, missing row and unproven read only query the original key");
    finishAndDispatch({terminal, AbsentWithLiveGrant{}});
    expect(store->writes == std::vector{terminal, terminal} &&
               store->bodies.front().SerializeAsString() == store->bodies.back().SerializeAsString(),
           "only explicit noncommit with current permission retries the identical terminal");
    finishAndDispatch({terminal, Retained{81}});
    expect(!room->partyVictoryEvidence() && store->reads.size() == 4 && store->reads.back() == terminal,
           "retain success alone cannot publish a result");
    if (store->reads.empty())
        return;
    finishAndDispatch(store->readback());
    const auto& sealed = store->bodies.back();
    expect(room->partyVictoryEvidence() && store->writes.back() == seal && sealed.has_zero() && sealed.has_seal() &&
               !sealed.has_wrap_up() && sealed.terminal().SerializeAsString() == store->bodies.front().terminal().SerializeAsString() &&
               remove(kReturn) == PartyMemberRemovalCode::CommandRejected,
           "verified terminal publishes only victory; local seal cannot authorize return");
    finishAndDispatch({seal, StoreError::Unknown});
    room->handleResync(1001, resync);
    expect(sender.frames.size() == priorBatches && sender.snapshots.empty(),
           "terminal proof without seal still cannot expose the authoritative lock frame");
    finishAndDispatch(store->readback());
    manager.tickAll(65.0f);
    room->handleResync(1001, resync);
    expect(sender.frames.size() == priorBatches + 1 && sender.framesTo.back() == 1001 &&
               sender.frames.back().server_frame() == lock && sender.frames.back().server_time_ms() &&
               sender.frames.back().victory_window().lock_frame() == lock &&
               sender.frames.back().victory_window().remaining_ms() == 0 && !room->finished() &&
               sender.snapshots.size() == 1 && sender.snapshots.front().frame() == lock &&
               sender.snapshots.front().victory_window().SerializeAsString() ==
                   sender.frames.back().victory_window().SerializeAsString(),
           "verified seal publishes one zero-duration window and matching snapshot without automatic return");
    if (priorBatches && sender.frames.size() == priorBatches + 1)
    {
        auto through = sender.frames[priorBatches - 1].server_frame();
        for (const auto& frame : sender.frames.back().frames())
        {
            mugen::sim::FrameInput decoded;
            ++through;
            expect(frame.frame() == through && mugen::sim::net::decodeFrameInput(frame.input(), decoded) &&
                       decoded.frame == through, "deferred frames retain continuous, decodable original input");
        }
        expect(through == lock, "deferred batch ends exactly at the decision frame");
    }
    expect(remove(kReturn) == PartyMemberRemovalCode::Accepted && room->finished() && !manager.findRoomBySession(1001),
           "independent seal recovery permits return and creates the group wrap");
    expect(manager.cancelRoom(key.battleId) == battle::CancelRoomResult::NotWaitingReady,
           "manual return awaiting wrap is not an accepted cancellation");
    manager.tickAll(battle::kEndDestroySeconds + 1);
    manager.collectGarbage();
    expect(manager.findRoom(key.battleId) && store->writes.back() == wrap && store->bodies.back().has_wrap_up() &&
               store->bodies.back().has_zero() && store->bodies.back().has_seal() && sender.ends.empty() && sender.results.empty(),
           "unproven wrap survives GC without legacy end or result delivery");
    finishAndDispatch({wrap, Retained{55}});
    expect(sender.results.empty(), "wrap submission is not lifecycle authorization");
    finishAndDispatch(store->readback());
    expect(sender.results.size() == 1 && sender.results.front().battle_id() == key.battleId &&
               sender.results.front().party_dungeon_id() == key.partyDungeonId && sender.results.front().end_frame() == lock &&
               sender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_VICTORY && sender.ends.empty(),
           "verified wrap notifies Game once without sending an end to the returned seat");
    expect(manager.cancelRoom(key.battleId) == battle::CancelRoomResult::NotWaitingReady,
           "completed victory cannot replay a cancellation");
    manager.collectGarbage();
    expect(!manager.findRoom(key.battleId) && store->reads.back() == wrap && store->writes.size() == 4,
           "after verified outbox retention GC needs no Game receipt and does not own redelivery");
}

void testControlledLifecycle(const std::string& bytes, const FrozenRun& run)
{
    enum class Case { Failure, Timeout, Offline, EmptyLock, LostAfterLock, MissingWrap, MissingZero };
    for (const auto scenario : {Case::Failure, Case::Timeout, Case::Offline, Case::EmptyLock, Case::LostAfterLock,
                                Case::MissingWrap, Case::MissingZero})
    {
        FakeSender sender;
        battle::BattleRoomManager manager;
        auto store = std::make_shared<ScriptStore>();
        auto authority = std::make_shared<TestAuthority>(run);
        if (scenario != Case::MissingZero)
            authority->reviewZero = auditedFixture;
        authority->wrongWrap = scenario == Case::MissingWrap;
        const auto key = run.binding.key;
        expect(manager.createIsolated(sender, bytes, kRuntime, authority, store) == battle::CreateRoomResult::Ok,
               "controlled lifecycle fixture admitted");
        auto* room = manager.findRoom(key.battleId);
        if (!room)
            continue;
        const bool victory = scenario == Case::EmptyLock || scenario == Case::LostAfterLock || scenario == Case::MissingZero;
        const bool timeout = scenario == Case::Timeout;
        if (victory)
        {
            if (!reachCopy101FinalRoom(*room, sender))
                continue;
            // 边界夹具：在真实终房安排已成立的锁胜，下一确认帧仍须先执行移除再采样。
            auto& world = const_cast<mugen::sim::World&>(room->authority().world());
            world.ecs().singleton<mugen::sim::RoomState>().victory = true;
            if (scenario == Case::EmptyLock)
                manager.setSessionOnline(1001, false);
        }
        else if (!timeout)
        {
            startParty(*room);
            queueRoomState(*room, mugen::RoomState::FightFailure, mugen::EnumRoomType::Normal);
        }
        const auto before = sender.frames.size();
        manager.tickAll(timeout ? battle::kReadyTimeoutSeconds + 1 : 0.2f);
        if (scenario == Case::Offline || scenario == Case::LostAfterLock)
            manager.setSessionOnline(1001, false);
        const auto frame = room->authority().currentFrame();
        expect(manager.cancelRoom(key.battleId) == battle::CancelRoomResult::NotWaitingReady,
               "neither ready timeout nor a running or normally ended battle is a cancelled opening");
        expect(room->finished() == (scenario != Case::MissingZero) && store->writes.size() == 1 && sender.frames.size() == before && sender.ends.empty() &&
                   sender.results.empty(), "stopped room holds back every terminal channel");
        if (store->writes.empty())
            continue;
        const auto& terminal = store->bodies.front().terminal();
        if (victory)
            expect(terminal.has_victory() && terminal.victory().seats_size() == 1 &&
                       terminal.victory().seats(0).present_at_lock() == (scenario != Case::EmptyLock),
                   "removal on lock and disconnect after lock preserve distinct original eligibility");
        if (scenario == Case::Offline)
            expect(manager.createRoom(sender, makePartyDungeonConfig(178, 1)) == battle::CreateRoomResult::Ok,
                   "offline original route can be reused while proof is pending");
        const auto step = [&] { manager.tickAll(0.01f); };
        for (const auto fact : {Fact::Terminal, Fact::Seal, Fact::Wrap})
        {
            if ((scenario == Case::MissingWrap && fact == Fact::Wrap) || (scenario == Case::MissingZero && fact == Fact::Seal))
                break;
            const OriginalKey expected{key, run.binding.runGeneration, fact};
            expect(store->writes.back() == expected, "retention follows the complete original prefix order");
            if (store->writes.back() != expected)
                break;
            store->reply = StoreReply{expected, StoreError::Unknown};
            step();
            step();
            expect(!store->reads.empty() && store->reads.back() == expected && sender.ends.empty() &&
                       sender.results.empty() && sender.frames.size() == before,
                   "no legacy lifecycle event while original readback is outstanding");
            if (store->reads.empty())
                break;
            store->reply = store->readback();
            step();
            step();
        }
        step();
        if (scenario == Case::MissingZero)
        {
            PB::Battle::BattleResyncReq sync;
            sync.set_battle_id(key.battleId);
            room->handleResync(1001, sync);
            manager.tickAll(65.0f);
            expect(!room->finished() && sender.snapshots.empty() && sender.frames.size() == before &&
                       manager.removePartyMember(key.battleId, key.partyDungeonId, run.seat.playerId, 1001, kReturn) ==
                           battle::PartyMemberRemovalCode::CommandRejected,
                   "missing Z blocks the lock batch, snapshot and manual return even after terminal proof");
            manager.setSessionOnline(1001, false);
            step();
            expect(room->finished() && store->writes.size() == 1 && sender.results.empty() && sender.ends.empty(),
                   "disconnect cannot repair missing Z or grant a lifecycle notification");
            continue;
        }
        if (scenario == Case::MissingWrap)
        {
            expect(store->writes.size() == 2 && sender.ends.empty() && sender.results.empty() && sender.frames.empty(),
                   "invalid wrap cannot be replaced by a legacy cleanup message");
            continue;
        }
        const auto expected = victory ? PB::BattleInternal::PVE_RESULT_VICTORY :
                              timeout ? PB::BattleInternal::PVE_RESULT_ABORTED : PB::BattleInternal::PVE_RESULT_FAILURE;
        expect(sender.results.size() == 1 && sender.results.front().pve_result() == expected &&
                   sender.results.front().battle_id() == key.battleId && sender.results.front().party_dungeon_id() == key.partyDungeonId &&
                   sender.results.front().end_frame() == frame, "only the original Game lifecycle is notified once after wrap");
        if (scenario == Case::Failure || timeout)
            expect(sender.ends.size() == 1 && sender.ends.front().end_frame() == frame &&
                       sender.endsAfterFrames.front() == sender.frames.size() && !manager.findRoomBySession(1001) &&
                       (timeout ? sender.frames.empty() : sender.frames.size() == 1 && sender.frames.back().server_frame() == frame),
                   "online failure or startup abort sends final frames before one client end and releases the route");
        else
            expect(sender.ends.empty() && sender.frames.size() == before,
                   "departed sessions receive neither a stale window nor a late client end");
        if (scenario == Case::Offline)
            expect(manager.findRoomBySession(1001) && manager.findRoomBySession(1001) == manager.findRoom(178),
                   "late completion never releases the new room's route");
    }
}

void testControlledCancelRetry(const std::string& bytes, const FrozenRun& run)
{
    using battle::CancelRoomResult;
    using battle::CreateRoomResult;
    FakeSender sender;
    battle::BattleRoomManager manager(2, 1);
    auto store = std::make_shared<ScriptStore>();
    auto authority = std::make_shared<TestAuthority>(run);
    authority->reviewZero = auditedFixture;
    const auto id = run.binding.key.battleId;
    expect(manager.createIsolated(sender, bytes, kRuntime, authority, store) == CreateRoomResult::Ok,
           "controlled cancel retry fixture admitted");
    auto* original = manager.findRoom(id);
    if (!original)
        return;
    expect(manager.cancelRoom(id) == CancelRoomResult::Ok && original->finished() && !manager.activeSessionCount() &&
               manager.cancelRoom(id) == CancelRoomResult::Ok && store->writes.empty(),
           "lost first cancel reply is replayed without dispatching another abort");
    manager.tickAll(battle::kEndDestroySeconds + 1);
    manager.collectGarbage();
    const OriginalKey terminal{run.binding.key, run.binding.runGeneration, Fact::Terminal};
    expect(manager.findRoom(id) == original && store->writes == std::vector{terminal} &&
               manager.createRoom(sender, makePartyDungeonConfig(id, 1)) == CreateRoomResult::DuplicateBattle,
           "cancel success does not reclaim the pending producer or free its battle id");
    const auto next = makePartyDungeonConfig(178, 1);
    expect(manager.createRoom(sender, next) == CreateRoomResult::Ok && manager.findRoomBySession(1001) &&
               manager.findRoomBySession(1001) == manager.findRoom(next.battleId),
           "cancel releases session capacity independently of original evidence retention");
    const auto replay = [&] {
        expect(manager.cancelRoom(id) == CancelRoomResult::Ok && manager.findRoom(id) == original &&
                   manager.findRoomBySession(1001) == manager.findRoom(next.battleId) && manager.activeSessionCount() == 1 &&
                   authority->reviews == 1 && authority->wraps == 1 && sender.ends.empty() && sender.results.empty(),
               "cancel retries preserve the new route and never repeat review, wrap or lifecycle delivery");
    };
    const auto complete = [&](StoreReply reply) {
        store->reply = std::move(reply);
        manager.tickAll(0.0f);
        replay();
        manager.tickAll(0.0f);
    };
    complete({terminal, StoreError::Unknown});
    complete({terminal, StoreError::NotReady});
    manager.collectGarbage();
    replay();
    expect(store->writes == std::vector{terminal} && store->reads == std::vector{terminal, terminal},
           "unknown retention only rereads the original key despite repeated cancel requests");
    complete({terminal, AbsentWithLiveGrant{}});
    expect(store->writes == std::vector{terminal, terminal} &&
               store->bodies.front().SerializeAsString() == store->bodies.back().SerializeAsString(),
           "authorized retry resends the exact same frame-zero abort");
    complete({terminal, Retained{81}});
    for (const auto fact : {Fact::Terminal, Fact::Seal, Fact::Wrap})
    {
        const OriginalKey expected{run.binding.key, run.binding.runGeneration, fact};
        if (fact != Fact::Terminal)
            complete({expected, StoreError::Unknown});
        expect(!store->reads.empty() && store->reads.back() == expected, "cancel retains each original prefix in order");
        if (store->reads.empty() || store->reads.back() != expected)
            return;
        complete(store->readback());
    }
    replay();
    manager.collectGarbage();
    expect(manager.cancelRoom(id) == CancelRoomResult::NoBattle && manager.findRoomBySession(1001) &&
               manager.findRoomBySession(1001) == manager.findRoom(next.battleId) && store->writes.size() == 4 &&
               store->reads.size() == 5 && sender.ends.empty() && sender.results.empty(),
           "after original GC Cancel returns missing without tombstones or effects on the next battle");
}

void testControlledAbort(const std::string& bytes, const FrozenRun& run)
{
    testControlledCancelRetry(bytes, run);
    const auto check = [&](auto change, bool valid) {
        FakeSender sender;
        battle::BattleRoomManager manager;
        auto store = std::make_shared<ScriptStore>();
        auto authority = std::make_shared<TestAuthority>(run);
        const auto id = run.binding.key.battleId;
        expect(manager.createIsolated(sender, bytes, kRuntime, authority, store) == battle::CreateRoomResult::Ok &&
                   manager.cancelRoom(id) == battle::CancelRoomResult::Ok && !manager.findRoomBySession(1001),
               "cancel releases the route but not the consumed opening");
        const auto step = [&] { manager.tickAll(battle::kEndDestroySeconds + 1); };
        step();
        expect(store->writes.size() == 1 && store->bodies.front().terminal().has_aborted() &&
                   store->bodies.front().terminal().has_decision_frame() && !store->bodies.front().terminal().decision_frame(),
               "cancel retains an explicit frame-zero abort");
        if (store->writes.empty())
            return;
        store->reply = StoreReply{store->writes.front(), Retained{81}};
        step();
        step();
        expect(store->reads == store->writes, "abort also requires independent original-key readback");
        if (store->reads.empty())
            return;
        auto reply = store->readback();
        change(reply);
        store->reply = std::move(reply);
        step();
        step();
        manager.collectGarbage();
        expect(manager.cancelRoom(id) == (valid ? battle::CancelRoomResult::NoBattle : battle::CancelRoomResult::Ok),
               "unproven or disputed cancellation retains its original reply without overriding the proof gate");
        expect((manager.findRoom(id) == nullptr) == valid && store->writes.size() == 1 && store->reads.size() == 1 &&
                   !authority->wraps && sender.results.empty() && sender.ends.empty(),
               "only a verified abort can be reclaimed; missing Z never produces a seal or wrap");
    };
    check([](StoreReply&) {}, true);
    check([](StoreReply& r) { ++r.key.run.partyDungeonId; }, false);
    check([](StoreReply& r) { ++r.key.generation; }, false);
    check([](StoreReply& r) { r.key.fact = Fact::Seal; }, false);
    check([](StoreReply& r) { std::get<ReadOriginal>(r.outcome).body.clear_terminal(); }, false);
    check([](StoreReply& r) { std::get<ReadOriginal>(r.outcome).outbox.clear(); }, false);
    check([](StoreReply& r) { ++std::get<ReadOriginal>(r.outcome).record; }, false);
    check([](StoreReply& r) { ++std::get<ReadOriginal>(r.outcome).rowId; }, false);
    check([](StoreReply& r) { std::get<ReadOriginal>(r.outcome).xid = 0; }, false);
    check([](StoreReply& r) { r.outcome = AbsentWithLiveGrant{}; }, false);
    for (auto error : {StoreError::Closed, StoreError::Conflict, StoreError::Denied, StoreError::Invalid})
        check([error](StoreReply& r) { r.outcome = error; }, false);
}

void testIsolatedVictory(bool completeAudit)
{
    FakeSender sender;
    auto request = soloRequest();
    const auto opening = openingFor(request);
    const auto authority = std::make_shared<TestAuthority>(opening);
    if (completeAudit)
        authority->reviewZero = auditedFixture;
    auto room = battle::BattleRoom::createIsolated(sender, request, opening, kRuntime, authority);
    expect(room && !battle::BattleRoom::createIsolated(sender, request, opening, kRuntime, authority),
           "one isolated admission consumes exactly one Create");
    if (!room)
        return;
    const auto originals = room->phaseOneOriginals();
    request.mutable_players(0)->set_character_id(999);
    if (!reachCopy101FinalRoom(*room, sender))
        return;
    expect(originals && originals->opening() == opening && !originals->terminal() && !originals->seal(),
           "normal-room victory cannot issue an isolated terminal or seal");
    auto& world = const_cast<mugen::sim::World&>(room->authority().world());
    inflictLethalHitsOnEnemies(world);
    for (int i = 0; i < 900 && !originals->terminal(); ++i)
        room->tick(0.1f);
    const auto frame = world.frame();
    const auto& terminal = originals->terminal();
    const auto* victory = terminal ? std::get_if<battle::PartyVictoryEvidence>(&terminal->outcome) : nullptr;
    expect(victory && terminal->run == opening && terminal->decisionFrame == frame && victory->lockFrame == frame &&
               victory->seats.size() == 1 && victory->seats.front().presentAtLock &&
               victory->seats.front().characterId == opening.seat.characterId && !room->finished() && sender.results.empty(),
           "real solo final boss produces the original at the decision frame before any end notification");
    const auto atLock = encodeOriginals(*originals);
    expect(atLock && atLock->terminal().has_victory() && atLock->terminal().has_decision_frame() &&
               atLock->terminal().decision_frame() == frame && atLock->terminal().victory().lock_frame() == frame &&
               atLock->terminal().victory().seats_size() == 1 && atLock->terminal().victory().seats(0).has_slot() &&
               atLock->terminal().victory().seats(0).has_present_at_lock() &&
               atLock->terminal().victory().seats(0).present_at_lock() && !atLock->has_wrap_up() &&
               atLock->has_zero() == completeAudit && atLock->has_seal() == completeAudit,
           "victory exports at the real decision frame independently of Z and wrap-up");
    if (!completeAudit)
    {
        expect(!originals->seal() && !originals->zeroProof() &&
                   room->removePartyMember(opening.binding.key.partyDungeonId, opening.seat.playerId, 1001, kReturn) ==
                       battle::PartyMemberRemovalCode::CommandRejected,
               "unverified zero leaves the original victory pending and cannot authorize return");
        room->tick(65.0f);
        room->setSessionOnline(1001, false);
        expect(room->finished() && sender.results.size() == 1 && originals->terminal() &&
                   std::holds_alternative<battle::PartyVictoryEvidence>(originals->terminal()->outcome) &&
                   !originals->seal() && !originals->wrapUp() && authority->reviews == 1 && authority->wraps == 0,
               "disconnect and legacy victory notification cannot fill missing Z evidence or wrap the group");
        return;
    }
    expect(originals->zeroProof() && originals->zeroProof()->reviewed.rooms == std::set<std::int32_t>{2010101, 2010102} &&
               originals->seal() && originals->seal()->seat == opening.seat && originals->seal()->frame == frame &&
               originals->seal()->finalEntry == 0 && !originals->wrapUp(),
           "the independent complete-path and pickup findings seal the original seat, not the group");
    room->tick(65.0f);
    expect(!room->finished() && world.frame() == frame && authority->reviews == 1,
           "sealed solo victory cannot simulate, redecide or auto-return on the legacy clock");
    const auto returnSeat = [&] {
        return room->removePartyMember(opening.binding.key.partyDungeonId, opening.seat.playerId, 1001, kReturn);
    };
    expect(returnSeat() == battle::PartyMemberRemovalCode::Accepted && returnSeat() == battle::PartyMemberRemovalCode::Accepted &&
               room->finished() && originals->wrapUp() && originals->wrapUp()->seal == *originals->seal() &&
               sender.results.size() == 1 && authority->wraps == 1 && authority->reviews == 1,
           "explicit return wraps once and preserves the original legacy notification");
    room.reset();
    expect(originals->terminal() && originals->wrapUp(), "the isolated consumer can retain immutable facts past room GC");
    const auto final = encodeOriginals(*originals);
    expect(final && final->has_wrap_up() && final->wrap_up().frame() == frame && final->zero().has_final_entry() &&
               final->zero().has_economic_generated() && final->zero().has_economic_in_flight() &&
               final->zero().final_entry() == 0 && final->seal().has_final_entry() && final->seal().final_entry() == 0 &&
               final->seal().authority_record() == final->zero().authority_record() &&
               final->zero().rooms_size() == 2 && final->zero().rooms(0) == 2010101 && final->zero().rooms(1) == 2010102,
           "independently audited fixture retains explicit zeros, sorted room coverage and wrap-up on wire");
}

void testIsolatedIncompleteEvidence()
{
    const auto request = soloRequest();
    const auto opening = openingFor(request);
    for (int fault = 0; fault < 9; ++fault)
    {
        FakeSender sender;
        auto authority = std::make_shared<TestAuthority>(opening);
        if (fault != 0)
            authority->reviewZero = [fault](const ZeroReview& review, const GoodsFindings& findings) {
                auto proof = auditedFixture(review, findings);
                if (fault == 1) proof.finalEntry.reset();
                if (fault == 2) proof.economicInFlight = 1;
                if (fault == 3) ++proof.reviewed.terminal.run.binding.runGeneration;
                if (fault == 4) ++proof.reviewed.terminal.run.seat.characterId;
                if (fault == 5) proof.verifiedLocalGoods.erase(proof.verifiedLocalGoods.begin());
                if (fault == 6) proof.economicGenerated = 1;
                if (fault == 8) proof.pickupAuditRecord = proof.generationAuditRecord;
                return proof;
            };
        authority->wrongWrap = fault == 7;
        auto room = battle::BattleRoom::createIsolated(sender, request, opening, kRuntime, authority);
        expect(room != nullptr, "isolated failure fixture admitted");
        if (!room)
            return;
        startParty(*room);
        queueRoomState(*room, mugen::RoomState::FightFailure, mugen::EnumRoomType::Normal);
        room->tick(0.2f);
        room->tick(0.2f);
        const auto facts = room->phaseOneOriginals();
        const auto encoded = encodeOriginals(*facts);
        expect(encoded && encoded->terminal().has_failure() && !encoded->has_wrap_up() &&
                   encoded->has_seal() == (fault == 7) && encoded->has_zero() == (fault == 7),
               "failed audits and mismatched group records stay absent from failure export");
        expect(room->finished() && facts->terminal() && std::holds_alternative<Failure>(facts->terminal()->outcome) &&
                   facts->terminal()->decisionFrame == 1 && !facts->wrapUp() && facts->seal().has_value() == (fault == 7) &&
                   authority->reviews == 1 && authority->wraps == (fault == 7 ? 1 : 0) && sender.results.size() == 1,
               "unverified zero or wrong wrap-up leaves failure intact and cannot close the group");
    }
    FakeSender sender;
    auto room = battle::BattleRoom::createIsolated(sender, request, opening, kRuntime,
                                                   std::make_shared<TestAuthority>(opening));
    if (!room)
        return;
    startParty(*room);
    prepareFinalBossVictory(*room);
    const auto before = room->authority().currentFrame();
    room->setSessionOnline(1001, false);
    room->tick(0.2f);
    const auto facts = room->phaseOneOriginals();
    expect(facts->terminal() && std::holds_alternative<Aborted>(facts->terminal()->outcome) &&
               facts->terminal()->decisionFrame == before + 1 && !facts->seal() && !facts->wrapUp() &&
               !room->partyVictoryEvidence() && sender.results.size() == 1,
           "last removal before pending victory aborts without inferring zero from disconnect or legacy result");
}
}  // namespace isolated

void testCopy101OfflineVictory()
{
    using namespace mugen::sim;
    PartyResultSender sender;
    auto& sent = sender.sent;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(129);
    PartyClock clock;
    const auto created = manager.createRoom(sender, config, std::ref(clock));
    expect(created == battle::CreateRoomResult::Ok, "party copy 101 creates for disconnect victory");
    auto* room = manager.findRoom(config.battleId);
    if (!room || !reachCopy101FinalRoom(*room, sent))
        return;
    auto& world = const_cast<World&>(room->authority().world());
    inflictLethalHitsOnEnemies(world);
    room->tick(0.033f);

    // 从合成伤害后的完整帧开始，只重放余员收到的确认输入，不将前段当作纯输入回放。
    mugen::ByteBuffer snapshot;
    world.serialize(snapshot);
    snapshot.resetPosition();
    World survivor;
    const bool restored = survivor.deserialize(snapshot) && survivor.hash() == world.hash();
    const auto& state = world.ecs().singleton<RoomState>();
    expect(restored && !state.victory && !room->finished(), "survivor restores the pre-victory combat snapshot");
    if (!restored)
        return;
    const auto removalFrame = world.frame() + 1;
    auto nextPush = sent.frames.size();
    manager.setSessionOnline(1001, false);
    manager.setSessionOnline(1001, false);
    bool matched = true;
    int removals = 0;
    bool waited = false;
    std::uint64_t lockFrame = 0;
    for (int i = 0; i < 900 && !room->finished(); ++i)
    {
        room->tick(0.033f);
        for (; nextPush < sent.frames.size(); ++nextPush)
        {
            matched &= sent.framesTo[nextPush] == 1002;
            for (const auto& encoded : sent.frames[nextPush].frames())
            {
                FrameInput input;
                if (!net::decodeFrameInput(encoded.input(), input) || input.frame != survivor.frame() + 1 ||
                    input.frame != encoded.frame())
                {
                    expect(false, "survivor receives contiguous decodable confirmations");
                    return;
                }
                for (const auto& command : input.systemCommands)
                    if (const auto* removal = std::get_if<RemoveParticipantCommand>(&command))
                    {
                        ++removals;
                        matched &= removal->slot == 0 && input.frame == removalFrame;
                    }
                survivor.tick(input);
                if (!lockFrame && view::isFinalVictoryLocked(survivor))
                    lockFrame = survivor.frame();
            }
            const auto& push = sent.frames[nextPush];
            matched &= lockFrame ? push.has_victory_window() && push.victory_window().lock_frame() == lockFrame &&
                                      push.victory_window().remaining_ms() == 60000 && push.server_frame() >= lockFrame
                                 : !push.has_victory_window();
        }
        matched &= survivor.frame() == world.frame() && survivor.hash() == world.hash();
        if (state.victory && state.autoPickRemainingMs >= mugen::Fixed{})
        {
            waited = true;
            matched &= !room->finished() && sent.results.empty() && sent.ends.empty();
        }
        if (waited && state.autoPickRemainingMs < mugen::Fixed{} && !mugen::sim::room::rules::hasPendingGoodsCollect(world))
            break;
    }
    expect(!room->finished() && sent.results.empty(), "captain disconnect and pickup completion do not end the stay");
    clock.now = 60000;
    room->tick(0.0f);
    const auto& players = world.ecs().singleton<PlayerSlots>().entities;
    expect(matched && lockFrame > removalFrame && removals == 1 && players.size() == 1 && players.contains(1),
           "survivor replays one captain removal, matches every hash and sees a window only from the actual lock");
    expect(waited && state.victory && state.autoPickRemainingMs < mugen::Fixed{} && room->finished(),
           "real final room settles the survivor victory at the shared deadline");
    expectPartySettlement(*room, sender, config, true, {1002});
    expect(sent.results.size() == 1 && sent.results.front().withdrawn_player_ids_size() == 0,
           "captain disconnect does not prove a voluntary withdrawal");
}

void testCopy101ExhaustedFailure()
{
    PartyResultSender sender;
    const auto config = makePartyDungeonConfig(130);
    auto room = battle::BattleRoom::create(sender, config);
    expect(room != nullptr, "party copy 101 creates for exhausted revive failure");
    if (!room || !reachCopy101FinalRoom(*room, sender.sent))
        return;
    const auto& world = room->authority().world();
    const auto limit = mugen::sim::room::rules::maxRevives(world);
    expect(limit == 3, "copy 101 provides three shared revives");
    for (int used = 0; used < limit; ++used)
    {
        wipeParty(*room);
        room->handleRevive(1002, makeRevive(config.battleId));
        room->tick(0.1f);
        expect(world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives == used + 1 &&
                   !world.ecs().singleton<mugen::sim::RoomState>().reviving && sender.sent.results.empty(),
               "each accepted final-room revive consumes one charge without settling");
    }
    inflictPartyWipe(*room);
    for (int i = 0; i < 600 && !room->finished(); ++i)
        room->tick(0.033f);
    const auto& state = world.ecs().singleton<mugen::sim::RoomState>();
    expect(state.failure && !state.reviving && !mugen::sim::room::rules::canRevive(world),
           "a further complete wipe after spending the shared budget fails the final room");
    expectPartySettlement(*room, sender, config, false, {1001, 1002});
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
            empty = empty && decoded && std::none_of(frame.systemCommands.begin(), frame.systemCommands.end(),
                [](const auto& command) { return std::holds_alternative<mugen::sim::ReviveCommand>(command); });
        }
    expect(!sender.frames.empty() && empty, message);
}

// 共享等待位由 HUD 与 Battle 共读；请求入队后，确认帧仍要按移除后的队伍和预算复核。
void testReviveAndRemovalInOneFrame()
{
    for (const bool exhaustBeforeCommit : {false, true})
    {
        FakeSender sender;
        const auto config = makePartyDungeonConfig(136, 2);
        auto room = battle::BattleRoom::create(sender, config);
        expect(room != nullptr, "same-frame removal and revive room creates");
        if (!room)
            return;
        startParty(*room);
        const auto& world = room->authority().world();
        expect(!mugen::sim::room::rules::isWaitingForRevive(world) &&
                   !mugen::sim::view::readBattleRoom(world, {}).reviving && mugen::sim::room::rules::canRevive(world),
               "an available budget does not imply a revive wait");
        wipeParty(*room);
        const auto before = world.hash();
        const auto frame = world.frame() + 1;
        room->handleRevive(1001, makeRevive(config.battleId));
        const auto& leaving = config.players[1];
        expect(room->removePartyMember(config.partyDungeonId, leaving.playerId, leaving.sessionId, kWithdraw) ==
                   battle::PartyMemberRemovalCode::Accepted,
               "Game removes the other member before the queued revive commits");
        expect(world.hash() == before && mugen::sim::room::rules::isWaitingForRevive(world) &&
                   mugen::sim::view::readBattleRoom(world, {}).reviving,
               "queued revive and removal do not commit before the next confirmed frame");
        auto& run = const_cast<mugen::sim::World&>(world).ecs().singleton<mugen::sim::CopyRunState>();
        if (exhaustBeforeCommit)
            run.usedRevives = mugen::sim::room::rules::maxRevives(world);
        const auto used = run.usedRevives;
        sender.frames.clear();
        sender.framesTo.clear();
        room->tick(0.034f);
        bool confirmed = false;
        for (const auto& push : sender.frames)
            for (const auto& encoded : push.frames())
            {
                mugen::sim::FrameInput input;
                if (!mugen::sim::net::decodeFrameInput(encoded.input(), input) || input.frame != frame ||
                    input.systemCommands.size() != 2)
                    continue;
                const auto* revive = std::get_if<mugen::sim::ReviveCommand>(&input.systemCommands[0]);
                const auto* removal = std::get_if<mugen::sim::RemoveParticipantCommand>(&input.systemCommands[1]);
                confirmed = revive && revive->slot == 0 && removal && removal->slot == 1;
            }
        const auto& slots = world.ecs().singleton<mugen::sim::PlayerSlots>().entities;
        expect(confirmed && slots.size() == 1 && slots.contains(0) && !room->finished() && sender.results.empty(),
               "the next confirmed frame carries both commands and keeps only the remaining member");
        expect(run.usedRevives == used + (exhaustBeforeCommit ? 0 : 1) &&
                   mugen::sim::room::rules::isWaitingForRevive(world) == exhaustBeforeCommit &&
                   mugen::sim::view::readBattleRoom(world, {}).reviving == exhaustBeforeCommit,
               "commit rechecks budget and HUD follows the remaining party's actual revive wait");
    }
}

void testReviveRequestBoundaries()
{
    PB::Battle::BattleReviveReq decoded;
    const auto request = makeRevive(120);
    expect(PB::Battle::BattleReviveReq::Id == 20018 && decoded.ParseFromString(request.SerializeAsString()) &&
               decoded.battle_id() == 120,
           "typed network revive request uses 20018 and round-trips battle id");

    FakeSender sender;
    const auto config = makePartyDungeonConfig(120);
    battle::BattleRoomManager manager;
    expect(manager.createRoom(sender, config) == battle::CreateRoomResult::Ok,
           "revive boundary room creates");
    auto* room = manager.findRoom(config.battleId);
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
    manager.setSessionOnline(1002, false);
    room->handleRevive(1002, request);
    expectNoReviveCommands(*room, sender,
        "unknown, wrong-battle and departed-member revive requests are ignored");
    expect(world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives == used &&
                world.ecs().singleton<mugen::sim::RoomState>().reviving &&
                world.ecs().singleton<mugen::sim::PlayerSlots>().entities.size() == 1,
            "removal keeps the active dead participant eligible for shared revive");

    room->handleRevive(1001, request);
    const auto activeReviveFrame = room->authority().currentFrame() + 1;
    sender.frames.clear();
    sender.framesTo.clear();
    room->tick(0.1f);
    bool activeReviveConfirmed = false;
    for (const auto& push : sender.frames)
        for (const auto& encoded : push.frames())
        {
            mugen::sim::FrameInput frame;
            if (!mugen::sim::net::decodeFrameInput(encoded.input(), frame) || frame.frame != activeReviveFrame)
                continue;
            activeReviveConfirmed = std::any_of(frame.systemCommands.begin(), frame.systemCommands.end(),
                [](const auto& command) {
                    const auto* revive = std::get_if<mugen::sim::ReviveCommand>(&command);
                    return revive && revive->slot == 0;
                });
        }
    expect(activeReviveConfirmed && world.ecs().singleton<mugen::sim::CopyRunState>().usedRevives == used + 1 &&
               !world.ecs().singleton<mugen::sim::RoomState>().reviving,
           "remaining active participant can revive after a departed seat is removed");

    // 现存成员可复活后，再次团灭时预算耗尽将拒绝复活；移除最后成员后仍会终止。
    wipeParty(*room);
    auto& mutableWorld = const_cast<mugen::sim::World&>(world);
    mutableWorld.ecs().singleton<mugen::sim::CopyRunState>().usedRevives =
        mugen::sim::room::rules::maxRevives(world);
    room->handleRevive(1001, request);
    expectNoReviveCommands(*room, sender, "exhausted shared revive budget rejects request");

    expectRemovePartyMember(manager, config, 0, battle::PartyMemberRemovalCode::Accepted,
                            "Game removes the final active member with the original identity");
    room->handleRevive(1001, request);
    const auto resultCount = sender.results.size();
    for (int tick = 0; tick < 20 && !room->finished(); ++tick)
        room->tick(0.034f);
    expect(room->finished() && sender.results.size() == resultCount + 1 &&
               sender.results.back().pve_result() == PB::BattleInternal::PVE_RESULT_ABORTED &&
               sender.results.back().players_size() == static_cast<int>(config.players.size()),
           "Game removal of the final active member aborts once with the original result roster");
    const auto endFrame = room->authority().currentFrame();
    room->tick(1.0f);
    expect(sender.results.size() == resultCount + 1 && room->authority().currentFrame() == endFrame,
           "all-gone abort is not advanced or reported twice");

    FakeSender duelSender;
    int samples = 0;
    auto duel = battle::BattleRoom::create(duelSender, makeDuelConfig(121), {}, [&]() -> std::optional<std::uint64_t> {
        ++samples;
        return std::nullopt;
    });
    startParty(*duel);
    duel->handleRevive(1002, makeRevive(121));
    expectNoReviveCommands(*duel, duelSender, "duel ignores PvE revive request");
    PB::Battle::BattleResyncReq resync;
    resync.set_battle_id(121);
    duel->handleResync(1001, resync);
    PB::Battle::BattleLeaveReq leave;
    leave.set_battle_id(121);
    duel->handleLeave(1001, leave);
    expect(samples == 0 && std::none_of(duelSender.frames.begin(), duelSender.frames.end(), [](const auto& push) {
               return push.has_victory_window();
           }) && duelSender.snapshots.size() == 1 && !duelSender.snapshots.front().has_victory_window() &&
               duelSender.results.size() == 1 && duelSender.results.front().withdrawn_player_ids_size() == 0 &&
               duelSender.results.front().reason() == static_cast<int>(battle::BattleEndReason::Surrender),
           "Duel uses no victory clock, window or withdrawal evidence and preserves surrender");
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
// 真实序列化边界：未知枚举也必须原样回显，不能被当作缺省的成功。
bool removalReply(battle::BattleRoomManager& manager, const battle::BattleRoomConfig& config, std::size_t seat,
                  PB::Types::PartyDepartureIntent intent, int expected, std::uint32_t service = battle::kServiceIdGame)
{
    const auto& player = config.players[seat];
    PB::BattleInternal::BattleRemovePartyMemberReq req;
    req.set_battle_id(config.battleId);
    req.set_party_dungeon_id(config.partyDungeonId);
    req.set_player_id(player.playerId);
    req.set_session_id(player.sessionId);
    req.set_intent(intent);
    PB::BattleInternal::BattleRemovePartyMemberReq decoded;
    if (!decoded.ParseFromString(req.SerializeAsString()))
        return false;
    const auto response = battle::BattleRoomManager::handlePartyRemoval(service, decoded,
        service == battle::kServiceIdGame ? &manager : nullptr);
    PB::BattleInternal::BattleRemovePartyMemberResp reply;
    return req.Id == 60007 && reply.Id == 60008 && reply.ParseFromString(response.SerializeAsString()) &&
           reply.code() == expected && reply.battle_id() == config.battleId &&
           reply.party_dungeon_id() == config.partyDungeonId && reply.player_id() == player.playerId &&
           reply.session_id() == player.sessionId && reply.intent() == intent;
}

// 胜前主动退出、断线和胜后个人返城互不代认；末席结果可以早于移除回执到达。
void testPartyDepartureIntentAndLastSeat()
{
    PartyClock clock;
    PartyResultSender sender;
    FakeSender nextSender;
    battle::BattleRoomManager manager;
    auto request = createRequest(makePartyDungeonConfig(160, 4));
    // 打乱建房原序，避免用列表位置误作模拟槽号。
    request.mutable_players()->SwapElements(0, 3);
    request.mutable_players()->SwapElements(1, 2);
    for (int i = 0; i < request.players_size(); ++i)
        request.mutable_players(i)->set_character_id(6000000100LL + i);
    const auto parsed = battle::battleRoomConfigFromRequest(request, battle::kDefaultReconnectGraceSeconds);
    expect(parsed.has_value(), "mixed departure room retains its original create specs");
    if (!parsed)
        return;
    expect(manager.createRoom(sender, *parsed, std::ref(clock)) == battle::CreateRoomResult::Ok,
           "mixed departure room creates");
    // 原有移除回执夹具按模拟槽位索引；证据断言仍按建房原序检查。
    auto config = *parsed;
    std::reverse(config.players.begin(), config.players.end());
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    expect(removalReply(manager, config, 0, kWithdraw, 5, battle::kServiceIdTown) &&
               removalReply(manager, config, 0, PB::Types::PARTY_DEPARTURE_INTENT_UNSPECIFIED, 2) &&
               removalReply(manager, config, 0, PB::Types::PARTY_DEPARTURE_INTENT_LEAVE_PARTY, 2) &&
               removalReply(manager, config, 0, static_cast<PB::Types::PartyDepartureIntent>(258), 2) &&
               removalReply(manager, config, 0, kReturn, 6) && manager.activeSessionCount() == 4,
           "60008 echoes all identifiers and raw intent for unauthorized, absent, ordinary, unknown and early returns");
    auto wrong = config;
    ++wrong.battleId;
    expect(removalReply(manager, wrong, 1, kWithdraw, 1), "missing room echoes the original removal request");
    wrong = config;
    ++wrong.partyDungeonId;
    expect(removalReply(manager, wrong, 1, kWithdraw, 2), "wrong run cannot release a route");
    wrong = config;
    wrong.players[1].sessionId = config.players[0].sessionId;
    expect(removalReply(manager, wrong, 1, kWithdraw, 2) && manager.activeSessionCount() == 4,
           "mixed original player and session are rejected before idempotency");
    startParty(*room);
    prepareFinalBossVictory(*room);
    expect(removalReply(manager, config, 2, kWithdraw, 0), "withdrawal is accepted while running before victory");
    manager.setSessionOnline(1004, false);
    expect(removalReply(manager, config, 0, kReturn, 6) && manager.activeSessionCount() == 2 &&
               !room->partyVictoryEvidence(),
           "queued final victory is not yet a return window");
    room->tick(0.033f);
    const auto& slots = room->authority().world().ecs().singleton<mugen::sim::PlayerSlots>().entities;
    expect(slots.size() == 2 && slots.contains(0) && slots.contains(1) &&
               mugen::sim::view::isFinalVictoryLocked(room->authority().world()),
           "withdrawal and disconnect commit on the actual victory frame before the window opens");
    const auto lock = room->authority().currentFrame();
    battle::PartyVictoryEvidence expectedEvidence{lock, {}};
    for (const auto& spec : request.players())
        expectedEvidence.seats.push_back({spec.player_id(), spec.character_id(), spec.slot(), spec.slot() < 2});
    expect(room->partyVictoryEvidence() == expectedEvidence,
           "first confirmed lock records every original spec in create order and excludes both same-frame removals");
    expect(removalReply(manager, config, 0, kWithdraw, 7) && removalReply(manager, config, 2, kWithdraw, 0) &&
               removalReply(manager, config, 2, kReturn, 8) && removalReply(manager, config, 3, kReturn, 8) &&
               removalReply(manager, config, 3, kWithdraw, 8) && manager.activeSessionCount() == 2,
           "lock rejects a late withdrawal but preserves prior withdrawal and disconnect identities");
    clock.now = 50000;
    expect(removalReply(manager, config, 0, kReturn, 0) && removalReply(manager, config, 0, kReturn, 0) &&
               removalReply(manager, config, 0, kWithdraw, 8) && !manager.findRoomBySession(1001) &&
               manager.findRoomBySession(1002) == room && sender.sent.results.empty(),
           "captain can return first without ending the run or dropping the remaining route");
    const auto pushIndex = sender.sent.frames.size();
    room->tick(0.033f);
    expect(sender.sent.frames.size() > pushIndex, "the remaining seat receives the next confirmation");
    if (sender.sent.frames.size() <= pushIndex)
        return;
    mugen::sim::FrameInput frame;
    const auto& last = sender.sent.frames.back();
    expect(sender.sent.frames.size() == pushIndex + 1 && sender.sent.framesTo.back() == 1002 &&
               last.frames_size() == 1 && last.victory_window().lock_frame() == lock &&
               last.victory_window().remaining_ms() == 10000 &&
               mugen::sim::net::decodeFrameInput(last.frames(0).input(), frame) && frame.frame == lock + 1 &&
               frame.systemCommands.size() == 1 &&
               std::holds_alternative<mugen::sim::RemoveParticipantCommand>(frame.systemCommands.front()) &&
               std::get<mugen::sim::RemoveParticipantCommand>(frame.systemCommands.front()).slot == 0,
           "non-final return commits exactly one removal at F+1 without changing the lock or deadline");

    const auto next = makePartyDungeonConfig(161);
    bool reentered = false;
    sender.onResult = [&] {
        if (reentered)
            return;
        reentered = true;
        expect(room->finished() && manager.activeSessionCount() == 0 && room->partyMemberDeparted(1002),
               "last return freezes its cause and releases all old routes before sending 60002");
        expect(manager.createRoom(nextSender, next) == battle::CreateRoomResult::Ok &&
                   removalReply(manager, config, 1, kReturn, 0) && removalReply(manager, config, 1, kWithdraw, 8),
               "result callback can start a new room and retry the original last return");
        room->tick(battle::kEndDestroySeconds + 1.0f);
        manager.collectGarbage();
        expect(manager.findRoom(config.battleId) == room, "reentrant GC cannot reclaim the delivering room");
    };
    const auto finalFrame = room->authority().currentFrame();
    expect(removalReply(manager, config, 1, kReturn, 0) && reentered && room->authority().currentFrame() == finalFrame,
           "last return settles synchronously on the last confirmed frame without a synthetic tick");
    expect(room->partyVictoryEvidence() == expectedEvidence,
           "personal qualification does not change after both eligible players return");
    expectPartySettlement(*room, sender, *parsed, true, {});
    PB::BattleInternal::BattleResultReq result;
    expect(sender.sent.results.size() == 1 && result.ParseFromString(sender.sent.results.front().SerializeAsString()) &&
               result.withdrawn_player_ids_size() == 1 && result.withdrawn_player_ids(0) == config.players[2].playerId,
           "60002 proves only the accepted pre-lock withdrawal, excluding disconnect and both returns");
    expect(removalReply(manager, config, 2, kWithdraw, 0) && removalReply(manager, wrong, 1, kReturn, 2),
           "ended room acknowledges only exact original identities and accepted causes");
    room->tick(battle::kEndDestroySeconds);
    manager.collectGarbage();
    auto* replacement = manager.findRoom(next.battleId);
    expect(replacement && manager.findRoomBySession(1001) == replacement && manager.findRoomBySession(1002) == replacement &&
               removalReply(manager, config, 1, kReturn, 1) && manager.activeSessionCount() == 2,
           "old response, retry and GC never overwrite reused session routes");
}

// 末席退队与待胜同帧仍是胜前中止；跨过胜利入口后相同操作不能补认。
void testPendingVictoryLastWithdrawal()
{
    PartyResultSender sender;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(164, 1);
    int samples = 0;
    expect(manager.createRoom(sender, config, [&]() -> std::optional<std::uint64_t> {
        ++samples;
        return 0;
    }) == battle::CreateRoomResult::Ok, "single seat pre-lock race creates");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    startParty(*room);
    prepareFinalBossVictory(*room);
    const auto before = room->authority().currentFrame();
    expect(removalReply(manager, config, 0, kReturn, 6) && removalReply(manager, config, 0, kWithdraw, 0) &&
               !room->finished() && sender.sent.results.empty(), "pre-lock last withdrawal must wait for its removal frame");
    manager.tickAll(1.0f);
    const auto& sent = sender.sent;
    expect(room->finished() && samples == 0 && !room->partyVictoryEvidence() &&
               room->authority().currentFrame() == before + 1 &&
               sent.ends.empty() && sent.results.size() == 1 && sent.results.front().end_frame() == before + 1 &&
               sent.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_ABORTED &&
               sent.results.front().withdrawn_player_ids_size() == 1 &&
               sent.results.front().withdrawn_player_ids(0) == config.players.front().playerId &&
               removalReply(manager, config, 0, kWithdraw, 0) && removalReply(manager, config, 0, kReturn, 8),
           "empty pre-lock roster aborts on F+1 without a victory clock and keeps only withdrawal evidence");
}

// 锁胜当帧已阵亡的队员仍占席；自动拾取越过阵亡的首槽，返城不改变其余人的截止点。
void testSpectatorAtVictoryEntry()
{
    using namespace mugen::sim;
    PartyClock clock;
    PartyResultSender sender;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(165);
    expect(manager.createRoom(sender, config, std::ref(clock)) == battle::CreateRoomResult::Ok,
           "entry spectator room creates");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    startParty(*room);
    advanceToProcess(*room);
    prepareFinalBossVictory(*room);
    auto& world = const_cast<World&>(room->authority().world());
    const auto dead = view::playerEntity(world, 0);
    const auto living = view::playerEntity(world, 1);
    lethalPartyHit(world, dead, dead);
    room->tick(0.033f);
    const auto lock = world.frame();
    const bool locked = view::isFinalVictoryLocked(world) && !view::isLivingPartyMember(world, dead) &&
                        view::isLivingPartyMember(world, living);
    expect(locked, "a living teammate locks victory while the dead captain remains a spectator");
    if (!locked)
        return;
    const auto evidence = room->partyVictoryEvidence();
    expect(evidence && evidence->lockFrame == lock && evidence->seats.size() == 2 &&
               evidence->seats[0].presentAtLock && evidence->seats[1].presentAtLock,
           "death does not remove the original seat from personal victory qualification");
    TransformComponent remote;
    remote.position = {mugen::Fixed::fromInt(1600), {}, mugen::Fixed::fromInt(100)};
    const auto id = mugen::conf::Config::instance().goodsDropId(mugen::conf::GoodsDropRole::HpPotion);
    const auto goods = mugen::sim::room::rules::spawnGoods(world, id, remote, false);
    world.ecs().get<MotionStateComponent>(goods).motionFile.clear();
    room->handleRevive(1001, makeRevive(config.battleId));
    const auto& state = world.ecs().singleton<RoomState>();
    for (int i = 0; i < 180 && !room->finished() && state.autoPickRemainingMs >= mugen::Fixed{}; ++i)
        room->tick(0.033f);
    const auto* collected = world.ecs().tryGet<GoodsStateComponent>(goods);
    expect(collected && collected->phase == GoodsPhase::Collect && collected->collector == living &&
               world.ecs().get<HealthComponent>(dead).dead && !state.reviving &&
               world.ecs().singleton<CopyRunState>().usedRevives == 0 && manager.activeSessionCount() == 2,
           "automatic collection skips the dead first slot without consuming revives or removing the spectator");
    // 自动回收已结束，两个接触点相隔足够远，只有存活者能物理拾取。
    auto contactDrop = [&](mugen::Entity player, int x) {
        TransformComponent at;
        at.position = {mugen::Fixed::fromInt(x), {}, mugen::Fixed::fromInt(130)};
        world.ecs().get<TransformComponent>(player).position = at.position;
        return mugen::sim::room::rules::spawnGoods(world, id, at, false);
    };
    const auto refused = contactDrop(dead, 950);
    const auto accepted = contactDrop(living, 500);
    room->tick(0.033f);
    const auto* unclaimed = world.ecs().tryGet<GoodsStateComponent>(refused);
    const auto* claimed = world.ecs().tryGet<GoodsStateComponent>(accepted);
    expect(unclaimed && claimed && unclaimed->phase == GoodsPhase::Idle && claimed->phase == GoodsPhase::Collect &&
               claimed->collector == living && !room->finished(),
           "post-timer physical pickup stays available only to a living hero");
    clock.now = 59999;
    expect(removalReply(manager, config, 0, kReturn, 0) && removalReply(manager, config, 0, kReturn, 0) &&
               !manager.findRoomBySession(1001) && manager.findRoomBySession(1002) == room,
           "spectator may return voluntarily before the living participant");
    room->tick(0.033f);
    expect(!room->finished() && !sender.sent.frames.empty() && sender.sent.framesTo.back() == 1002 &&
               sender.sent.frames.back().victory_window().lock_frame() == lock &&
               sender.sent.frames.back().victory_window().remaining_ms() == 1 &&
               !world.ecs().singleton<PlayerSlots>().entities.contains(0),
           "spectator return is removed at the next confirmation without extending the deadline");
    clock.now = 60000;
    manager.tickAll(0.0f);
    expectPartySettlement(*room, sender, config, true, {1002});
    expect(sender.sent.results.size() == 1 && sender.sent.results.front().withdrawn_player_ids_size() == 0,
           "spectator return provides no withdrawal evidence");
}

// 留场中死亡只撤销操作权限；阵亡者仍可同步、占席、主动返城或断线。
void testVictorySpectatorAndSnapshot()
{
    using namespace mugen::sim;
    PartyClock clock;
    PartyResultSender sender;
    auto& sent = sender.sent;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(162);
    expect(manager.createRoom(sender, config, std::ref(clock)) == battle::CreateRoomResult::Ok,
           "spectator room creates");
    auto* room = manager.findRoom(config.battleId);
    if (!room)
        return;
    startParty(*room);
    advanceToProcess(*room);
    PB::Battle::BattleResyncReq resync;
    resync.set_battle_id(config.battleId);
    room->handleResync(1001, resync);
    expect(sent.snapshots.size() == 1 && !sent.snapshots.front().has_victory_window(),
           "pre-lock snapshot carries no victory marker");
    prepareFinalBossVictory(*room);
    auto& world = const_cast<World&>(room->authority().world());
    const auto lock = world.frame() + 1;
    room->tick(0.033f);
    expect(world.frame() == lock && lock > 0 && view::isFinalVictoryLocked(world),
           "controlled final victory enters on the first confirmed frame after the queue");
    PB::Battle::BattleLeaveReq leave;
    leave.set_battle_id(config.battleId);
    room->handleLeave(1001, leave);
    expect(!room->finished() && !room->partyMemberDeparted(1001) && manager.activeSessionCount() == 2,
           "direct client leave cannot bypass the authenticated return after victory");
    const float before = partyHeroX(*room, 0);
    room->submitInput(1001, makePartyRunInput(*room, 0, static_cast<std::uint32_t>(lock + 1)));
    for (int i = 0; i < 15; ++i)
        room->tick(0.033f);
    expect(partyHeroX(*room, 0) != before && !room->finished(), "living player movement continues during the stay");
    const auto dead = view::playerEntity(world, 1);
    const auto deathFrame = static_cast<std::uint32_t>(world.frame() + 1);
    auto stale = partyMove(*room, 1, deathFrame + 1, DirectionKey::Right);
    PlayerInput attack;
    attack.slot = 1;
    attack.direction = InputDirection::Right;
    attack.pressed = attack.held = InputKey::Attack;
    stale.mutable_inputs(0)->set_input(net::encodePlayerInput(attack));
    room->submitInput(1002, stale);
    lethalPartyHit(world, dead, dead);
    room->tick(0.033f);
    clock.now = 25000;
    room->submitInput(1002, partyMove(*room, 1, deathFrame + 2, DirectionKey::Right));
    room->handleRevive(1002, makeRevive(config.battleId));
    const auto begin = sent.frames.size();
    room->tick(0.066f);
    bool idle = true;
    int confirmed = 0;
    for (std::size_t i = begin; i < sent.frames.size(); ++i)
    {
        const auto& push = sent.frames[i];
        idle &= push.has_victory_window() && push.victory_window().lock_frame() == lock &&
                push.server_frame() >= lock && push.victory_window().remaining_ms() == 35000;
        for (const auto& encoded : push.frames())
        {
            FrameInput input;
            idle &= net::decodeFrameInput(encoded.input(), input) && input.systemCommands.empty() &&
                    input.players.size() == 2 && input.players[1].direction == InputDirection::Neutral &&
                    input.players[1].held == InputKey::None && input.players[1].pressed == InputKey::None &&
                    input.players[1].lateSteps.empty();
            ++confirmed;
        }
    }
    const auto facts = view::readBattleRoom(world, dead);
    expect(confirmed == 4 && idle && !view::isLivingPartyMember(world, dead) && facts.finalVictoryLocked &&
               !facts.reviving && facts.usedRevives == 0 && manager.activeSessionCount() == 2,
           "death clears future and new movement, rejects revive, and keeps the spectator on the confirmed stream");
    clock.now = 59999;
    room->handleResync(1002, resync);
    expect(sent.snapshots.size() == 2 && sent.snapshotTo.back() == 1002,
           "dead participant remains eligible for an authoritative snapshot");
    if (sent.snapshots.size() != 2)
        return;
    PB::Battle::BattleSnapshotPush snapshot;
    expect(snapshot.ParseFromString(sent.snapshots.back().SerializeAsString()) && snapshot.Id == 20015 &&
               snapshot.frame() == world.frame() && snapshot.has_victory_window() &&
               snapshot.victory_window().lock_frame() == lock && lock <= snapshot.frame() &&
               snapshot.victory_window().remaining_ms() == 1, "snapshot preserves the original lock and remaining millisecond");
    mugen::ByteBuffer bytes(reinterpret_cast<const std::uint8_t*>(snapshot.world().data()),
                            static_cast<std::uint32_t>(snapshot.world().size()));
    World restored;
    const bool loaded = restored.deserialize(bytes) && restored.hash() == world.hash() && view::isFinalVictoryLocked(restored);
    expect(loaded, "locked snapshot restores the same sim without storing an external deadline");
    expect(removalReply(manager, config, 0, kReturn, 0), "the last living party member can return before a spectator");
    room->tick(0.033f);
    PB::Battle::BattleFramesPush push;
    FrameInput frame;
    expect(loaded && !sent.frames.empty() && push.ParseFromString(sent.frames.back().SerializeAsString()) && push.Id == 20013 &&
               push.frames_size() == 1 && push.frames(0).frame() == snapshot.frame() + 1 &&
               push.server_frame() == world.frame() && push.victory_window().lock_frame() == lock &&
               push.victory_window().remaining_ms() == 1 && net::decodeFrameInput(push.frames(0).input(), frame) &&
               restored.tick(frame) && restored.hash() == world.hash() && !room->finished() && sent.results.empty() &&
               world.ecs().singleton<PlayerSlots>().entities.size() == 1 && manager.findRoomBySession(1002) == room,
           "spectator alone replays the next confirmed removal with the same lock, hash and deadline");
    const auto last = world.frame();
    const auto evidence = room->partyVictoryEvidence();
    manager.setSessionOnline(1002, false);
    expect(room->finished() && world.frame() == last && removalReply(manager, config, 1, kReturn, 8) &&
               !manager.findRoomBySession(1002), "last spectator disconnect settles immediately and cannot impersonate return");
    expect(evidence && evidence->lockFrame == lock && evidence->seats.size() == 2 &&
               evidence->seats[0].presentAtLock && evidence->seats[1].presentAtLock &&
               room->partyVictoryEvidence() == evidence,
           "post-lock return and disconnect do not revoke personal qualification");
    expectPartySettlement(*room, sender, config, true, {});
    expect(sent.results.size() == 1 && sent.results.front().withdrawn_player_ids_size() == 0,
           "no withdrawal evidence for captain return and spectator disconnect");
}

// 追帧开始前到期，回调内重新占用相同会话，旧批次和旧重试均不得推进或清理新房。
void testExpiredVictoryRouteReuse()
{
    for (const bool createFirst : {false, true})
    {
        PartyClock clock;
        clock.now = 123456;
        PartyResultSender sender;
        FakeSender nextSender;
        battle::BattleRoomManager manager(2, 2);
        const auto config = makePartyDungeonConfig(166);
        const auto next = makePartyDungeonConfig(167);
        expect(manager.createRoom(sender, config, std::ref(clock)) == battle::CreateRoomResult::Ok,
               "deadline route fixture creates");
        auto* room = manager.findRoom(config.battleId);
        if (!room)
            return;
        startParty(*room);
        prepareFinalBossVictory(*room);
        room->tick(0.033f);
        const auto lock = room->authority().currentFrame();
        clock.now = 183455;
        expect(manager.createRoom(nextSender, next) == battle::CreateRoomResult::SessionLimit &&
                   manager.findRoomBySession(1001) == room && !room->finished(),
               "the same sessions still occupy capacity at elapsed 59999 from a nonzero origin");
        clock.now = 183456;
        auto createNext = [&] {
            expect(manager.createRoom(nextSender, next) == battle::CreateRoomResult::Ok,
                   "deadline releases both session routes before the next reservation");
        };
        if (createFirst)
            createNext();
        else
        {
            sender.onResult = [&] {
                createNext();
                manager.tickAll(battle::kReadyTimeoutSeconds + 1.0f);
                manager.collectGarbage();
            };
            manager.tickAll(battle::kReadyTimeoutSeconds + 1.0f);
        }
        auto* replacement = manager.findRoom(next.battleId);
        expect(room->authority().currentFrame() == lock && replacement && replacement->waitingReady() &&
                   manager.findRoomBySession(1001) == replacement && manager.findRoomBySession(1002) == replacement &&
                   removalReply(manager, config, 0, kReturn, 3) && manager.activeSessionCount() == 2 &&
                   nextSender.starts.empty() && nextSender.results.empty(),
               "expired room neither catches up nor ages the replacement or releases its routes on a late request");
        expectPartySettlement(*room, sender, config, true, {1001, 1002});
    }
}

void testVictoryDeadlinePriority()
{
    enum class Boundary { LockFailure, LaterFailure, Regression, CatchUp, LateReturn, LateSnapshot,
                          DuringSnapshot, DuringBroadcast, AfterBroadcast };
    for (const auto which : {Boundary::LockFailure, Boundary::LaterFailure, Boundary::Regression, Boundary::CatchUp,
                             Boundary::LateReturn, Boundary::LateSnapshot, Boundary::DuringSnapshot,
                             Boundary::DuringBroadcast, Boundary::AfterBroadcast})
    {
        PartyResultSender sender;
        auto& sent = sender.sent;
        battle::BattleRoomManager manager;
        const auto config = makePartyDungeonConfig(163);
        PartyClock clock;
        if (which == Boundary::Regression)
            clock.now = 10;
        int samples = 0;
        int expireAt = 0;
        const auto sample = [&]() -> std::optional<std::uint64_t> {
            ++samples;
            if (which == Boundary::LockFailure)
                return std::nullopt;
            if ((which == Boundary::CatchUp && samples > 1) || samples == expireAt)
                return 60000;
            return clock.now;
        };
        expect(manager.createRoom(sender, config, sample) == battle::CreateRoomResult::Ok,
               "deadline priority fixture creates");
        auto* room = manager.findRoom(config.battleId);
        if (!room)
            return;
        startParty(*room);
        prepareFinalBossVictory(*room);
        const auto lock = room->authority().currentFrame() + 1;
        expect(samples == 0, "no continuous clock reads before the actual victory frame");
        if (which == Boundary::DuringBroadcast)
        {
            sender.onFrames = [&] {
                if (sent.framesTo.back() != 1001)
                    return;
                clock.now = 60000;
                expect(removalReply(manager, config, 0, kReturn, 3) && sent.ends.empty() && sent.results.empty(),
                       "expiry during frame delivery rejects return and defers End until all confirmations are sent");
            };
        }
        if (which == Boundary::AfterBroadcast)
            sender.onFrames = [&] {
                if (sent.framesTo.back() == 1002)
                    clock.now = 60000;
            };
        const auto before = sent.frames.size();
        manager.tickAll(which == Boundary::CatchUp ? 1.0f : 0.033f);
        if (which == Boundary::Regression)
        {
            clock.now = 9;
            manager.tickAll(0.0f);
        }
        if (which == Boundary::LaterFailure)
        {
            clock.now.reset();
            room->submitInput(1001, makePartyRunInput(*room, 0, static_cast<std::uint32_t>(lock + 1)));
        }
        if (which == Boundary::LateReturn)
        {
            clock.now = 60000;
            expect(removalReply(manager, config, 0, kReturn, 3) && !room->partyMemberDeparted(1001),
                   "deadline wins over an otherwise valid return at exactly sixty seconds");
        }
        if (which == Boundary::LateSnapshot || which == Boundary::DuringSnapshot)
        {
            if (which == Boundary::LateSnapshot)
                clock.now = 120000;
            else
                expireAt = samples + 2;
            PB::Battle::BattleResyncReq request;
            request.set_battle_id(config.battleId);
            room->handleResync(1001, request);
            expect(sent.snapshots.empty(), "expiry before or during resync suppresses stale snapshots");
        }
        expect(sent.frames.size() == before + 2, "both seats receive their final confirmation before End");
        if (sent.frames.size() != before + 2)
            continue;
        const auto& head = sent.frames.back();
        expect(room->finished() && room->authority().currentFrame() == lock && head.has_victory_window() &&
                   head.victory_window().lock_frame() == lock && head.server_frame() == lock &&
                   head.victory_window().remaining_ms() <= 60000 && manager.activeSessionCount() == 0,
               "clock failure or expiry settles the locked frame before any additional step or request");
        if (which == Boundary::LockFailure || which == Boundary::CatchUp || which == Boundary::DuringBroadcast)
            expect(head.victory_window().remaining_ms() == 0, "a due lock-frame batch carries a present zero window");
        expectPartySettlement(*room, sender, config, true, {1001, 1002});
    }
}

}  // namespace

void runPartyDungeonTests()
{
    testProtocolCorrelation();
    testVisibleMainCopyMembership();
    testPackedPartyCopyAdmission();
    testRejectsModeAndCopyMismatch();
    testSharedPartyStartingRoom();
    testPartySetupAndExplicitReadiness();
    testOneToFourMembersEachControlTheirHero();
    testOfflineReadinessAndNoRejoin();
    testGameRemovalBeforeReadyDoesNotBlockRemainingMembers();
    testWaitingPartyAllMembersDepartEventuallyAborts();
    testGameRemovalCorrelationAndRetry();
    testShuffledPartySeatsAndRemovalRetry();
    testPartyParticipantRemovalKeepsRemainingMembersRunning();
    testAuthoritativePveCompletion();
    testPartyDepartureIntentAndLastSeat();
    testPendingVictoryLastWithdrawal();
    testSpectatorAtVictoryEntry();
    testVictorySpectatorAndSnapshot();
    testExpiredVictoryRouteReuse();
    testVictoryDeadlinePriority();
    testFinalBossCollectWithoutMotion();
    testFinalBossAutomaticCollectionReplay();
    testDefenseTargetDeathFailure();
    testPartyDefenseTerminal(true, 0);
    for (const int offset : {-1, 0, 1, 2})
        testPartyDefenseTerminal(false, offset);
    for (const bool earlyClear : {false, true})
    {
        testPartySurvive(409, 2030901, 30, earlyClear);
        testPartySurvive(602, 2040101, 45, earlyClear);
    }
    testCopy101OfflineVictory();
    isolated::testIsolatedCreate();
    isolated::testIsolatedOpeningWire();
    isolated::testGoodsAuditBoundaries();
    isolated::testIsolatedVictory(true);
    isolated::testIsolatedVictory(false);
    isolated::testIsolatedIncompleteEvidence();
    testCopy101ExhaustedFailure();
    testSlotZeroDeathDoesNotEndLivingParty();
    testPartyWaitingRoomCancel();
    testPveFailureAndAbort();
    testReviveAndRemovalInOneFrame();
    testReviveRequestBoundaries();
    testConfirmedPartyReviveReplay();
}
