#pragma once

#include "battle/BattleTypes.h"
#include "battle/IBattleSender.h"
#include "battle/PhaseOneEvidence.h"
#include "battle/ResultDelivery.h"
#include "battle/VictoryDeadline.h"
#include "mugen/sim/net/LockstepAuthority.h"

#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

namespace battle
{

// Game 离席回执；到期结算优先于本次申请，拒绝不改变此前受理的离席原因。
enum class PartyMemberRemovalCode : std::int32_t
{
    Accepted = 0,
    BattleNotFound = 1,
    InvalidMember = 2,
    BattleEnded = 3,
    CommandRejected = 4,
    Unauthorized = 5,
    NotLocked = 6,
    AlreadyLocked = 7,
    DepartureConflict = 8,
};

// 单场战斗实例：持有服务器权威世界，负责就绪收集、固定帧推进、输入提交、
// 帧广播、重同步与结束结算。网络发送经 IBattleSender 解耦。
class BattleRoom
{
public:
    // 普通房在结束通知前释放路由；受控房保留在线路由至延迟通知完成。回调不得销毁房间。
    using EndCallback = std::function<void(std::uint32_t battleId)>;
    // 仅留场使用连续时钟，原同步时间戳和模拟帧仍走各自时基。
    using VictoryClock = std::function<std::optional<std::uint64_t>()>;

    // 以解析后的创建参数构造权威世界。这是建房的校验边界：玩家为空、槽位越界或重复、会话 / 玩家重复、
    // 阵营非法、职业 / 等级 / 装配非法、房间配置缺失或世界引导失败时记录错误并返回 nullptr。
    static std::unique_ptr<BattleRoom> create(IBattleSender& sender, const BattleRoomConfig& config,
                                              EndCallback onEnded = {}, VictoryClock clock = game::victoryClockNowMs);

    // 隔离的一人队入口，不注册到普通 Create、客户端请求或旧房间路由。
    static std::unique_ptr<BattleRoom> createIsolated(IBattleSender& sender,
        const PB::BattleInternal::BattleCreateReq& request, const phase_one::FrozenRun& opening,
        const phase_one::Runtime& runtime, std::shared_ptr<phase_one::Authority> authority);
    // 仅直建隔离夹具可读取本机原件。受控房间不外借会继续增长的未证明前缀。
    std::shared_ptr<const phase_one::Originals> phaseOneOriginals() const { return m_delivery ? nullptr : m_phaseOne; }

    ~BattleRoom();

    // 标记某会话就绪；槽位未知返回 false。战斗已在运行时（重连或迟到的槽位）
    // 会向该会话补发 BattleStartPush + 当前世界 BattleSnapshotPush。
    bool markReady(std::uint32_t sessionId);
    // 提交客户端输入帧；未运行或战斗不匹配时忽略。
    void submitInput(std::uint32_t sessionId, const PB::Battle::BattleInputPush& push);
    // 处理重同步请求，下发当前世界快照；同一槽位 kResyncCooldownFrames 内的重复请求忽略。
    void handleResync(std::uint32_t sessionId, const PB::Battle::BattleResyncReq& req);
    // 处理投降 / 主动离开；battle_id 不匹配时忽略。
    void handleLeave(std::uint32_t sessionId, const PB::Battle::BattleLeaveReq& req);
    // Game 按原始建房身份及受理原因幂等离席；锁胜后末席不再排入新帧。
    PartyMemberRemovalCode removePartyMember(std::uint64_t partyDungeonId, std::int64_t playerId,
                                             std::uint32_t originalSessionId, PB::Types::PartyDepartureIntent intent);
    // 仅团灭等待且预算可用时，将复活请求排入下一权威帧，不直接修改世界。
    void handleRevive(std::uint32_t sessionId, const PB::Battle::BattleReviveReq& req);
    // 会话上线 / 下线（断线标记与宽限计时）。下线后该槽位的输入被替换为空输入并松开所有按键，
    // 战斗继续运行，直到重连宽限耗尽才判负。
    void setSessionOnline(std::uint32_t sessionId, bool online);
    // 玩家用新会话重新接入：把槽位改绑到 newSessionId，清除断线计时，并等待新会话
    // 发 BattleReadyReq 后补发开始参数与快照。oldSessionId 返回被替换的会话（供 Manager 更新路由）。
    RejoinResult rejoin(std::int64_t playerId, std::uint32_t newSessionId, std::uint32_t& oldSessionId);
    // 推进战斗状态机，dt 为调度器传入的固定步长（秒）。
    void tick(float dt);

    std::uint32_t battleId() const { return m_config.battleId; }
    bool waitingReady() const { return m_state == State::WaitingReady; }
    bool finished() const { return m_state == State::Ended; }
    // 结束后累计的宽限秒数，供 Manager 延迟销毁。
    float endedSeconds() const { return m_endedSeconds; }
    bool hasSession(std::uint32_t sessionId) const { return findSlot(sessionId) != nullptr; }
    // 查询 party 的固定建房槽位是否已经正式离场。
    bool partyMemberDeparted(std::uint32_t sessionId) const;
    // 供结果交付读取；未正式锁胜时不存在，锁胜后不因离席或结算而变化。
    const std::optional<PartyVictoryEvidence>& partyVictoryEvidence() const;
    // 只读访问权威锁步世界（供测试与诊断）。
    const mugen::sim::net::LockstepAuthority& authority() const { return *m_authority; }

private:
    // Manager 必须先校验模式与副本，再检查容量和路由；直建入口也须通过同一预检。
    friend class BattleRoomManager;
    static std::unique_ptr<BattleRoom> createAfterModeAndCopyCheck(IBattleSender& sender,
                                                                   const BattleRoomConfig& config,
                                                                   EndCallback onEnded, VictoryClock clock);

    enum class State
    {
        WaitingReady,
        Running,
        Ended,
    };

    // 权威世界建立后仍需保留的房间参数，不再单独持有建房名单。
    struct RoomParameters
    {
        std::uint32_t battleId;
        BattleMode mode;
        std::int32_t copyId;
        std::uint64_t partyDungeonId;
        float reconnectGraceSeconds;
    };

    // 当前会话的开局投递状态，独立于房间是否已推进模拟帧。
    enum class StartDelivery
    {
        Initial,  // 普通首开局
        Resume,   // 重入或错过首开局，Start 后必须紧跟当前快照
        Sent,     // 已投递，重复 Ready 不重发
    };

    enum class Departure
    {
        None,
        Disconnected,
        Withdrawn,
        Returned,
    };

    // 冻结的原席位与其唯一一份运行状态。Duel 重入只更换当前会话。
    struct Seat
    {
        explicit Seat(const PlayerSlot& player) : original(player), sessionId(player.sessionId) {}

        const PlayerSlot original;
        std::uint32_t sessionId;
        bool ready = false;
        bool connected = true;
        // 受理即冻结原因，不能等下一模拟帧，也不能把断线当作主动操作。
        Departure departure = Departure::None;
        bool departed() const { return departure != Departure::None; }
        float disconnectedSeconds = 0.0f;
        StartDelivery startDelivery = StartDelivery::Initial;
        // 输入时间仅回显一次；重入不延续旧会话的回显和快照冷却。
        std::uint64_t echoClientTimeMs = 0;
        std::uint64_t lastResyncFrame = 0;
        bool hasResynced = false;
        // 哈希告警按席位限频，跨重入保留截止帧和抑制次数。
        std::uint64_t nextMismatchLogFrame = 0;
        std::uint32_t suppressedMismatches = 0;

        // 仅用于组队副本的输入、重同步和复活请求。
        bool acceptsPartyRequest() const { return connected && ready && startDelivery == StartDelivery::Sent; }
    };

    // 本 tick 新确认的一帧输入（已编码）。
    struct ConfirmedFrame
    {
        std::uint64_t frame;
        std::string encoded;
    };

    BattleRoom(IBattleSender& sender, const BattleRoomConfig& config, VictoryClock clock);

    void tickEnded(float dt);
    void tickWaitingReady(float dt);
    bool tickDuelDisconnects(float dt);
    PveResult advanceFixedFrames(float dt, std::vector<ConfirmedFrame>& stepped);
    void broadcastTickUpdates(const std::vector<ConfirmedFrame>& stepped);
    void advanceDelivery();
    void resolveOutcome(PveResult pveResult);

    void start();
    bool isVictorySpectator(std::uint32_t slot) const;
    bool depart(Seat& slot, Departure cause);
    bool refreshVictoryWindow();
    bool settleExpiredVictory();
    void end(BattleEndReason reason, int32_t winnerCamp, PveResult pveResult = PveResult::None);
    // 向每个已同步且在线的会话发送本 tick 的确认帧、新哈希与输入到达反馈。
    void broadcastFrames(const std::vector<ConfirmedFrame>& stepped,
                         const std::vector<std::pair<std::uint64_t, std::uint64_t>>& newHashes);
    // 首开局与运行中 Ready 共用；重入即使处于帧 0 也需要快照。
    void deliverStart(Seat& slot);
    PB::Battle::BattleStartPush makeStartPush(const PlayerSlot& slot, bool resume) const;
    // 向会话下发当前世界快照（重同步与重连共用）。
    void sendWorldSnapshot(std::uint32_t sessionId);
    // 广播结束并上报 game 服。
    void pushEnd(BattleEndReason reason, int32_t winnerCamp, PveResult pveResult);
    // 每个已确认帧后判定，首次锁胜即固定权威帧号和外层截止点。
    PveResult afterConfirmedFrame();
    // 找到除离场会话外的剩余阵营，作为判负的胜方。
    int32_t opponentCamp(std::uint32_t leavingSession) const;

    Seat* findSlot(std::uint32_t sessionId);
    const Seat* findSlot(std::uint32_t sessionId) const;

    static std::uint64_t nowMs();

private:
    IBattleSender& m_sender;
    const RoomParameters m_config;
    // 保留建房原序；模拟槽号取 original.slot，不是向量下标。
    std::vector<Seat> m_seats;
    EndCallback m_onEnded;
    std::unique_ptr<mugen::sim::net::LockstepAuthority> m_authority;
    std::shared_ptr<phase_one::Authority> m_phaseOneAuthority;
    std::shared_ptr<phase_one::Originals> m_phaseOne;
    std::unique_ptr<phase_one::ResultDelivery> m_delivery;
    // 仅暂存锁定终局的最后一批输入；世界已停帧，哈希也从上次广播位置续取。
    std::vector<ConfirmedFrame> m_finalBatch;
    std::optional<PveResult> m_pendingEnd;
    bool m_cancelled = false;
    State m_state = State::WaitingReady;
    VictoryClock m_victoryClock;
    game::VictoryDeadline m_victoryDeadline;
    std::optional<std::uint64_t> m_lastVictorySample;
    // 仅从确认帧产生；锁胜后不按余员、死亡或拾取尾段重判。
    std::optional<PB::Battle::VictoryWindow> m_victoryWindow;
    std::optional<PartyVictoryEvidence> m_partyVictoryEvidence;
    // 发送回调可同步离席；必须先向仍在场者发完本批确认，再结算。
    bool m_broadcasting = false;
    bool m_victoryDue = false;
    bool m_deliveringEnd = false;

    // 运行期间按固定 dt 累加的毫秒数，驱动目标帧。
    double m_elapsedMs = 0.0;
    // 开始运行时记录的单调时钟基准（帧 0 对应时间戳）。
    std::uint64_t m_startServerTimeMs = 0;
    // 就绪等待累计秒数。
    float m_waitingSeconds = 0.0f;
    // 结束后累计的宽限秒数。
    float m_endedSeconds = 0.0f;
    // 已广播过的最大哈希帧号。
    std::uint64_t m_lastSentHashFrame = 0;
};

}  // namespace battle
