// 迟到序列、回放和断线基线的共享核心回归测试。
#include "test_support.h"
#include "mugen/avatar/data/AvatarAssetCache.h"
#include "mugen/conf/CharacterClassRules.h"
#include "mugen/conf/ReflectedConfig.h"
#include "mugen/sim/BattleBootstrap.h"
#include "mugen/sim/net/NetBattleSync.h"
#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/replay/Replay.h"
#include "mugen/sim/skill/LoadoutRules.h"

namespace
{
using namespace mugen;
using namespace mugen::sim;
using namespace mugen::sim::net;
using battle_test::expect;

// 使用真实指令叶子和无怪物房间，避免测试依赖战斗时序。
WorldSetup setup()
{
    auto& config = conf::Config::instance();
    if (!config.loaded())
        expect(config.load("/mugen/config/config.bin"), "load config for late input tests");
    auto& avatar = *AvatarAssetCache::getInstance();
    if (!avatar.isLoaded())
        expect(avatar.load("/mugen/config/avatar.bin"), "load avatar for late input tests");
    WorldSetup result;
    result.seed = 31;
    result.mode = WorldMode::Battle;
    result.roomId = 30002;
    result.aiEnabled = false;
    for (uint32_t slot = 0; slot < 2; ++slot)
    {
        auto player = loadout::defaultSetup(*character_class::defaultRoleId(CharacterClass::kSwordman));
        player.slot = slot;
        player.camp = slot == 0 ? 2 : 8;
        player.professionId = static_cast<conf::ProfessionId>(11);
        result.players.push_back(player);
    }
    return result;
}

// 构造与权威初态相同的客户端世界。
World worldFor(const WorldSetup& config)
{
    World world;
    expect(!bootstrapBattle(world, config).empty(), "bootstrap late input test world");
    return world;
}

// 一个来源帧的方向和点按。
PlayerInput tap(InputDirection direction, InputKey key = InputKey::None)
{
    PlayerInput input;
    input.direction = direction;
    input.pressed = key;
    input.released = key;
    return input;
}

// 真实指令全部迟到后仍施放；确认序列经过编解码和回滚后哈希一致。
void commandAndRollback(const WorldSetup& config)
{
    LockstepAuthority authority(config);
    rollback::RollbackSession predicted(1, 2);
    const auto initialHash = authority.world().hash();
    expect(!authority.submitSystem(1, PauseCommand{}), "reject reserved pause before authority enqueue");
    expect(!authority.submitSystem(1, SlowMotionCommand{}), "reject reserved slow motion before authority enqueue");
    expect(authority.world().hash() == initialHash, "reserved admissions preserve authority world");
    expect(authority.submitSystem(1, StoryResumeCommand{}), "supported command remains admissible");
    predicted.setWorld(worldFor(config));
    Replay replay;
    replay.configSchemaHash = 123;
    replay.setup = config;
    for (uint64_t frame = 1; frame <= 5; ++frame)
    {
        replay.frames.push_back(authority.step());
        FrameInput decoded;
        expect(decodeFrameInput(encodeFrameInput(replay.frames.back()), decoded), "confirmed frame decodes after rejection");
        expect(decoded.systemCommands.size() == (frame == 1 ? 1u : 0u), "reserved commands never enter authority frames");
        for (const auto& command : decoded.systemCommands)
            predicted.addConfirmedSystem(frame, command);
        for (const auto& player : replay.frames.back().players)
            predicted.addConfirmedInput(frame, player.slot, player);
    }
    expect(predicted.advanceTo(6), "predict frame before late command confirmation");
    expect(authority.submitInput(0, 1, tap(InputDirection::Left)), "late back accepted");
    expect(authority.submitInput(0, 2, tap(InputDirection::Down)), "late down accepted");
    expect(authority.submitInput(0, 3, tap(InputDirection::Right)), "late forward accepted");
    expect(authority.submitInput(0, 4, tap(InputDirection::Right, InputKey::Skill)), "late command press accepted");
    FrameInput decoded;
    expect(decodeFrameInput(encodeFrameInput(authority.step()), decoded), "decode carried command frame");
    expect(decoded.players[0].lateSteps.size() == 4, "one ordered step per late source frame");
    expect(decoded.players[0].lateSteps[1].direction == InputDirection::Down, "late down precedes forward");
    const auto& ecs = authority.world().ecs();
    const Entity hero = ecs.singleton<PlayerSlots>().entities.at(0);
    const auto& cast = ecs.get<SkillCastComponent>(hero);
    expect(cast.skill != kNoSkill, "entirely late command starts a cast");
    if (cast.skill != kNoSkill)
        expect(ecs.get<SkillBookComponent>(hero).binding(cast.skill).leafId == mugen::conf::SkillLeafId{11012},
               "late command selects leaf 11012");
    for (const auto& player : decoded.players)
        predicted.addConfirmedInput(6, player.slot, player);
    predicted.flushPendingRollback();
    expect(predicted.stats().rollbacks == 1, "late steps trigger rollback");
    expect(predicted.hash() == authority.world().hash(), "late command rollback matches authority");
    replay.frames.push_back(decoded);
    replay.finalWorldHash = authority.world().hash();
    ByteBuffer bytes;
    replay.serialize(bytes);
    bytes.resetPosition();
    Replay restored;
    std::string error;
    expect(kWorldSnapshotVersion == 35 && kReplayVersion == 31, "replay v31 uses the snapshot v35 world layout");
    expect(restored.deserialize(bytes, replay.configSchemaHash, error), "current replay roundtrip");
    World replayed = worldFor(config);
    for (const auto& frame : restored.frames)
        replayed.tick(frame);
    expect(replayed.hash() == replay.finalWorldHash, "replayed late command hash matches");

    Replay removalReplay;
    removalReplay.configSchemaHash = replay.configSchemaHash;
    removalReplay.setup = config;
    removalReplay.frames.push_back(FrameInput{1, {}, {RemoveParticipantCommand{1}}, {}});
    ByteBuffer removalBytes;
    removalReplay.serialize(removalBytes);
    removalBytes.resetPosition();
    Replay restoredRemoval;
    expect(restoredRemoval.deserialize(removalBytes, removalReplay.configSchemaHash, error) &&
               restoredRemoval.frames.front().systemCommands.size() == 1 &&
               std::holds_alternative<RemoveParticipantCommand>(restoredRemoval.frames.front().systemCommands.front()),
           "current replay preserves the authority-confirmed participant-removal command");
    restoredRemoval.finalWorldHash = 987;
    for (const uint32_t rejected : {27u, 28u, 29u, 30u, kReplayVersion + 1u})
    {
        removalBytes.resetPosition(4);
        removalBytes.writeUint32(rejected);
        removalBytes.resetPosition();
        expect(!restoredRemoval.deserialize(removalBytes, removalReplay.configSchemaHash, error) &&
                   error == "Unsupported or truncated replay header",
               "current replay rejects older and future headers before reading the payload");
        expect(restoredRemoval.finalWorldHash == 987 && restoredRemoval.frames.size() == 1 &&
                   encodeFrameInput(restoredRemoval.frames.front()) == encodeFrameInput(removalReplay.frames.front()),
               "rejected replay preserves the loaded hash and removal frame");
    }
}

// 扩展栏位必须完整经过网络、权威和回放边界，紧邻的未定义位仍被拒绝。
void expandedHotbarDomain(const WorldSetup& config)
{
    LockstepAuthority authority(config);
    Replay replay;
    replay.configSchemaHash = 123;
    replay.setup = config;
    const InputKey keys[] = {InputKey::Hotbar13, InputKey::Hotbar14, InputKey::Hotbar15, InputKey::Hotbar16,
                             InputKey::WeaponSkill};
    uint64_t frame = 1;
    for (const auto key : keys)
    {
        const auto input = tap(InputDirection::Neutral, key);
        PlayerInput decoded;
        expect(decodePlayerInput(encodePlayerInput(input), decoded) && decoded.pressed == key &&
                   decoded.released == key,
               "codec preserves expanded hotbar press and release");
        expect(authority.submitInput(0, frame++, input), "authority accepts expanded hotbar input");
        replay.frames.push_back(authority.step());
        const auto& confirmed = replay.frames.back().players.at(0);
        expect(confirmed.pressed == key && confirmed.released == key,
               "confirmed frame preserves expanded hotbar edges");
    }
    replay.finalWorldHash = authority.world().hash();
    ByteBuffer bytes;
    replay.serialize(bytes);
    bytes.resetPosition();
    Replay restored;
    std::string error;
    const bool restoredSuccessfully = restored.deserialize(bytes, replay.configSchemaHash, error);
    expect(restoredSuccessfully && restored.frames.size() == replay.frames.size(),
           "replay v29 restores hotbar and weapon frames");
    if (restoredSuccessfully && restored.frames.size() == replay.frames.size())
        for (size_t i = 0; i < replay.frames.size(); ++i)
            expect(encodeFrameInput(restored.frames[i]) == encodeFrameInput(replay.frames[i]),
                   "replay preserves each expanded hotbar frame exactly");

    authority.step();
    const auto before = authority.world().hash();
    for (const auto bit : {6u, 7u, 25u})
    {
        const auto invalid = tap(InputDirection::Neutral, static_cast<InputKey>(1u << bit));
        PlayerInput decoded;
        expect(!decodePlayerInput(encodePlayerInput(invalid), decoded), "codec rejects retired and unknown bits");
        expect(!authority.submitInput(0, frame, invalid), "authority rejects retired and unknown bits");
        expect(authority.world().hash() == before && authority.needsInput(0, frame),
               "rejection preserves authority state and late source frame");
    }
    expect(authority.submitInput(0, frame, tap(InputDirection::Neutral, InputKey::WeaponSkill)),
           "late weapon tap accepted on same source frame after rejection");
    FrameInput carried;
    expect(decodeFrameInput(encodeFrameInput(authority.step()), carried) && carried.players.size() == 2 &&
               carried.players[0].lateSteps.size() == 1 && carried.players[0].lateSteps[0].pressed == InputKey::WeaponSkill &&
               carried.players[0].lateSteps[0].released == InputKey::WeaponSkill,
           "only the valid late weapon tap enters confirmation");
}

// 无效步骤不能进入编解码边界，也不能由客户端注入权威。
void invalidSteps(const WorldSetup& config)
{
    LockstepAuthority authority(config);
    PlayerInput invalid;
    invalid.lateSteps = {{InputDirection::Down, InputKey::Attack, InputKey::None}};
    PlayerInput output;
    expect(!decodePlayerInput(encodePlayerInput(invalid), output), "reject inconsistent late press");
    expect(!authority.submitInput(0, 1, invalid), "authority rejects injected late steps");
    invalid.lateSteps.resize(kMaxLateCarryFrames + 1);
    expect(!decodePlayerInput(encodePlayerInput(invalid), output), "reject excessive late steps");
    expect(!authority.submitInput(0, 1, invalid), "authority rejects excessive late steps");
    invalid.lateSteps = {{static_cast<InputDirection>(9), InputKey::None, InputKey::None}};
    expect(!decodePlayerInput(encodePlayerInput(invalid), output), "reject invalid late direction");
    invalid.held = InputKey::Attack;
    invalid.lateSteps = {{InputDirection::Down, InputKey::Attack, InputKey::None},
                         {InputDirection::Right, InputKey::Attack, InputKey::None}};
    expect(!decodePlayerInput(encodePlayerInput(invalid), output), "codec rejects press on a key already held by a step");
    expect(!authority.submitInput(0, 1, invalid), "authority rejects inconsistent press steps");
    invalid.held = InputKey::None;
    invalid.lateSteps = {{InputDirection::Down, InputKey::None, InputKey::Attack},
                         {InputDirection::Right, InputKey::None, InputKey::Attack}};
    expect(!decodePlayerInput(encodePlayerInput(invalid), output), "codec rejects release on a key already released by a step");
    expect(!authority.submitInput(0, 1, invalid), "authority rejects inconsistent release steps");
    expect(authority.needsInput(0, 1), "invalid input does not consume the source frame");
    for (int i = 0; i < 20; ++i)
        authority.step();
    expect(authority.submitInput(0, 20 - kMaxLateCarryFrames, tap(InputDirection::Down, InputKey::Attack)),
           "twelve-frame late input is accepted as state only");
    const auto frame = authority.step();
    expect(frame.players[0].lateSteps.empty() && frame.players[0].pressed == InputKey::None,
           "stale input carries state without steps or edges");
    expect(frame.players[0].direction == InputDirection::Down, "stale direction is retained");
}

// 同一客户端保留物理按住状态重连，旧待发输入全部丢弃，双方继续逐帧一致。
void heldReconnect(const WorldSetup& config)
{
    LockstepAuthority authority(config);
    NetBattleSync local(0, 2, {});
    NetBattleSync peer(1, 2, {});
    local.start(worldFor(config), 1000, 1000);
    peer.start(worldFor(config), 1000, 1000);
    InputSampler sampler;
    sampler.setDirectionKey(DirectionKey::Right, true);
    sampler.setKey(InputKey::Attack, true);
    const auto first = sampler.sample(0);
    expect(authority.submitInput(0, 1, first), "initial held input accepted");
    authority.step();
    local.submitLocalInput(20, first);
    authority.releaseSlot(0);
    authority.step();
    ByteBuffer snapshot;
    authority.world().serialize(snapshot);
    snapshot.resetPosition();
    expect(local.resync(2, snapshot, sampler), "resync retained sampler");
    InputSampler peerSampler;
    snapshot.resetPosition();
    expect(peer.resync(2, snapshot, peerSampler), "resync peer");
    std::vector<std::pair<uint64_t, PlayerInput>> pending;
    local.collectPendingInputs(pending);
    expect(pending.empty() && local.scheduledThroughFrame() == 2, "drop disconnected pending inputs");
    expect(sampler.hasChange(), "held keys differ from authoritative released baseline");
    auto resumed = sampler.sample(0);
    expect(resumed.pressed == InputKey::Attack && resumed.direction == InputDirection::Right,
           "physically held attack produces a new press after reconnect");
    for (uint64_t frame = 3; frame <= 12; ++frame)
    {
        expect(authority.submitInput(0, frame, resumed), "reconnected input accepted");
        local.submitLocalInput(frame, resumed);
        const auto confirmed = authority.step();
        for (const auto& player : confirmed.players)
        {
            local.confirmInput(frame, player.slot, player);
            peer.confirmInput(frame, player.slot, player);
        }
        expect(local.session().advanceTo(frame) && peer.session().advanceTo(frame), "clients advance after reconnect");
        expect(local.session().hash() == authority.world().hash() && peer.session().hash() == authority.world().hash(),
               "reconnected held-key clients match authority");
        resumed = sampler.sample(0);
        expect(resumed.pressed == InputKey::None, "held prediction does not repeat press edges");
    }
    const auto& ecs = authority.world().ecs();
    const Entity hero = ecs.singleton<PlayerSlots>().entities.at(0);
    expect(ecs.get<PlayerInputStateComponent>(hero).held == InputKey::Attack, "reconnected attack remains held");
    expect(ecs.get<PlayerInputStateComponent>(hero).direction == InputDirection::Right, "reconnected direction remains held");
    expect(ecs.get<SkillCastComponent>(hero).skill != kNoSkill, "reconnected attack continues casting");
}

// 点按和按放按不允许合并；请求序号与同帧历史共同保留真实顺序。
void repeatedEdges(const WorldSetup& config, bool heldAtEnd)
{
    LockstepAuthority authority(config);
    World consumer = worldFor(config);
    for (uint64_t frame = 1; frame <= 5; ++frame)
        consumer.tick(authority.step());
    auto first = tap(InputDirection::Down, InputKey::Attack);
    auto middle = tap(InputDirection::Neutral);
    auto last = tap(InputDirection::Right, InputKey::Attack);
    if (heldAtEnd)
    {
        first.held = InputKey::Attack;
        first.released = InputKey::None;
        middle.released = InputKey::Attack;
        last.held = InputKey::Attack;
        last.released = InputKey::None;
    }
    expect(authority.submitInput(0, 2, first) && authority.submitInput(0, 3, middle) && authority.submitInput(0, 4, last),
           "accept late edge sequence in increasing source order");
    const auto confirmed = authority.step();
    expect(confirmed.players[0].lateSteps.size() == 3, "preserve all distinct late source frames");
    const Entity hero = consumer.ecs().singleton<PlayerSlots>().entities.at(0);
    consumer.tick(confirmed);
    size_t presses = 0;
    uint64_t serial = 0;
    for (const auto& request : consumer.ecs().get<IntentComponent>(hero).buttons)
        if (request.key == InputKey::Attack && request.edge == KeyEdge::Pressed)
        {
            if (presses != 0)
                expect(request.historySerial > serial, "same-frame late presses have increasing serials");
            serial = request.historySerial;
            ++presses;
        }
    expect(presses == 2, "late double tap or press-release-press produces two presses");
    expect(consumer.ecs().get<PlayerInputStateComponent>(hero).held == last.held, "late sequence preserves final held keys");
    const auto next = authority.step();
    expect(next.players[0].lateSteps.empty() && next.players[0].pressed == InputKey::None,
           "carried edges are never repeated on a missing frame");
}

// 倒序或重复来源帧不能修改已接受的队列、统计或任何后续权威帧。
void monotonicBoundary(const WorldSetup& config)
{
    LockstepAuthority authority(config);
    LockstepAuthority reference(config);
    authority.step();
    reference.step();
    PlayerInput press;
    press.direction = InputDirection::Right;
    press.held = InputKey::Attack;
    press.pressed = InputKey::Attack;
    expect(authority.submitInput(0, 2, press) && reference.submitInput(0, 2, press), "accept increasing source frame");
    authority.step();
    reference.step();
    PlayerInput release;
    release.released = InputKey::Attack;
    const auto before = authority.world().hash();
    const auto samples = authority.inputStats(0).windowSamples;
    expect(!authority.submitInput(0, 1, release), "reject older release after newer accepted press");
    expect(!authority.submitInput(0, 2, release), "reject duplicate accepted source frame");
    expect(authority.world().hash() == before && authority.inputStats(0).windowSamples == samples,
           "rejected non-monotonic frames leave world and statistics unchanged");
    expect(authority.submitInput(0, 4, release) && reference.submitInput(0, 4, release), "accept next increasing release");
    expect(!authority.submitInput(0, 3, press), "reject a frame below a queued accepted source frame");
    for (int i = 0; i < 2; ++i)
    {
        expect(encodeFrameInput(authority.step()) == encodeFrameInput(reference.step()),
               "non-monotonic rejection leaves subsequent authoritative frames unchanged");
        expect(authority.world().hash() == reference.world().hash(), "non-monotonic rejection leaves subsequent hashes unchanged");
    }
}
}  // namespace

// battle_tests 统一入口调用。
void runLateInputTests()
{
    const auto config = setup();
    commandAndRollback(config);
    expandedHotbarDomain(config);
    invalidSteps(config);
    heldReconnect(config);
    repeatedEdges(config, false);
    repeatedEdges(config, true);
    monotonicBoundary(config);
}
