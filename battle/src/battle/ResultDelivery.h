#pragma once

#include "battle/PhaseOneEvidence.h"

namespace battle::phase_one
{
// 对应 result_store::Run + Fact，不是网关消息号。重读不携带期望正文或可选的新键。
enum class Fact : std::int16_t { Terminal = 1, Seal = 2, Wrap = 3 };
struct OriginalKey
{
    RunKey run;
    std::uint64_t generation;
    Fact fact;
    bool operator==(const OriginalKey&) const = default;
};

struct Retained
{
    std::uint64_t record;
};

// 仅来自受信适配器成功的 battle_read；行号和事务号本身不是可恢复证明。
struct ReadOriginal
{
    std::uint64_t record;
    std::int64_t rowId;
    std::int64_t xid;
    PB::BattleInternal::PhaseOneOriginals body;
    std::string outbox;
};

enum class StoreError { Denied, Invalid, Conflict, NotReady, Closed, Unknown, Unproven };

// 不是 NotReady 的别名。只有独立核实原写未提交、原进程本代仍获写权的受信适配器可返回；
// retain 仍须在服务事务内重新执行 allow_new。缺少任一读回时只能原键查询。
struct AbsentWithLiveGrant {};
struct StoreReply
{
    OriginalKey key;
    std::variant<StoreError, Retained, ReadOriginal, AbsentWithLiveGrant> outcome;
};

class PendingResult
{
public:
    virtual ~PendingResult() = default;
    // 每次调度至多取一次。未完成返回空；失联/超时必须交回 Unknown，不能静默丢弃。
    virtual std::optional<StoreReply> poll() = 0;
};

// 只允许非阻塞投递/取回，禁止在 yasio 线程做 I/O、等待、回调房间或在析构中 join。
// 空句柄严格表示没有投递。身份、独立耐久证明和重试授权由服务/适配器提供，不从载荷取得。
// Battle 无 close、delivery、record_receipt 权限；重送由独立 Courier 按原键读服务 outbox。
class ResultStorePort
{
public:
    virtual ~ResultStorePort() = default;
    virtual std::unique_ptr<PendingResult> retain(OriginalKey key, PB::BattleInternal::PhaseOneOriginals prefix) = 0;
    virtual std::unique_ptr<PendingResult> battleRead(OriginalKey key) = 0;
};

// 单局在途命令的调度状态，不保存第二套 outbox，也不把本机状态当成 Game 的收件证明。
class ResultDelivery final
{
public:
    ResultDelivery(std::shared_ptr<const Originals> originals, std::shared_ptr<ResultStorePort> port);
    void advance();
    bool verified(Fact fact) const;
    bool canReclaim() const;

private:
    void accept(StoreReply reply);
    bool matches(const ReadOriginal& read) const;
    std::shared_ptr<const Originals> m_originals;
    std::shared_ptr<ResultStorePort> m_port;
    std::unique_ptr<PendingResult> m_pending;
    std::optional<OriginalKey> m_key;
    PB::BattleInternal::PhaseOneOriginals m_prefix;
    std::optional<std::uint64_t> m_record;
    std::optional<Fact> m_verified;
    bool m_read = false;
    bool m_blocked = false;
};
}  // namespace battle::phase_one
