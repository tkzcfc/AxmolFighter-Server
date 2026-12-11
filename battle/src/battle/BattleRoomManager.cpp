#include "battle/BattleRoomManager.h"

#include <spdlog/spdlog.h>

#include <vector>

namespace battle
{

BattleRoomManager::BattleRoomManager(std::uint32_t maxRooms, std::uint32_t maxSessions)
    : m_maxRooms(maxRooms), m_maxSessions(maxSessions)
{
}

CreateRoomResult BattleRoomManager::createRoom(IBattleSender& sender, const BattleRoomConfig& config)
{
    if (config.battleId == 0)
    {
        spdlog::error("BattleRoomManager: rejected battle id 0");
        return CreateRoomResult::InvalidBattleId;
    }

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

    auto room = BattleRoom::create(sender, config);
    if (!room)
        return CreateRoomResult::Rejected;

    for (const auto& p : config.players)
        m_sessionToRoom[p.sessionId] = config.battleId;

    m_rooms.emplace(config.battleId, std::move(room));
    spdlog::info("BattleRoomManager: room {} created", config.battleId);
    return CreateRoomResult::Ok;
}

CancelRoomResult BattleRoomManager::cancelRoom(std::uint32_t battleId)
{
    const auto room = m_rooms.find(battleId);
    if (room == m_rooms.end())
        return CancelRoomResult::NoBattle;
    if (!room->second->waitingReady())
        return CancelRoomResult::NotWaitingReady;

    for (auto it = m_sessionToRoom.begin(); it != m_sessionToRoom.end();)
    {
        if (it->second == battleId)
            it = m_sessionToRoom.erase(it);
        else
            ++it;
    }
    m_rooms.erase(room);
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

PartyMemberRemovalCode BattleRoomManager::removePartyMember(std::uint32_t battleId, std::uint64_t partyDungeonId,
                                                            std::int64_t playerId,
                                                            std::uint32_t originalSessionId)
{
    auto* room = findRoom(battleId);
    if (!room)
        return PartyMemberRemovalCode::BattleNotFound;

    const auto result = room->removePartyMember(partyDungeonId, playerId, originalSessionId);
    if (result == PartyMemberRemovalCode::Accepted)
    {
        const auto route = m_sessionToRoom.find(originalSessionId);
        if (route != m_sessionToRoom.end() && route->second == battleId)
            m_sessionToRoom.erase(route);
    }
    return result;
}

void BattleRoomManager::setSessionOnline(std::uint32_t sessionId, bool online)
{
    const auto route = m_sessionToRoom.find(sessionId);
    if (route == m_sessionToRoom.end())
        return;
    auto* room = findRoom(route->second);
    if (!room)
        return;

    room->setSessionOnline(sessionId, online);
    if (!online && room->partyMemberDeparted(sessionId))
    {
        const auto current = m_sessionToRoom.find(sessionId);
        if (current != m_sessionToRoom.end() && current->second == room->battleId())
            m_sessionToRoom.erase(current);
    }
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
        m_sessionToRoom.erase(oldSessionId);
    m_sessionToRoom[newSessionId] = battleId;
    return result;
}

void BattleRoomManager::tickAll(float dt)
{
    for (auto& [_, room] : m_rooms)
        room->tick(dt);
}

void BattleRoomManager::collectGarbage()
{
    std::vector<std::uint32_t> toErase;
    for (auto& [battleId, room] : m_rooms)
        if (room->finished() && room->endedSeconds() >= kEndDestroySeconds)
            toErase.push_back(battleId);

    for (const auto battleId : toErase)
    {
        for (auto it = m_sessionToRoom.begin(); it != m_sessionToRoom.end();)
        {
            if (it->second == battleId)
                it = m_sessionToRoom.erase(it);
            else
                ++it;
        }
        m_rooms.erase(battleId);
        spdlog::info("BattleRoomManager: room {} destroyed", battleId);
    }
}

bool BattleRoomManager::canAcceptSession() const
{
    return m_rooms.size() < m_maxRooms && activeSessionCount() < m_maxSessions;
}

}  // namespace battle
