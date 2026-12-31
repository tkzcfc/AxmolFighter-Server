#include "battle/ResultDelivery.h"
#include "battle/PhaseOneWire.h"

#include <utility>

namespace battle::phase_one
{
namespace
{
std::optional<Fact> nextFact(const Originals& originals, std::optional<Fact> verified)
{
    if (!verified && originals.terminal())
        return Fact::Terminal;
    if (verified == Fact::Terminal && originals.seal() && originals.zeroProof())
        return Fact::Seal;
    if (verified == Fact::Seal && originals.wrapUp())
        return Fact::Wrap;
    return std::nullopt;
}
}  // namespace

ResultDelivery::ResultDelivery(std::shared_ptr<const Originals> originals, std::shared_ptr<ResultStorePort> port)
    : m_originals(std::move(originals)), m_port(std::move(port))
{
}

bool ResultDelivery::verified(Fact fact) const
{
    return m_verified && *m_verified >= fact;
}

bool ResultDelivery::canReclaim() const
{
    // 已证明的每一份前缀都包含服务端待交原件；不要求 Game 已收妥，也不推导关权或释放。
    return !m_blocked && !m_key && verified(Fact::Terminal) && !nextFact(*m_originals, m_verified);
}

void ResultDelivery::advance()
{
    if (m_blocked)
        return;
    if (m_pending)
    {
        auto reply = m_pending->poll();
        if (!reply)
            return;
        m_pending.reset();
        accept(std::move(*reply));
        return;
    }
    if (!m_key)
    {
        const auto fact = nextFact(*m_originals, m_verified);
        if (!fact)
            return;
        auto encoded = encodeOriginals(*m_originals);
        if (!encoded)
        {
            m_blocked = true;
            return;
        }
        // 同一帧可能已有三份事实。按 retain 的不可变前缀拆分，未决期间不重新取最新正文。
        if (*fact != Fact::Wrap)
            encoded->clear_wrap_up();
        if (*fact == Fact::Terminal)
        {
            encoded->clear_zero();
            encoded->clear_seal();
        }
        const auto& binding = m_originals->opening().binding;
        m_key.emplace(OriginalKey{binding.key, binding.runGeneration, *fact});
        m_prefix = std::move(*encoded);
        m_record.reset();
        m_read = false;
    }
    m_pending = m_read ? m_port->battleRead(*m_key) : m_port->retain(*m_key, m_prefix);
}

bool ResultDelivery::matches(const ReadOriginal& read) const
{
    if (!read.record || read.rowId <= 0 || read.xid <= 0 || (m_record && *m_record != read.record) ||
        read.body.SerializeAsString() != m_prefix.SerializeAsString())
        return false;
    // Rust 对独立 outbox 仅公开本项投影，不能附带未交付的胜负、审核或前项。
    PB::BattleInternal::PhaseOneOriginals item;
    *item.mutable_run() = m_prefix.run();
    switch (m_key->fact)
    {
    case Fact::Terminal:
        if (read.record != static_cast<std::uint64_t>(read.rowId))
            return false;
        *item.mutable_terminal() = m_prefix.terminal();
        break;
    case Fact::Seal:
        if (read.record != m_prefix.seal().authority_record())
            return false;
        *item.mutable_seal() = m_prefix.seal();
        break;
    case Fact::Wrap:
        if (read.record != m_prefix.wrap_up().authority_record())
            return false;
        *item.mutable_wrap_up() = m_prefix.wrap_up();
        break;
    }
    PB::BattleInternal::PhaseOneOriginals parsed;
    return read.outbox.size() == item.ByteSizeLong() && parsed.ParseFromString(read.outbox) &&
           parsed.SerializeAsString() == item.SerializeAsString();
}

void ResultDelivery::accept(StoreReply reply)
{
    if (reply.key != *m_key)
    {
        m_blocked = true;
        return;
    }
    if (const auto* error = std::get_if<StoreError>(&reply.outcome))
    {
        switch (*error)
        {
        case StoreError::Unknown:
        case StoreError::Unproven:
        case StoreError::NotReady:
            m_read = true;
            return;
        case StoreError::Closed:
        case StoreError::Denied:
        case StoreError::Invalid:
        case StoreError::Conflict:
            m_blocked = true;
            return;
        }
    }
    if (!m_read)
    {
        const auto* submitted = std::get_if<Retained>(&reply.outcome);
        if (!submitted || !submitted->record)
            m_blocked = true;
        else
        {
            m_record = submitted->record;
            m_read = true;
        }
        return;
    }
    if (!m_record && std::holds_alternative<AbsentWithLiveGrant>(reply.outcome))
    {
        m_read = false;
        return;
    }
    const auto* read = std::get_if<ReadOriginal>(&reply.outcome);
    if (!read || !matches(*read))
    {
        m_blocked = true;
        return;
    }
    m_verified = m_key->fact;
    m_key.reset();
    m_prefix.Clear();
}
}  // namespace battle::phase_one
