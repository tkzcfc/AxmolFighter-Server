// 房间边界与权威副本终局测试，不依赖网络或客户端结算请求。
#include "test_support.h"

#include "battle/BattleRoomManager.h"
#include "mugen/avatar/MotionPlayer.h"
#include "mugen/sim/anim/HitboxRules.h"
#include "mugen/sim/combat/HealthRules.h"
#include "mugen/sim/input/InputSampler.h"
#include "mugen/sim/Singletons.h"
#include "mugen/sim/view/WorldView.h"
#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/room/RoomRules.h"
#include "mugen/sim/room/RoomSpawnRules.h"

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
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId, player.playerId, player.sessionId) ==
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
               sender.results.empty(),
            "remaining ready member starts after Game removes a member before readiness completes");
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
    room->tick(0.0f);
    expect(room->waitingReady() && sender.starts.empty() && sender.results.empty(),
           "empty waiting roster does not start or abort before the readiness timeout");
    room->tick(battle::kReadyTimeoutSeconds + 1.0f);
    expect(room->finished() && sender.starts.empty() && sender.results.size() == 1 &&
               sender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_ABORTED &&
               sender.results.front().players_size() == static_cast<int>(config.players.size()),
           "all-departed waiting party eventually aborts with the frozen original result roster");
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
                                     removed.sessionId) == battle::PartyMemberRemovalCode::BattleNotFound,
           "Game removal rejects a wrong battle id");
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId + 1, removed.playerId,
                                     removed.sessionId) == battle::PartyMemberRemovalCode::InvalidMember,
           "Game removal rejects a wrong party-run correlation");
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId, removed.playerId + 1,
                                     removed.sessionId) == battle::PartyMemberRemovalCode::InvalidMember,
           "Game removal rejects a wrong player id");
    expect(manager.removePartyMember(config.battleId, config.partyDungeonId, removed.playerId,
                                     removed.sessionId + 1) == battle::PartyMemberRemovalCode::InvalidMember,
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
                                            offlineMember.playerId, offlineMember.sessionId) ==
               battle::PartyMemberRemovalCode::Accepted,
           "Game removal after automatic offline removal is idempotently accepted");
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
           "offline notification plus Game retry confirms one removal while retaining the original roster seat");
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
    auto room = battle::BattleRoom::create(sender, config);
    startParty(*room);
    queueRoomState(*room, mugen::RoomState::FightVictory, mugen::EnumRoomType::Normal);
    room->tick(0.1f);
    expect(!room->finished() && sender.results.empty(), "ordinary room victory does not finish entire party dungeon");
    queueRoomState(*room, mugen::RoomState::FightVictory, mugen::EnumRoomType::StageBoss);
    room->tick(0.1f);
    expect(!room->finished() && sender.results.empty(), "stage boss victory does not finish entire party dungeon");

    prepareFinalBossVictory(*room);
    const auto beforeFinal = room->authority().currentFrame();
    room->tick(0.2f);
    expect(!room->finished() && sender.results.empty() && sender.ends.empty(),
           "final boss victory waits for the sim pickup deadline even without remaining goods");
    expect(room->authority().currentFrame() > beforeFinal,
           "PvE completion keeps advancing while automatic collection is pending");
    for (int tick = 0; tick < 120 && !room->finished(); ++tick)
        room->tick(0.034f);
    expect(room->finished() && sender.results.size() == 1 && sender.ends.size() == 2,
           "authoritative final boss victory finishes party once after the sim pickup deadline");
    expect(room->authority().world().ecs().singleton<mugen::sim::RoomState>().autoPickRemainingMs < mugen::Fixed{},
           "final boss victory reports only after the sim pickup timer becomes idle");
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

// BattleRoom 必须跨过自动准入与 Collect 尾段；每个会话重放同一批确认帧。
void testFinalBossAutomaticCollectionReplay()
{
    FakeSender sender;
    const auto config = makePartyDungeonConfig(127);
    auto room = battle::BattleRoom::create(sender, config);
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
        if (room->finished())
            break;
        room->tick(0.034f);
    }
    expect(waitedForTimer && collectFrame > victoryFrame,
           "remote drop stays uncollected and result-free until the sim pickup deadline");
    expect(grantCommitted && waitedForCollection && !world.ecs().alive(goods) &&
               room->authority().currentFrame() > collectFrame &&
               world.ecs().singleton<mugen::sim::CopyRunState>().portalKeys == beforeKeys + keyRow->portalKey,
           "automatic grant and Collect tail complete through future sim ticks before victory ends");
    expect(room->finished() && sender.results.size() == 1 && sender.ends.size() == config.players.size() &&
               sender.results.front().pve_result() == PB::BattleInternal::PVE_RESULT_VICTORY,
           "completed automatic collection publishes exactly one party victory result");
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

    void sendStart(std::uint32_t id, const PB::Battle::BattleStartPush& push) override { sent.sendStart(id, push); }
    void sendFrames(std::uint32_t id, const PB::Battle::BattleFramesPush& push) override { sent.sendFrames(id, push); }
    void sendSnapshot(std::uint32_t id, const PB::Battle::BattleSnapshotPush& push) override
    {
        sent.sendSnapshot(id, push);
    }
    void sendEnd(std::uint32_t id, const PB::Battle::BattleEndPush& push) override
    {
        endTo.push_back(id);
        sent.sendEnd(id, push);
    }
    void sendResult(const PB::BattleInternal::BattleResultReq& result) override { sent.sendResult(result); }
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

battle::BattleRoomConfig selectedPartyCopy(std::uint32_t battleId, std::int32_t copyId)
{
    auto config = makePartyDungeonConfig(battleId);
    const auto& tables = mugen::conf::Config::instance();
    config.copyId = copyId;
    const auto stage = tables.get<mugen::conf::CopyConfig>(copyId).stageId;
    config.roomId = tables.get<mugen::conf::StageConfig>(stage).roomId;
    return config;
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
                        const battle::BattleRoomConfig& config)
{
    const auto& state = room.authority().world().ecs().singleton<mugen::sim::RoomState>();
    bool waited = false;
    bool noEarlyResult = true;
    for (int i = 0; i < 600 && !room.finished(); ++i)
    {
        waited |= state.victory && state.autoPickRemainingMs >= mugen::Fixed{};
        noEarlyResult &= sender.sent.ends.empty() && sender.sent.results.empty() && !state.failure;
        room.tick(0.033f);
    }
    expect(waited && noEarlyResult && state.victory && !state.failure && state.autoPickRemainingMs < mugen::Fixed{} &&
               state.roomType == mugen::EnumRoomType::FinalBoss && state.roomId == config.roomId,
           "single-room FinalBoss waits for automatic collection before settling victory");
    expectPartySettlement(room, sender, config, true, {1001, 1002});
}

void testPartySurvive(std::int32_t copyId, std::int32_t roomId, int seconds, bool earlyClear)
{
    using namespace mugen::sim;
    PartyResultSender sender;
    const auto config = selectedPartyCopy(131, copyId);
    auto room = battle::BattleRoom::create(sender, config);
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
    finishPartyVictory(*room, sender, config);
}

// 逐波等待实际出生，末波只保留一名活敌，避免其他死亡完成抢先触发防守失败。
void testPartyDefenseTerminal(bool protect, int targetOffset)
{
    using namespace mugen::sim;
    PartyResultSender sender;
    const auto config = selectedPartyCopy(132, 1306);
    auto room = battle::BattleRoom::create(sender, config);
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
        finishPartyVictory(*room, sender, config);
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
                         world.ecs().singleton<PlayerSlots>().entities.size() == 2 && sent.results.empty() && sent.ends.empty();
    expect(entered, "both party members transfer to the real final boss without carrying over victory");
    return entered;
}

void testCopy101OfflineVictory()
{
    using namespace mugen::sim;
    PartyResultSender sender;
    auto& sent = sender.sent;
    battle::BattleRoomManager manager;
    const auto config = makePartyDungeonConfig(129);
    const auto created = manager.createRoom(sender, config);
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
            }
        }
        matched &= survivor.frame() == world.frame() && survivor.hash() == world.hash();
        if (state.victory && state.autoPickRemainingMs >= mugen::Fixed{})
        {
            waited = true;
            matched &= !room->finished() && sent.results.empty() && sent.ends.empty();
        }
    }
    const auto& players = world.ecs().singleton<PlayerSlots>().entities;
    expect(matched && removals == 1 && players.size() == 1 && players.contains(1),
           "only the survivor replays one next-frame captain removal and matches every authority hash through End");
    expect(waited && state.victory && state.autoPickRemainingMs < mugen::Fixed{} && room->finished(),
           "real final room waits for automatic collection before survivor victory");
    expectPartySettlement(*room, sender, config, true, {1002});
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
    testOfflineReadinessAndNoRejoin();
    testGameRemovalBeforeReadyDoesNotBlockRemainingMembers();
    testWaitingPartyAllMembersDepartEventuallyAborts();
    testGameRemovalCorrelationAndRetry();
    testPartyParticipantRemovalKeepsRemainingMembersRunning();
    testAuthoritativePveCompletion();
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
    testCopy101ExhaustedFailure();
    testSlotZeroDeathDoesNotEndLivingParty();
    testPartyWaitingRoomCancel();
    testPveFailureAndAbort();
    testReviveRequestBoundaries();
    testConfirmedPartyReviveReplay();
}
