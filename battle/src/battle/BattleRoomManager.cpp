#include "battle/BattleRoomManager.h"
#include "framework/Protocol.h"

#include <spdlog/spdlog.h>

#include <algorithm>
#include <utility>

namespace battle
{

BattleRoomManager::BattleRoomManager(std::uint32_t maxRooms, std::uint32_t maxSessions)
    : m_maxRooms(maxRooms), m_maxSessions(maxSessions)
{
}

CreateRoomResult BattleRoomManager::createRoom(IBattleSender& sender, const BattleRoomConfig& config,
                                                BattleRoom::VictoryClock clock)
{
    if (config.battleId == 0)
    {
        spdlog::error("BattleRoomManager: rejected battle id 0");
        return CreateRoomResult::InvalidBattleId;
    }

    // 恢复调度时新建房可能先于下一次 tick，先让原局释放已到期的会话。
    for (const auto& player : config.players)
        if (auto* previous = findRoomBySession(player.sessionId))
            previous->settleExpiredVictory();

    // 重复 battle_id 不复用已有房间：调用方会误以为本次的会话已登记。
    if (m_rooms.contains(config.battleId))
    {
        spdlog::error("BattleRoomManager: rejected duplicate battle {}", config.battleId);
        return CreateRoomResult::DuplicateBattle;
    }

    if (!validateBattleModeAndCopy(config))
        return CreateRoomResult::Rejected;

    if (m_rooms.size() >= m_maxRooms)
    {
        spdlog::warn("Max battle count reached: {}/{}", m_rooms.size(), m_maxRooms);
        return CreateRoomResult::RoomLimit;
    }

    if (activeSessionCount() + config.players.size() > m_maxSessions)
    {
        spdlog::warn("Max session count reached: {} + {} > {}", activeSessionCount(), config.players.size(),
                     m_maxSessions);
        return CreateRoomResult::SessionLimit;
    }

    // 会话已路由到另一场战斗时拒绝，否则会覆盖那场战斗的路由。
    for (const auto& p : config.players)
    {
        if (const auto it = m_sessionToRoom.find(p.sessionId); it != m_sessionToRoom.end())
        {
            spdlog::error("BattleRoomManager: battle {} rejected session {} already in battle {}", config.battleId,
                          p.sessionId, it->second);
            return CreateRoomResult::SessionInUse;
        }
    }

    auto room = BattleRoom::createAfterModeAndCopyCheck(sender, config, [this](std::uint32_t battleId) {
        releaseRoomRoutes(battleId);
    }, std::move(clock));
    if (!room)
        return CreateRoomResult::Rejected;

    for (const auto& p : config.players)
        m_sessionToRoom[p.sessionId] = config.battleId;

    m_rooms.emplace(config.battleId, std::move(room));
    spdlog::info("BattleRoomManager: room {} created", config.battleId);
    return CreateRoomResult::Ok;
}

void BattleRoomManager::releaseRoomRoutes(std::uint32_t battleId)
{
    // 以当前路由归属为准，初始名单中的会话可能已离场并加入其他房间。
    std::erase_if(m_sessionToRoom, [battleId](const auto& route) { return route.second == battleId; });
}

void BattleRoomManager::releaseSessionRoute(std::uint32_t battleId, std::uint32_t sessionId)
{
    const auto route = m_sessionToRoom.find(sessionId);
    if (route != m_sessionToRoom.end() && route->second == battleId)
        m_sessionToRoom.erase(route);
}

CancelRoomResult BattleRoomManager::cancelRoom(std::uint32_t battleId)
{
    auto* room = findRoom(battleId);
    if (!room)
        return CancelRoomResult::NoBattle;
    if (room->settleExpiredVictory() || !room->waitingReady())
        return CancelRoomResult::NotWaitingReady;

    releaseRoomRoutes(battleId);
    if (m_ticking)
        std::replace(m_tickIds.begin(), m_tickIds.end(), battleId, std::uint32_t{0});
    m_rooms.erase(battleId);
    spdlog::info("BattleRoomManager: room {} cancelled", battleId);
    return CancelRoomResult::Ok;
}

BattleRoom* BattleRoomManager::findRoom(std::uint32_t battleId)
{
    auto it = m_rooms.find(battleId);
    return it != m_rooms.end() ? it->second.get() : nullptr;
}

BattleRoom* BattleRoomManager::findRoomBySession(std::uint32_t sessionId)
{
    auto it = m_sessionToRoom.find(sessionId);
    if (it == m_sessionToRoom.end())
        return nullptr;
    return findRoom(it->second);
}

PB::BattleInternal::BattleRemovePartyMemberResp BattleRoomManager::handlePartyRemoval(
    std::uint32_t serviceId, const PB::BattleInternal::BattleRemovePartyMemberReq& request,
    BattleRoomManager* manager)
{
    PB::BattleInternal::BattleRemovePartyMemberResp response;
    response.set_battle_id(request.battle_id());
    response.set_party_dungeon_id(request.party_dungeon_id());
    response.set_player_id(request.player_id());
    response.set_session_id(request.session_id());
    response.set_intent(request.intent());
    const auto code = serviceId == kServiceIdGame
        ? manager->removePartyMember(request.battle_id(), request.party_dungeon_id(), request.player_id(),
                                     request.session_id(), request.intent())
        : PartyMemberRemovalCode::Unauthorized;
    response.set_code(static_cast<std::int32_t>(code));
    return response;
}

PartyMemberRemovalCode BattleRoomManager::removePartyMember(std::uint32_t battleId, std::uint64_t partyDungeonId,
                                                            std::int64_t playerId,
                                                            std::uint32_t originalSessionId,
                                                            PB::Types::PartyDepartureIntent intent)
{
    auto* room = findRoom(battleId);
    if (!room)
        return PartyMemberRemovalCode::BattleNotFound;

    const auto result = room->removePartyMember(partyDungeonId, playerId, originalSessionId, intent);
    if (result == PartyMemberRemovalCode::Accepted)
        releaseSessionRoute(battleId, originalSessionId);
    return result;
}

void BattleRoomManager::setSessionOnline(std::uint32_t sessionId, bool online)
{
    auto* room = findRoomBySession(sessionId);
    if (!room)
        return;

    room->setSessionOnline(sessionId, online);
    if (!online && room->partyMemberDeparted(sessionId))
        releaseSessionRoute(room->battleId(), sessionId);
}

RejoinResult BattleRoomManager::rejoin(std::uint32_t battleId, std::int64_t playerId, std::uint32_t newSessionId)
{
    auto* room = findRoom(battleId);
    if (!room)
        return RejoinResult::NoBattle;

    std::uint32_t oldSessionId = 0;
    const auto result = room->rejoin(playerId, newSessionId, oldSessionId);
    if (result != RejoinResult::Ok)
        return result;

    // 旧会话的路由移除：之后它迟到的离线通知不再影响该槽位。
    if (oldSessionId != newSessionId)
        releaseSessionRoute(battleId, oldSessionId);
    m_sessionToRoom[newSessionId] = battleId;
    return result;
}

void BattleRoomManager::tickAll(float dt)
{
    // 结束回调释放路由后可同步创建新局，不能跨回调持有哈希表迭代器或推进新局。
    if (m_ticking)
        return;
    m_ticking = true;
    m_tickIds.reserve(m_rooms.size());
    for (const auto& [id, room] : m_rooms)
        m_tickIds.push_back(id);
    for (const auto id : m_tickIds)
        if (id != 0)
            m_rooms.at(id)->tick(dt);
    m_tickIds.clear();
    m_ticking = false;
}

void BattleRoomManager::collectGarbage()
{
    if (m_ticking)
        return;
    std::vector<std::uint32_t> toErase;
    for (auto& [battleId, room] : m_rooms)
        if (room->finished() && room->endedSeconds() >= kEndDestroySeconds)
            toErase.push_back(battleId);

    for (const auto battleId : toErase)
    {
        m_rooms.erase(battleId);
        spdlog::info("BattleRoomManager: room {} destroyed", battleId);
    }
}

bool BattleRoomManager::canAcceptSession() const
{
    return m_rooms.size() < m_maxRooms && activeSessionCount() < m_maxSessions;
}

}  // namespace battle
