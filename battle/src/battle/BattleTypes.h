#pragma once

#include "game_battle.pb.h"
#include "mugen/conf/tables/ProfessionSkillAccessTables.h"
#include "mugen/sim/WorldSetup.h"

#include <cstdint>
#include <cstddef>
#include <optional>
#include <string>
#include <vector>

namespace battle
{

// 服务器层战斗结束原因。前两项与 mugen::sim::PvpRoundEndReason 数值对齐；
// 后三项是投降、断线和未开局或组队副本主动中止。
enum class BattleEndReason : int32_t
{
    // 一方阵营被清空（对齐 PvpRoundEndReason::Ko）。
    Ko = 0,
    // 限时到达（对齐 PvpRoundEndReason::Timeout）。
    Timeout = 1,
    // 客户端 BattleLeaveReq 投降。
    Surrender = 2,
    // 玩家断线超时判负。
    Disconnect = 3,
    // 未开局或组队副本主动中止。
    Abort = 4,
};

// BattleCreateReq 的模式。Duel 是 protobuf 的默认值，保持既有请求语义。
enum class BattleMode : int32_t
{
    Duel = 0,
    PartyDungeon = 1,
};

// 仅组队副本结算使用；Duel 通过 winnerCamp / reason 表达结果。
enum class PveResult : int32_t
{
    None = 0,
    Victory = 1,
    Failure = 2,
    Aborted = 3,
};

// 原席位在判胜帧的个人资格证据；与团体结果的 win 无关。
struct PartyVictorySeatEvidence
{
    std::int64_t playerId;
    std::int64_t characterId;
    std::int32_t slot;
    bool presentAtLock;

    bool operator==(const PartyVictorySeatEvidence&) const = default;
};

// 仅在终房胜利被权威帧确认时产生，按建房原序保留全部席位。
struct PartyVictoryEvidence
{
    std::uint64_t lockFrame;
    std::vector<PartyVictorySeatEvidence> seats;

    bool operator==(const PartyVictoryEvidence&) const = default;
};

// 广播与墙钟调度沿用整数毫秒间隔；从共享模拟帧时长截断以保持现有节奏。
inline constexpr std::uint32_t kBattleFrameMs = static_cast<std::uint32_t>(mugen::sim::kLogicDtMs.toInt());
// 客户端输入领先量（BattleStartPush.input_delay_frames）的初始值与建议下限；客户端会按
// 服务器反馈的输入到达富余帧数自适应调大，上限由 mugen::sim::net::kMaxInputLead 约束。
inline constexpr std::uint32_t kInputDelayFrames = 4;
// 等待全部槽位 BattleReadyReq 的超时秒数。
inline constexpr float kReadyTimeoutSeconds = 20.0f;
// 合作副本必须由两至四名真人玩家共同入座。
inline constexpr std::size_t kMinPartyDungeonPlayers = 1;
inline constexpr std::size_t kMaxPartyDungeonPlayers = 4;
// 玩家断线后允许重连的默认宽限秒数（可由 battle.toml 的 reconnect_grace_seconds 覆盖）。
inline constexpr float kDefaultReconnectGraceSeconds = 60.0f;
// 结束后销毁房间的宽限秒数。
inline constexpr float kEndDestroySeconds = 3.0f;
// 单次 tick 追赶帧数上限。
inline constexpr std::uint32_t kMaxCatchUpFrames = 5;
// 单条 BattleInputPush 最多对账的客户端哈希条数；客户端正常每条只带新增的 1~2 条，超出部分忽略。
inline constexpr int kMaxClientHashesPerPush = 4;
// 同一槽位两次 BattleResyncReq 之间的最小间隔（权威帧数，约 1 秒）；间隔内的请求忽略，防止快照序列化被刷爆。
inline constexpr std::uint64_t kResyncCooldownFrames = 30;
// 同一槽位哈希不一致告警日志的最小间隔（权威帧数，约 10 秒）；间隔内的不一致只计数，下次告警时一并报出。
inline constexpr std::uint64_t kHashMismatchLogIntervalFrames = 300;

// 建房时冻结的玩家身份与装配。sessionId 为原会话，不随 Duel 重入改变。
struct PlayerSlot
{
    std::uint32_t sessionId = 0;
    std::int64_t playerId = 0;
    std::int64_t characterId = 0;
    std::string name;
    // 职业 CharacterClass（1/2/4）。未知 id 拒绝入座，不回退。
    std::int32_t classId = 0;
    std::int32_t slot = 0;
    std::int32_t camp = 0;
    std::int32_t level = 1;
    // 当前职业（profession 表 id），建房时由 loadout::validate 校验，不回退默认装配。
    std::int32_t professionId = 0;
    // 建房时由 Game 确认；缺失和显式空列表不是同一个状态。
    std::optional<std::vector<mugen::conf::ProfessionSkillAccessRuleId>> confirmedProfessionSkillRuleIds;
    // 保留协议字段是否存在；只有显式 0 才代表默认武器。
    std::optional<std::int32_t> currentWeaponId;
    // 装配栏原始条目（slot 为 HotbarSlotId，leaf_id 0 为空）；只列出非空栏位，建房时展开为按栏位顺序的稠密数组。
    std::vector<PB::Types::SkillSlotInfo> hotbar;
    // 方向点按走跑原始码（proto int32）；准入前不收窄、不转枚举。
    std::int32_t clickRunModeCode = 0;
    // 外观必须与冻结的职业根和武器一致，不作为模拟选装来源。
    PB::Types::TownAppearance appearance;
};

// 战斗房间创建参数（已从 BattleCreateReq 解析）。
struct BattleRoomConfig
{
    std::uint32_t battleId = 0;
    std::int32_t roomId = 0;
    std::uint64_t randomSeed = 0;
    BattleMode mode = BattleMode::Duel;
    std::int32_t copyId = 0;
    std::uint64_t partyDungeonId = 0;
    // 断线重连宽限秒数，超时未回来判负 Disconnect。
    float reconnectGraceSeconds = kDefaultReconnectGraceSeconds;
    std::vector<PlayerSlot> players;
};

// 校验模式与副本关联；由 Manager 和 BattleRoom 共用作为建房边界。
bool validateBattleModeAndCopy(const BattleRoomConfig& config);
// 解码建房请求并保留授权 presence；模式与 pvp 冲突时拒绝，不猜测玩法。
std::optional<BattleRoomConfig> battleRoomConfigFromRequest(const PB::BattleInternal::BattleCreateReq& request,
                                                          float reconnectGraceSeconds);

// BattleRoomManager::createRoom 的结果；非 Ok 时房间未创建、会话路由不变。
enum class CreateRoomResult : int32_t
{
    Ok = 0,
    // battle_id 为 0。
    InvalidBattleId = 1,
    // 同一 battle_id 的房间已存在（不复用，不登记会话）。
    DuplicateBattle = 2,
    // 房间数已达 max_battles。
    RoomLimit = 3,
    // 加上本场会话后超过 max_sessions。
    SessionLimit = 4,
    // 某个会话已在另一场战斗中。
    SessionInUse = 5,
    // 创建参数未通过 BattleRoom::create 校验（阵营 / 槽位 / 会话 / 职业 / 等级 / 装配 / 世界引导）。
    Rejected = 6,
};

// 撤销只允许等待就绪的房间，避免抹掉已经开始的战斗及其结果。
enum class CancelRoomResult : int32_t
{
    Ok = 0,
    NoBattle = 1,
    NotWaitingReady = 2,
};

// BattleRoom::rejoin 的结果。
enum class RejoinResult : int32_t
{
    Ok = 0,
    // 战斗不存在（仅 Manager 返回）。
    NoBattle = 1,
    // 战斗已结束。
    Ended = 2,
    // 玩家不在该战斗中。
    NoPlayer = 3,
};

}  // namespace battle
