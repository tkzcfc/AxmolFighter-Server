#pragma once

#include "battle/BattleRoom.h"
#include "battle/IBattleSender.h"

#include <cstdint>
#include <memory>
#include <string_view>
#include <unordered_map>
#include <vector>

namespace battle
{

// 管理本服所有战斗房间，负责 battle_id / session 路由与容量控制。
class BattleRoomManager
{
public:
    explicit BattleRoomManager(std::uint32_t maxRooms = 100, std::uint32_t maxSessions = 200);
    // 独占的房间在结束回调中引用本管理器，管理器地址必须固定。
    BattleRoomManager(const BattleRoomManager&) = delete;
    BattleRoomManager& operator=(const BattleRoomManager&) = delete;
    BattleRoomManager(BattleRoomManager&&) = delete;
    BattleRoomManager& operator=(BattleRoomManager&&) = delete;

    // 创建房间并登记会话路由。battle_id 为 0 / 已存在、房间数或会话数超容量、会话已在其他战斗中、
    // 或参数未通过 BattleRoom::create 校验时不创建，返回对应原因。
    CreateRoomResult createRoom(IBattleSender& sender, const BattleRoomConfig& config,
                                BattleRoom::VictoryClock clock = game::victoryClockNowMs);
    // 受控适配器专用。传入独立读回的开局，仍须独占消费；不从普通 Create 或环境变量选择。
    CreateRoomResult createIsolated(IBattleSender& sender, std::string_view opening, const phase_one::Runtime& runtime,
                                    std::shared_ptr<phase_one::Authority> authority,
                                    std::shared_ptr<phase_one::ResultStorePort> store);
    // 普通房直接撤销；已消费的隔离开局释放路由后仍需保留中止原件。
    CancelRoomResult cancelRoom(std::uint32_t battleId);
    BattleRoom* findRoom(std::uint32_t battleId);
    BattleRoom* findRoomBySession(std::uint32_t sessionId);
    // 对可解析的跨服请求始终回显全部原始关联字段，包括未授权和未知意图。
    static PB::BattleInternal::BattleRemovePartyMemberResp handlePartyRemoval(
        std::uint32_t serviceId, const PB::BattleInternal::BattleRemovePartyMemberReq& request,
        BattleRoomManager* manager);
    // Game 已校验 party/run 后，请求 Battle 将建房时的成员与原 session 移出当前地图。
    PartyMemberRemovalCode removePartyMember(std::uint32_t battleId, std::uint64_t partyDungeonId,
                                             std::int64_t playerId, std::uint32_t originalSessionId,
                                             PB::Types::PartyDepartureIntent intent);
    // 转发 session 状态；party disconnect 一旦被权威移除就释放其旧 session 路由。
    void setSessionOnline(std::uint32_t sessionId, bool online);
    // 玩家用新会话重新接入进行中的战斗：改绑槽位并更新 session 路由。
    RejoinResult rejoin(std::uint32_t battleId, std::int64_t playerId, std::uint32_t newSessionId);

    void tickAll(float dt);
    // 清理已结束且超过销毁宽限的房间。
    void collectGarbage();

    std::size_t roomCount() const { return m_rooms.size(); }
    std::uint32_t activeSessionCount() const
    {
        return static_cast<std::uint32_t>(m_sessionToRoom.size());
    }
    bool canAcceptSession() const;

private:
    CreateRoomResult preflight(const BattleRoomConfig& config);
    CreateRoomResult publish(const BattleRoomConfig& config, std::unique_ptr<BattleRoom> room);
    void releaseRoomRoutes(std::uint32_t battleId);
    void releaseSessionRoute(std::uint32_t battleId, std::uint32_t sessionId);

    std::uint32_t m_maxRooms;
    std::uint32_t m_maxSessions;
    bool m_ticking = false;
    // 只推进本批开始时的房间；取消时剔除旧 ID，允许同 ID 立即建新局。
    std::vector<std::uint32_t> m_tickIds;
    // 仅活跃路由占用会话容量；结束宽限期内房间仍占用 battle_id 和房间容量。
    std::unordered_map<std::uint32_t, std::uint32_t> m_sessionToRoom;
    std::unordered_map<std::uint32_t, std::unique_ptr<BattleRoom>> m_rooms;
};

}  // namespace battle
