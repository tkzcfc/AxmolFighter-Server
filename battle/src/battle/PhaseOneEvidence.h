#pragma once

#include "battle/BattleTypes.h"

#include <array>
#include <memory>
#include <set>
#include <variant>

namespace mugen::sim { class World; }
namespace battle { class BattleRoom; }

namespace battle::phase_one
{
class GoodsAuditor;
struct GoodsFindings;
using Digest = std::array<std::uint8_t, 32>;

struct RunKey
{
    std::uint32_t battleId;
    std::uint64_t partyDungeonId;
    bool operator==(const RunKey&) const = default;
};

struct Release
{
    Digest fingerprint;
    std::uint64_t version;
    bool operator==(const Release&) const = default;
};

// 域内标识，不是协议码。零值不能隐式选择普通难度。
enum class Difficulty { Normal = 1 };

struct Binding
{
    RunKey key;
    std::uint32_t battleService;
    std::int32_t battleInstance;
    std::int32_t copyId;
    Difficulty difficulty;
    Release release;
    std::uint64_t runGeneration;
    bool operator==(const Binding&) const = default;
};

struct Seat
{
    std::int64_t playerId;
    std::int64_t characterId;
    std::int32_t slot;
    std::uint64_t occupancyGeneration;
    bool operator==(const Seat&) const = default;
};

struct FirstAdmission
{
    std::uint64_t record;
    bool operator==(const FirstAdmission&) const = default;
};

struct PriorRelease
{
    RunKey run;
    std::int64_t characterId;
    Release release;
    std::uint64_t occupancyGeneration;
    std::uint64_t closeRecord;
    std::uint64_t releaseRecord;
    bool operator==(const PriorRelease&) const = default;
};

// 仅一个原席；保留完整原始 spec 投影（含 presence、重复字段顺序），不从 PlayerSlot 重建。
struct FrozenRun
{
    Binding binding;
    Seat seat;
    std::int32_t firstRoom;
    std::uint64_t seed;
    Digest inputsDigest;
    std::uint64_t admissionRecord;
    std::variant<FirstAdmission, PriorRelease> history;
    std::string playerSpec;
    bool operator==(const FrozenRun&) const = default;
};

// 独立的本机部署与实测输入；目标由已核准的首期配置选出，不从 Create 推断。
struct Runtime
{
    std::int32_t battleInstance;
    Release release;
    Digest inputsDigest;
    std::int32_t configuredCopy;
    std::int32_t configuredStage;
    Difficulty difficulty;
};

struct Failure { bool operator==(const Failure&) const = default; };
struct Aborted { bool operator==(const Aborted&) const = default; };
struct Terminal
{
    FrozenRun run;
    std::uint64_t decisionFrame;
    std::variant<PartyVictoryEvidence, Failure, Aborted> outcome;
    bool operator==(const Terminal&) const = default;
};

// 审核必须覆盖整个版本的所有可达生成和拾取路径（含同帧消失的地物）。
// 本地逐帧观察只能否决，不能代替独立完整路径核验或在途清账。
struct ZeroReview
{
    Terminal terminal;
    std::uint64_t frame;
    std::set<std::int32_t> rooms;
    std::set<std::int32_t> goods;
    bool operator==(const ZeroReview&) const = default;
};

struct ZeroReadback
{
    ZeroReview reviewed;
    std::uint64_t generationAuditRecord;
    std::uint64_t pickupAuditRecord;
    std::uint64_t authorityRecord;
    std::optional<std::uint64_t> economicGenerated;
    std::optional<std::uint64_t> economicInFlight;
    std::optional<std::uint64_t> finalEntry;
    std::set<std::int32_t> verifiedLocalGoods;
};

// 入账与导出共用同一组完整性条件，缺读数不能当成零。
bool validZero(const ZeroReadback& proof, const Terminal& terminal);

struct SeatSeal
{
    Binding binding;
    Seat seat;
    std::uint64_t frame;
    std::uint64_t finalEntry;
    std::uint64_t authorityRecord;
    bool operator==(const SeatSeal&) const = default;
};

struct GroupWrapUp
{
    Terminal terminal;
    SeatSeal seal;
    std::uint64_t frame;
    std::uint64_t authorityRecord;
};

// 隔离的可信适配器。只允许同步、无重入的本地已核查读回，不在 yasio 线程等待 I/O。
// consume 必须从独立核准源核对首期目标、前驱与完整开局，再按原键、代次和准入记录独占消费。
// 不明、重用、旧代、未授权均不返回开局。禁止原样回显调用方提供的记录作为审核结果。
// 无默认实现；返回引用不表示耐久 ACK。不得从客户端、60002 或超时填充这些记录。
class Authority
{
public:
    virtual ~Authority() = default;
    virtual std::optional<FrozenRun> consume(const FrozenRun& requested) = 0;
    virtual std::optional<ZeroReadback> verifyZero(const ZeroReview& review, const GoodsFindings& findings) = 0;
    virtual std::optional<GroupWrapUp> wrapUp(const Terminal& terminal, const SeatSeal& seal,
                                               std::uint64_t stoppedFrame) = 0;
};

// 仅窄服务留证入口可消费；无关权证明、释放凭据或进度接口。
class Originals final
{
public:
    ~Originals();
    Originals(const Originals&) = delete;
    Originals& operator=(const Originals&) = delete;
    const FrozenRun& opening() const { return m_opening; }
    const std::optional<Terminal>& terminal() const { return m_terminal; }
    const std::optional<ZeroReadback>& zeroProof() const { return m_zero; }
    const std::optional<SeatSeal>& seal() const { return m_seal; }
    const std::optional<GroupWrapUp>& wrapUp() const { return m_wrapUp; }
    // 只做数据、目标与本机输入核对，不消费准入。
    static bool matches(const PB::BattleInternal::BattleCreateReq& request, const FrozenRun& opening,
                        const Runtime& runtime);

private:
    friend class battle::BattleRoom;
    explicit Originals(const FrozenRun& opening);
    void observe(const mugen::sim::World& world);
    void decide(Authority& authority, const mugen::sim::World& world, PveResult result,
                const std::optional<PartyVictoryEvidence>& victory);
    void stop(Authority& authority, std::uint64_t frame);

    const FrozenRun m_opening;
    std::unique_ptr<GoodsAuditor> m_auditor;
    std::set<std::int32_t> m_rooms;
    std::set<std::int32_t> m_goods;
    bool m_complete = true;
    std::optional<Terminal> m_terminal;
    std::optional<ZeroReadback> m_zero;
    std::optional<SeatSeal> m_seal;
    std::optional<GroupWrapUp> m_wrapUp;
};
}  // namespace battle::phase_one
