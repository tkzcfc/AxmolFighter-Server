#include "battle/BattleRoom.h"

#include "mugen/conf/CharacterClassRules.h"
#include "mugen/conf/GameDef.h"
#include "mugen/conf/ReflectedConfig.h"
#include "mugen/conf/tables/LoadoutTables.h"
#include "mugen/conf/tables/MapTables.h"
#include "mugen/sim/Singletons.h"
#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/room/RoomRules.h"
#include "mugen/sim/role/RoleSpawn.h"
#include "mugen/sim/skill/LoadoutRules.h"
#include "mugen/sim/view/HudView.h"

#include <spdlog/spdlog.h>

#include <algorithm>
#include <chrono>
#include <set>
#include <utility>

namespace battle
{

namespace
{
// 把 spec 中按 HotbarSlotId 列出的装配栏条目展开为按 hotbar_slot 表顺序的稠密数组（0 为空）。
// 栏位 id 必须在表内且不重复；违反时返回 false，并在 badSlot 中给出出错的栏位 id。
bool buildHotbarLeafIds(const std::vector<PB::Types::SkillSlotInfo>& entries,
                        std::vector<mugen::conf::SkillLeafId>& out,
                        int32_t& badSlot)
{
    const auto& slots = mugen::conf::Config::instance().table<mugen::conf::HotbarSlotConfig>();
    out.assign(slots.size(), mugen::conf::SkillLeafId::None);
    std::vector<bool> seen(slots.size(), false);
    for (const auto& entry : entries)
    {
        const auto it = std::find_if(slots.begin(), slots.end(), [&](const mugen::conf::HotbarSlotConfig& row) {
            return row.id == static_cast<mugen::conf::HotbarSlotId>(entry.slot());
        });
        if (it == slots.end())
        {
            badSlot = entry.slot();
            return false;
        }
        const auto index = static_cast<size_t>(it - slots.begin());
        if (seen[index])
        {
            badSlot = entry.slot();
            return false;
        }
        seen[index] = true;
        out[index]  = static_cast<mugen::conf::SkillLeafId>(entry.leaf_id());
    }
    return true;
}

// 定位校验错误所在的栏位 HotbarSlotId：逐栏错误取第一处违规栏位（逐个放入前缀重新校验），整体错误返回 0。
int32_t invalidHotbarSlot(const mugen::sim::PlayerSetup& setup, bool pvp, mugen::loadout::LoadoutError error)
{
    switch (error)
    {
    case mugen::loadout::LoadoutError::Ok:
    case mugen::loadout::LoadoutError::UnknownProfession:
    case mugen::loadout::LoadoutError::ProfessionClassMismatch:
    case mugen::loadout::LoadoutError::HotbarLengthMismatch:
    case mugen::loadout::LoadoutError::InvalidWeapon:
        return 0;
    case mugen::loadout::LoadoutError::UnknownLeaf:
    case mugen::loadout::LoadoutError::LeafNotActive:
    case mugen::loadout::LoadoutError::LeafIsBasicAction:
    case mugen::loadout::LoadoutError::DuplicateLeaf:
        break;
    }
    const auto& slots = mugen::conf::Config::instance().table<mugen::conf::HotbarSlotConfig>();
    mugen::sim::PlayerSetup prefix = setup;
    std::fill(prefix.hotbarLeafIds.begin(), prefix.hotbarLeafIds.end(), mugen::conf::SkillLeafId::None);
    for (size_t i = 0; i < setup.hotbarLeafIds.size(); ++i)
    {
        prefix.hotbarLeafIds[i] = setup.hotbarLeafIds[i];
        if (mugen::loadout::validate(prefix, pvp) == error)
            return static_cast<int32_t>(slots[i].id);
    }
    return 0;
}
// 玩家阵营必须是单个非中立战斗阵营位；中立阵营的攻击无法命中，世界引导也会拒绝。
bool isPlayerCamp(int32_t camp)
{
    using mugen::EntityCamp;
    const auto value = static_cast<EntityCamp>(camp);
    return value == EntityCamp::Our || value == EntityCamp::OurFriend || value == EntityCamp::Enemy ||
           value == EntityCamp::EnemyFriend;
}

// 我方阵营位（主阵营与其友方）。
bool isOurSideCamp(int32_t camp)
{
    using mugen::EntityCamp;
    const auto value = static_cast<EntityCamp>(camp);
    return value == EntityCamp::Our || value == EntityCamp::OurFriend;
}

// 自动拾取在房间阶段提交奖励；有逻辑动作的 Collect 尾段须等之后的模拟帧写出完成事实。
bool finalBossAutoPickComplete(const mugen::sim::World& world)
{
    const auto& room = world.ecs().singleton<mugen::sim::RoomState>();
    if (room.autoPickRemainingMs >= mugen::Fixed{})
        return false;

    bool pending = false;
    world.ecs().each<mugen::sim::GoodsStateComponent, mugen::sim::MotionStateComponent>(
        [&](mugen::Entity entity, const mugen::sim::GoodsStateComponent& goods,
            const mugen::sim::MotionStateComponent& motion) {
            // 没有逻辑动作文件时，准入已提交全部收集事实，不存在后续动画完成位。
            if (goods.phase == mugen::sim::GoodsPhase::Collect &&
                !world.ecs().has<mugen::sim::DespawningComponent>(entity) &&
                !world.ecs().has<mugen::sim::InactiveComponent>(entity) && !motion.motionFile.empty() &&
                !motion.completedThisFrame && motion.completedLoops == 0)
                pending = true;
        });
    return !pending;
}

// 校验与玩家内容无关的入座结构：至少一名玩家；槽位为 [0, 人数) 的一个排列（权威世界按槽位下标存取）；
// 会话与玩家 id 各不重复（路由与重连按它们查找槽位）；阵营合法，Duel 双方均有人，副本队伍只含我方阵营。
bool validateSeating(const BattleRoomConfig& config)
{
    if (config.players.empty())
    {
        spdlog::error("BattleRoom {}: rejected empty player list", config.battleId);
        return false;
    }
    const auto playerCount = static_cast<int32_t>(config.players.size());
    std::set<int32_t> slots;
    std::set<std::uint32_t> sessions;
    std::set<std::int64_t> playerIds;
    bool hasOurSide   = false;
    bool hasEnemySide = false;
    for (const auto& player : config.players)
    {
        if (config.mode == BattleMode::PartyDungeon && (player.sessionId == 0 || player.playerId <= 0))
        {
            spdlog::error("BattleRoom {}: party dungeon requires positive player and session ids", config.battleId);
            return false;
        }
        if (player.slot < 0 || player.slot >= playerCount)
        {
            spdlog::error("BattleRoom {}: rejected slot {} (must be in [0, {}))", config.battleId, player.slot,
                          playerCount);
            return false;
        }
        if (!slots.insert(player.slot).second)
        {
            spdlog::error("BattleRoom {}: rejected duplicate slot {}", config.battleId, player.slot);
            return false;
        }
        if (!sessions.insert(player.sessionId).second)
        {
            spdlog::error("BattleRoom {}: rejected duplicate session {}", config.battleId, player.sessionId);
            return false;
        }
        if (!playerIds.insert(player.playerId).second)
        {
            spdlog::error("BattleRoom {}: rejected duplicate player {}", config.battleId, player.playerId);
            return false;
        }
        if (!isPlayerCamp(player.camp))
        {
            spdlog::error("BattleRoom {}: slot {} rejected camp {} (must be a single non-neutral camp bit)",
                          config.battleId, player.slot, player.camp);
            return false;
        }
        if (isOurSideCamp(player.camp))
            hasOurSide = true;
        else
            hasEnemySide = true;
    }
    if (config.mode == BattleMode::Duel && !(hasOurSide && hasEnemySide))
    {
        spdlog::error("BattleRoom {}: rejected duel without players on both sides", config.battleId);
        return false;
    }
    if (config.mode == BattleMode::PartyDungeon && (!hasOurSide || hasEnemySide))
    {
        spdlog::error("BattleRoom {}: rejected party dungeon with invalid player camps", config.battleId);
        return false;
    }
    return true;
}

}  // namespace

std::unique_ptr<BattleRoom> BattleRoom::create(IBattleSender& sender, const BattleRoomConfig& config,
                                               EndCallback onEnded)
{
    if (!validateBattleModeAndCopy(config) || !validateSeating(config))
        return nullptr;

    auto& conf = mugen::conf::Config::instance();
    const auto* room = conf.find<mugen::conf::RoomConfig>(config.roomId);
    if (!room)
    {
        spdlog::error("BattleRoom {}: room config {} not found", config.battleId, config.roomId);
        return nullptr;
    }

    mugen::sim::WorldSetup setup;
    setup.seed      = config.randomSeed != 0 ? config.randomSeed : 1;
    setup.mode      = mugen::sim::WorldMode::Battle;
    setup.roomId    = config.roomId;
    setup.pvp       = config.mode == BattleMode::Duel;
    setup.aiEnabled = config.mode == BattleMode::PartyDungeon;
    setup.copyId    = config.copyId;

    for (const auto& slot : config.players)
    {
        const auto cls = mugen::character_class::fromId(slot.classId);
        if (!cls)
        {
            spdlog::error("BattleRoom {}: rejected unknown class {}", config.battleId, slot.classId);
            return nullptr;
        }
        const auto roleId = mugen::character_class::defaultRoleId(*cls);
        if (!roleId)
        {
            spdlog::error("BattleRoom {}: no default role for class {}", config.battleId, slot.classId);
            return nullptr;
        }
        // 默认角色由职业规则给出，配置中必然存在；等级来自后端角色数据，需在此拒绝没有属性行的等级。
        if (!mugen::sim::role::rules::heroLevelSupported(conf.get<mugen::conf::battle::RoleDef>(*roleId), slot.level))
        {
            spdlog::error("BattleRoom {}: rejected level {} for role {} (no attribute row)",
                          config.battleId, slot.level, *roleId);
            return nullptr;
        }
        if (slot.clickRunModeCode != 0 && slot.clickRunModeCode != 1)
        {
            spdlog::error("BattleRoom {}: rejected click run mode {}", config.battleId, slot.clickRunModeCode);
            return nullptr;
        }
        if (!slot.currentWeaponId || !slot.appearance.has_current_weapon_id())
        {
            spdlog::error("BattleRoom {}: player slot {} missing weapon selection in spec or appearance",
                          config.battleId, slot.slot);
            return nullptr;
        }
        if (*slot.currentWeaponId < 0 || slot.appearance.current_weapon_id() != *slot.currentWeaponId ||
            slot.appearance.class_id() != slot.classId)
        {
            spdlog::error("BattleRoom {}: player slot {} invalid weapon {} or inconsistent appearance (weapon {}, class {} vs {})",
                          config.battleId, slot.slot, *slot.currentWeaponId, slot.appearance.current_weapon_id(),
                          slot.appearance.class_id(), slot.classId);
            return nullptr;
        }
        mugen::sim::PlayerSetup ps;
        ps.slot         = static_cast<uint32_t>(slot.slot);
        ps.roleId       = *roleId;
        ps.level        = slot.level;
        ps.camp         = slot.camp;
        ps.aiDifficulty = 0;
        ps.isAi         = false;
        ps.professionId = static_cast<mugen::conf::ProfessionId>(slot.professionId);
        ps.currentWeaponId = mugen::conf::WeaponId{*slot.currentWeaponId};
        ps.clickRunMode = slot.clickRunModeCode == 1 ? mugen::sim::ClickRunMode::WalkThenRun
                                                     : mugen::sim::ClickRunMode::Run;
        int32_t badSlot = 0;
        if (!buildHotbarLeafIds(slot.hotbar, ps.hotbarLeafIds, badSlot))
        {
            spdlog::error("BattleRoom {}: player slot {} rejected hotbar slot id {} (out of range or duplicate)",
                          config.battleId, slot.slot, badSlot);
            return nullptr;
        }
        // 战斗服是装配的权威校验点：非法装配拒绝建房，不回退默认装配。
        if (const auto error = mugen::loadout::validate(ps, setup.pvp); error != mugen::loadout::LoadoutError::Ok)
        {
            if (error == mugen::loadout::LoadoutError::InvalidWeapon)
                spdlog::error("BattleRoom {}: player slot {} rejected weapon {} (profession {}, pvp {})",
                              config.battleId, slot.slot, *slot.currentWeaponId, slot.professionId, setup.pvp);
            else
                spdlog::error("BattleRoom {}: player slot {} rejected loadout: {} (profession {}, hotbar slot {})",
                              config.battleId, slot.slot, mugen::loadout::toString(error), slot.professionId,
                              invalidHotbarSlot(ps, setup.pvp, error));
            return nullptr;
        }
        setup.players.push_back(ps);
    }

    auto authority = std::make_unique<mugen::sim::net::LockstepAuthority>(setup);
    if (!authority->bootstrapped())
    {
        spdlog::error("BattleRoom {}: world bootstrap failed for room {}", config.battleId, config.roomId);
        return nullptr;
    }

    auto instance = std::unique_ptr<BattleRoom>(new BattleRoom(sender, config));
    instance->m_onEnded   = std::move(onEnded);
    instance->m_setup     = setup;
    instance->m_authority = std::move(authority);

    spdlog::info("BattleRoom {} created room={} map={} mode={} copy={} party_dungeon={} players={}",
                 config.battleId,
                 config.roomId,
                 room->mapKey,
                 static_cast<int32_t>(config.mode),
                 config.copyId,
                 config.partyDungeonId,
                 config.players.size());
    return instance;
}

BattleRoom::BattleRoom(IBattleSender& sender, BattleRoomConfig config)
    : m_sender(sender), m_config(std::move(config))
{
    // 创建参数不能代替成员当前会话发出的就绪通知。
    if (m_config.mode == BattleMode::PartyDungeon)
        for (auto& player : m_config.players)
        {
            player.ready = false;
            player.startDelivery = StartDelivery::Initial;
        }
}

BattleRoom::~BattleRoom() = default;

bool BattleRoom::markReady(std::uint32_t sessionId)
{
    auto* slot = findSlot(sessionId);
    if (!slot)
        return false;
    if (m_config.mode == BattleMode::PartyDungeon && (m_state == State::Ended || !slot->connected))
        return false;
    slot->ready = true;
    if (m_state == State::Running)
        deliverStart(*slot);
    return true;
}

void BattleRoom::submitInput(std::uint32_t sessionId, const PB::Battle::BattleInputPush& push)
{
    if (m_state != State::Running)
        return;
    if (push.battle_id() != m_config.battleId)
        return;
    PlayerSlot* slot = findSlot(sessionId);
    if (!slot)
        return;
    if (m_config.mode == BattleMode::PartyDungeon &&
        (!slot->connected || !slot->ready || slot->startDelivery != StartDelivery::Sent))
        return;

    if (push.client_time_ms() != 0)
        slot->echoClientTimeMs = push.client_time_ms();

    for (const auto& frame : push.inputs())
    {
        // 冗余重发、倒序和过度超前的帧在解码前跳过；过旧但递增的帧仍用于接续客户端电平链。
        if (!m_authority->needsInput(static_cast<uint32_t>(slot->slot), frame.frame()))
            continue;
        mugen::sim::PlayerInput input;
        if (!mugen::sim::net::decodePlayerInput(frame.input(), input))
        {
            spdlog::warn("BattleRoom {} slot {}: decode input frame {} failed",
                         m_config.battleId, slot->slot, frame.frame());
            continue;
        }
        m_authority->submitInput(static_cast<uint32_t>(slot->slot), frame.frame(), std::move(input));
    }

    // 客户端哈希与权威哈希对账，不一致仅告警（客户端自行发起重同步）。只比对已记录的哈希、每条消息限量，
    // 不为不可信请求现算世界哈希；告警按槽位限频，避免日志 warn 级刷盘被放大。
    const int hashCount = std::min(push.client_hashes_size(), kMaxClientHashesPerPush);
    for (int i = 0; i < hashCount; ++i)
    {
        const auto& clientHash            = push.client_hashes(i);
        const std::uint64_t authorityHash = m_authority->recordedHashAt(clientHash.frame());
        if (authorityHash == 0 || authorityHash == clientHash.hash())
            continue;
        const std::uint64_t now = m_authority->currentFrame();
        if (now < slot->nextMismatchLogFrame)
        {
            ++slot->suppressedMismatches;
            continue;
        }
        spdlog::warn("BattleRoom {} slot {} frame {} hash mismatch client={:016x} server={:016x} (suppressed {})",
                     m_config.battleId,
                     slot->slot,
                     clientHash.frame(),
                     clientHash.hash(),
                     authorityHash,
                     slot->suppressedMismatches);
        slot->suppressedMismatches = 0;
        slot->nextMismatchLogFrame = now + kHashMismatchLogIntervalFrames;
    }
}

void BattleRoom::handleResync(std::uint32_t sessionId, const PB::Battle::BattleResyncReq& req)
{
    if (m_state != State::Running)
        return;
    if (req.battle_id() != m_config.battleId)
        return;
    PlayerSlot* slot = findSlot(sessionId);
    if (!slot)
        return;
    if (m_config.mode == BattleMode::PartyDungeon &&
        (!slot->connected || !slot->ready || slot->startDelivery != StartDelivery::Sent))
        return;
    // 快照序列化代价高：同一槽位冷却期内的重复请求忽略，客户端对账仍不一致时会在冷却后再次请求。
    const std::uint64_t now = m_authority->currentFrame();
    if (slot->hasResynced && now < slot->lastResyncFrame + kResyncCooldownFrames)
        return;
    slot->hasResynced     = true;
    slot->lastResyncFrame = now;
    sendWorldSnapshot(sessionId);
}

void BattleRoom::sendWorldSnapshot(std::uint32_t sessionId)
{
    const auto* slot = findSlot(sessionId);
    m_authority->rebaseSlot(static_cast<std::uint32_t>(slot->slot));
    std::string world;
    m_authority->serializeWorld(world);

    PB::Battle::BattleSnapshotPush push;
    push.set_battle_id(m_config.battleId);
    push.set_frame(static_cast<std::uint32_t>(m_authority->currentFrame()));
    push.set_world(world);
    push.set_server_time_ms(m_startServerTimeMs + static_cast<std::uint64_t>(m_elapsedMs));
    m_sender.sendSnapshot(sessionId, push);
}

void BattleRoom::handleLeave(std::uint32_t sessionId, const PB::Battle::BattleLeaveReq& req)
{
    if (m_state == State::Ended)
        return;
    if (req.battle_id() != m_config.battleId)
        return;
    if (!findSlot(sessionId))
        return;
    if (m_config.mode == BattleMode::PartyDungeon)
    {
        spdlog::warn("BattleRoom {}: ignored client leave for party dungeon session {}; Game owns party leave",
                     m_config.battleId, sessionId);
        return;
    }

    spdlog::info("BattleRoom {}: session {} surrendered", m_config.battleId, sessionId);
    end(BattleEndReason::Surrender, opponentCamp(sessionId));
}

PartyMemberRemovalCode BattleRoom::removePartyMember(std::uint64_t partyDungeonId, std::int64_t playerId,
                                                     std::uint32_t originalSessionId)
{
    if (m_config.mode != BattleMode::PartyDungeon || partyDungeonId == 0 ||
        partyDungeonId != m_config.partyDungeonId || playerId <= 0 || originalSessionId == 0)
        return PartyMemberRemovalCode::InvalidMember;

    const auto slot = std::find_if(m_config.players.begin(), m_config.players.end(), [&](const PlayerSlot& player) {
        return player.playerId == playerId;
    });
    if (slot == m_config.players.end() || slot->sessionId != originalSessionId)
        return PartyMemberRemovalCode::InvalidMember;
    if (std::find(m_departedPartySlots.begin(), m_departedPartySlots.end(), slot->slot) !=
        m_departedPartySlots.end())
        return PartyMemberRemovalCode::Accepted;
    if (m_state == State::Ended)
        return PartyMemberRemovalCode::BattleEnded;
    if (!queuePartyParticipantRemoval(*slot))
        return PartyMemberRemovalCode::CommandRejected;

    spdlog::info("BattleRoom {}: Game removed party player {} from slot {}", m_config.battleId, playerId,
                 slot->slot);
    return PartyMemberRemovalCode::Accepted;
}

bool BattleRoom::queuePartyParticipantRemoval(PlayerSlot& slot)
{
    const auto slotId = static_cast<std::uint32_t>(slot.slot);
    if (!m_authority->submitSystem(m_authority->currentFrame() + 1,
                                   mugen::sim::RemoveParticipantCommand{slotId}))
        return false;

    m_authority->releaseSlot(slotId);
    m_departedPartySlots.push_back(slot.slot);
    slot.connected = false;
    slot.ready = false;
    slot.startDelivery = StartDelivery::Initial;
    slot.disconnectedSeconds = 0.0f;
    return true;
}

bool BattleRoom::partyMemberDeparted(std::uint32_t sessionId) const
{
    if (m_config.mode != BattleMode::PartyDungeon)
        return false;
    const auto* slot = findSlot(sessionId);
    return slot && std::find(m_departedPartySlots.begin(), m_departedPartySlots.end(), slot->slot) !=
                       m_departedPartySlots.end();
}

void BattleRoom::handleRevive(std::uint32_t sessionId, const PB::Battle::BattleReviveReq& req)
{
    if (m_state != State::Running || m_config.mode != BattleMode::PartyDungeon ||
        req.battle_id() != m_config.battleId)
        return;
    const auto* slot = findSlot(sessionId);
    if (!slot || !slot->connected || !slot->ready || slot->startDelivery != StartDelivery::Sent)
        return;
    const auto& world = m_authority->world();
    if (!mugen::sim::view::readBattleRoom(world, {}).reviving || !mugen::sim::room::rules::canRevive(world))
        return;
    // 同帧多名队员的请求由房间导演合并为一次共用预算消耗。
    m_authority->submitSystem(m_authority->currentFrame() + 1,
                              mugen::sim::ReviveCommand{static_cast<std::uint32_t>(slot->slot)});
}

void BattleRoom::setSessionOnline(std::uint32_t sessionId, bool online)
{
    auto* slot = findSlot(sessionId);
    if (!slot)
        return;
    if (partyMemberDeparted(sessionId))
        return;
    if (online)
    {
        if (m_config.mode == BattleMode::PartyDungeon && m_state == State::Running)
            return;
        slot->connected = true;
        slot->disconnectedSeconds = 0.0f;
        return;
    }
    if (!slot->connected)
        return;
    if (m_config.mode == BattleMode::PartyDungeon)
    {
        spdlog::info("BattleRoom {}: party session {} disconnected; removing participant", m_config.battleId,
                     sessionId);
        if (!queuePartyParticipantRemoval(*slot))
            spdlog::error("BattleRoom {}: failed to queue disconnect removal for slot {}", m_config.battleId,
                          slot->slot);
        return;
    }
    slot->connected = false;
    if (m_state == State::Running)
        m_authority->releaseSlot(static_cast<std::uint32_t>(slot->slot));
    slot->disconnectedSeconds = 0.0f;
    spdlog::info("BattleRoom {}: slot {} offline", m_config.battleId, slot->slot);
}

RejoinResult BattleRoom::rejoin(std::int64_t playerId, std::uint32_t newSessionId, std::uint32_t& oldSessionId)
{
    if (m_state == State::Ended)
        return RejoinResult::Ended;
    if (m_config.mode == BattleMode::PartyDungeon)
        return RejoinResult::NoPlayer;
    for (auto& p : m_config.players)
    {
        if (p.playerId != playerId)
            continue;
        oldSessionId        = p.sessionId;
        p.sessionId         = newSessionId;
        p.connected         = true;
        p.disconnectedSeconds = 0.0f;
        p.ready             = false;
        p.startDelivery     = StartDelivery::Resume;
        p.echoClientTimeMs  = 0;
        p.hasResynced       = false;
        spdlog::info("BattleRoom {}: slot {} rejoined with session {} (was {})",
                     m_config.battleId, p.slot, newSessionId, oldSessionId);
        return RejoinResult::Ok;
    }
    return RejoinResult::NoPlayer;
}

void BattleRoom::tick(float dt)
{
    if (m_state == State::Ended)
    {
        tickEnded(dt);
        return;
    }

    if (m_state == State::WaitingReady)
    {
        tickWaitingReady(dt);
        return;
    }

    // PartyDungeon 断线时已排入成员移除命令，只有 Duel 等待重连。
    if (m_config.mode == BattleMode::Duel && tickDuelDisconnects(dt))
        return;

    std::vector<ConfirmedFrame> stepped;
    const PveResult pveResult = advanceFixedFrames(dt, stepped);
    // 客户端必须先收到最终确认帧，才能在 BattleEndPush 到达前推进到结束帧。
    broadcastTickUpdates(stepped);
    resolveOutcome(pveResult);
}

void BattleRoom::tickEnded(float dt)
{
    m_endedSeconds += dt;
}

void BattleRoom::tickWaitingReady(float dt)
{
    m_waitingSeconds += dt;

    bool allReady = !m_config.players.empty();
    bool anyReady = false;
    for (const auto& p : m_config.players)
    {
        if (m_config.mode == BattleMode::PartyDungeon &&
            std::find(m_departedPartySlots.begin(), m_departedPartySlots.end(), p.slot) !=
                m_departedPartySlots.end())
            continue;
        if (p.ready && (m_config.mode == BattleMode::Duel || p.connected))
            anyReady = true;
        else
            allReady = false;
    }

    if (allReady && (m_config.mode == BattleMode::Duel || anyReady))
    {
        start();
        return;
    }
    if (m_waitingSeconds >= kReadyTimeoutSeconds)
    {
        if (m_config.mode == BattleMode::Duel && anyReady)
            start();
        else if (m_config.mode == BattleMode::PartyDungeon)
            end(BattleEndReason::Abort, 0, PveResult::Aborted);
        else
            end(BattleEndReason::Abort, 0);
    }
}

bool BattleRoom::tickDuelDisconnects(float dt)
{
    for (auto& p : m_config.players)
    {
        if (p.connected)
            continue;
        p.disconnectedSeconds += dt;
        if (p.disconnectedSeconds >= m_config.reconnectGraceSeconds)
        {
            spdlog::warn("BattleRoom {}: session {} did not return within {}s, forfeit",
                         m_config.battleId, p.sessionId, m_config.reconnectGraceSeconds);
            end(BattleEndReason::Disconnect, opponentCamp(p.sessionId));
            return true;
        }
    }
    return false;
}

PveResult BattleRoom::advanceFixedFrames(float dt, std::vector<ConfirmedFrame>& stepped)
{
    // 固定 dt 累加决定目标帧，单次追帧封顶后保留余量。
    m_elapsedMs += static_cast<double>(dt) * 1000.0;
    const std::uint64_t targetFrame =
        static_cast<std::uint64_t>(m_elapsedMs / static_cast<double>(kBattleFrameMs));

    std::uint32_t catchUp = 0;
    PveResult pveResult = PveResult::None;
    // 产出结果的那一帧即为最后一帧，之后不再推进。
    while (!m_authority->outcome() && pveResult == PveResult::None &&
           m_authority->currentFrame() < targetFrame && catchUp < kMaxCatchUpFrames)
    {
        const auto& confirmed = m_authority->step();
        stepped.push_back({confirmed.frame, mugen::sim::net::encodeFrameInput(confirmed)});
        ++catchUp;
        pveResult = authoritativePveResult();
    }
    return pveResult;
}

void BattleRoom::broadcastTickUpdates(const std::vector<ConfirmedFrame>& stepped)
{
    // 收集自上次广播以来的新哈希（哈希表只保留最近窗口，从上次位置之后开始取）。
    std::vector<std::pair<std::uint64_t, std::uint64_t>> newHashes;
    const auto& hashes = m_authority->hashes();
    for (auto it = hashes.upper_bound(m_lastSentHashFrame); it != hashes.end(); ++it)
    {
        newHashes.emplace_back(it->first, it->second);
        m_lastSentHashFrame = it->first;
    }

    if (!stepped.empty() || !newHashes.empty())
        broadcastFrames(stepped, newHashes);
}

void BattleRoom::resolveOutcome(PveResult pveResult)
{
    if (auto outcome = m_authority->outcome())
    {
        const BattleEndReason reason = outcome->reason == mugen::sim::PvpRoundEndReason::Ko
                                           ? BattleEndReason::Ko
                                           : BattleEndReason::Timeout;
        end(reason, outcome->winnerCamp);
    }
    else if (pveResult != PveResult::None)
    {
        const BattleEndReason reason = pveResult == PveResult::Victory ? BattleEndReason::Ko
                                                                       : BattleEndReason::Abort;
        end(reason, 0, pveResult);
    }
}

void BattleRoom::broadcastFrames(const std::vector<ConfirmedFrame>& stepped,
                                 const std::vector<std::pair<std::uint64_t, std::uint64_t>>& newHashes)
{
    const std::uint64_t serverTimeMs = m_startServerTimeMs + static_cast<std::uint64_t>(m_elapsedMs);
    for (auto& p : m_config.players)
    {
        // 断线或尚未收到开始参数的会话不发帧；重连后由快照复位，之后的帧才有意义。
        if (!p.connected || p.startDelivery != StartDelivery::Sent)
            continue;
        PB::Battle::BattleFramesPush push;
        push.set_battle_id(m_config.battleId);
        push.set_server_frame(static_cast<std::uint32_t>(m_authority->currentFrame()));
        push.set_server_time_ms(serverTimeMs);
        for (const auto& confirmed : stepped)
        {
            auto* frame = push.add_frames();
            frame->set_frame(static_cast<std::uint32_t>(confirmed.frame));
            frame->set_input(confirmed.encoded);
        }
        for (const auto& [frame, hash] : newHashes)
        {
            auto* h = push.add_hashes();
            h->set_frame(static_cast<std::uint32_t>(frame));
            h->set_hash(hash);
        }
        // 本槽位的输入到达反馈：客户端据此测 RTT、自适应输入领先量。
        const auto slotIndex = static_cast<std::uint32_t>(p.slot);
        const auto& inputStats = m_authority->inputStats(slotIndex);
        push.set_late_inputs(inputStats.lateInputs);
        if (inputStats.windowSamples > 0)
        {
            push.set_input_slack_min(inputStats.windowMinSlack);
            push.set_input_slack_frame(static_cast<std::uint32_t>(inputStats.windowMinFrame));
            push.set_input_slack_samples(inputStats.windowSamples);
            m_authority->resetSlackWindow(slotIndex);
        }
        if (p.echoClientTimeMs != 0)
        {
            push.set_echo_client_time_ms(p.echoClientTimeMs);
            p.echoClientTimeMs = 0;
        }
        m_sender.sendFrames(p.sessionId, push);
    }
}

void BattleRoom::start()
{
    m_state             = State::Running;
    m_startServerTimeMs = nowMs();
    for (auto& p : m_config.players)
    {
        // 等待就绪期间已断线的槽位：开局即待机。
        if (!p.connected)
            m_authority->releaseSlot(static_cast<std::uint32_t>(p.slot));
        if (m_config.mode == BattleMode::PartyDungeon &&
            std::find(m_departedPartySlots.begin(), m_departedPartySlots.end(), p.slot) !=
                m_departedPartySlots.end())
            continue;
        if (m_config.mode == BattleMode::PartyDungeon && !p.connected)
            continue;
        deliverStart(p);
    }
    spdlog::info("BattleRoom {} started with {} slots", m_config.battleId, m_config.players.size());
}

void BattleRoom::deliverStart(PlayerSlot& slot)
{
    if (slot.startDelivery == StartDelivery::Sent)
        return;
    if (!slot.ready)
    {
        // 错过首次开局的会话也需要在迟到 Ready 时从权威快照接续。
        slot.startDelivery = StartDelivery::Resume;
        return;
    }

    const bool resume = slot.startDelivery == StartDelivery::Resume;
    slot.startDelivery = StartDelivery::Sent;
    m_sender.sendStart(slot.sessionId, makeStartPush(slot, resume));
    if (resume)
    {
        sendWorldSnapshot(slot.sessionId);
        spdlog::info("BattleRoom {}: slot {} synced from frame {}",
                     m_config.battleId, slot.slot, m_authority->currentFrame());
    }
}

void BattleRoom::end(BattleEndReason reason, int32_t winnerCamp, PveResult pveResult)
{
    if (m_state == State::Ended)
        return;
    m_state        = State::Ended;
    m_endedSeconds = 0.0f;
    if (m_onEnded)
        m_onEnded(battleId());
    pushEnd(reason, winnerCamp, pveResult);
    spdlog::info("BattleRoom {} ended reason={} winner_camp={}",
                 m_config.battleId,
                 static_cast<int32_t>(reason),
                 winnerCamp);
}

PB::Battle::BattleStartPush BattleRoom::makeStartPush(const PlayerSlot& slot, bool resume) const
{
    PB::Battle::BattleStartPush push;
    push.set_battle_id(m_config.battleId);
    push.set_local_slot(static_cast<std::uint32_t>(slot.slot));
    push.set_slot_count(static_cast<std::uint32_t>(m_config.players.size()));
    push.set_setup(mugen::sim::net::encodeWorldSetup(m_setup));
    push.set_start_server_time_ms(m_startServerTimeMs);
    push.set_frame_ms(kBattleFrameMs);
    push.set_input_delay_frames(kInputDelayFrames);
    push.set_resume(resume);
    for (const auto& p : m_config.players)
    {
        auto* info = push.add_players();
        info->set_slot(static_cast<std::uint32_t>(p.slot));
        info->set_player_id(p.playerId);
        info->set_name(p.name);
        info->set_class_id(p.classId);
        info->set_camp(p.camp);
        *info->mutable_appearance() = p.appearance;
    }
    return push;
}

void BattleRoom::pushEnd(BattleEndReason reason, int32_t winnerCamp, PveResult pveResult)
{
    const std::uint32_t endFrame =
        m_authority ? static_cast<std::uint32_t>(m_authority->currentFrame()) : 0;

    PB::Battle::BattleEndPush endPush;
    endPush.set_battle_id(m_config.battleId);
    endPush.set_winner_camp(winnerCamp);
    endPush.set_reason(static_cast<std::int32_t>(reason));
    endPush.set_end_frame(endFrame);
    for (const auto& p : m_config.players)
    {
        auto* result = endPush.add_players();
        result->set_player_id(p.playerId);
        result->set_slot(p.slot);
        result->set_camp(p.camp);
        result->set_win(m_config.mode == BattleMode::PartyDungeon ? pveResult == PveResult::Victory
                                                                  : winnerCamp != 0 && p.camp == winnerCamp);
    }
    for (const auto& p : m_config.players)
        if (m_config.mode != BattleMode::PartyDungeon || p.connected)
            m_sender.sendEnd(p.sessionId, endPush);

    PB::BattleInternal::BattleResultReq result;
    result.set_battle_id(m_config.battleId);
    result.set_winner_camp(winnerCamp);
    result.set_reason(static_cast<std::int32_t>(reason));
    result.set_end_frame(endFrame);
    result.set_mode(static_cast<PB::BattleInternal::BattleMode>(m_config.mode));
    result.set_copy_id(m_config.copyId);
    result.set_party_dungeon_id(m_config.partyDungeonId);
    result.set_pve_result(static_cast<PB::BattleInternal::PveResult>(pveResult));
    for (const auto& p : m_config.players)
    {
        auto* pr = result.add_players();
        pr->set_player_id(p.playerId);
        pr->set_slot(p.slot);
        pr->set_camp(p.camp);
        pr->set_win(m_config.mode == BattleMode::PartyDungeon ? pveResult == PveResult::Victory
                                                               : winnerCamp != 0 && p.camp == winnerCamp);
    }
    m_sender.sendResult(result);
}

PveResult BattleRoom::authoritativePveResult() const
{
    if (m_config.mode != BattleMode::PartyDungeon)
        return PveResult::None;

    const auto& room = m_authority->world().ecs().singleton<mugen::sim::RoomState>();
    if (room.failure)
        return PveResult::Failure;
    if (m_authority->world().ecs().singleton<mugen::sim::PlayerSlots>().entities.empty())
        return PveResult::Aborted;
    if (room.victory && room.roomType == mugen::EnumRoomType::FinalBoss &&
        finalBossAutoPickComplete(m_authority->world()))
        return PveResult::Victory;
    if (room.returnToTown)
        return PveResult::Aborted;
    return PveResult::None;
}

int32_t BattleRoom::opponentCamp(std::uint32_t leavingSession) const
{
    for (const auto& p : m_config.players)
        if (p.sessionId != leavingSession)
            return p.camp;
    return 0;
}

PlayerSlot* BattleRoom::findSlot(std::uint32_t sessionId)
{
    for (auto& p : m_config.players)
        if (p.sessionId == sessionId)
            return &p;
    return nullptr;
}

const PlayerSlot* BattleRoom::findSlot(std::uint32_t sessionId) const
{
    for (const auto& p : m_config.players)
        if (p.sessionId == sessionId)
            return &p;
    return nullptr;
}

std::uint64_t BattleRoom::nowMs()
{
    return static_cast<std::uint64_t>(
        std::chrono::duration_cast<std::chrono::milliseconds>(
            std::chrono::steady_clock::now().time_since_epoch())
            .count());
}

}  // namespace battle
