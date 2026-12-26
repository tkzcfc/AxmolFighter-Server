// 联网决斗端到端无头测试：真实 BattleRoom（假发送端）+ 两个 NetBattleSync/RollbackSession 客户端，
// 以虚拟墙钟模拟网络时延、不同时钟域与真实的 protobuf 编解码，验证本地移动输入
// 同时在客户端世界与服务器权威世界生效，并验证两名决斗者朝向相对、职业各异。

#include "battle/BattleRoom.h"
#include "test_support.h"

#include "mugen/core/serialize/ByteBuffer.h"
#include "mugen/render/battle/PoseTrack.h"
#include "mugen/sim/BattleBootstrap.h"
#include "mugen/sim/World.h"
#include "mugen/sim/input/InputSampler.h"
#include "mugen/sim/net/NetBattleSync.h"
#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/view/WorldView.h"

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <deque>
#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <utility>
#include <vector>

namespace
{
using namespace battle_test;

// 虚拟时间（微秒）。
using Micros = std::int64_t;

// 一条在途消息：目标会话（服务器 -> 客户端）或来源会话（客户端 -> 服务器）。
struct Message
{
    enum class Kind
    {
        Start,
        Frames,
        Snapshot,
        Input,
        Ready,
    };
    Kind kind = Kind::Frames;
    std::uint32_t session = 0;
    std::string bytes;
};

// 带时延的有序消息队列。
class Wire
{
public:
    void push(Micros deliverAt, Message message) { m_queue.emplace(deliverAt, std::move(message)); }
    // 取出所有到期消息。
    std::vector<Message> popDue(Micros now)
    {
        std::vector<Message> due;
        while (!m_queue.empty() && m_queue.begin()->first <= now)
        {
            due.push_back(std::move(m_queue.begin()->second));
            m_queue.erase(m_queue.begin());
        }
        return due;
    }

private:
    std::multimap<Micros, Message> m_queue;
};

// 单向链路的时延模型：基础时延 + 确定性抖动，且保证同一链路内按发送顺序到达（模拟 TCP 的有序交付）。
struct Link
{
    Micros oneWayMs = 0;
    Micros jitterMs  = 0;
    std::uint32_t rng = 12345;
    Micros inFlight = 0;

    Micros deliverAt(Micros now)
    {
        rng = rng * 1664525u + 1013904223u;
        const Micros jitter = jitterMs > 0 ? static_cast<Micros>((rng >> 8) % static_cast<std::uint32_t>(jitterMs + 1)) : 0;
        const Micros at     = std::max(inFlight, now + oneWayMs + jitter);
        inFlight       = at;
        return at;
    }
};

// 把服务器推送序列化后放上线路，模拟真实编码。每个目标会话一条独立链路。
class WireSender final : public battle::IBattleSender
{
public:
    WireSender(Wire& toClients, const Micros& now, Micros latency, Micros jitter = 0)
        : m_wire(toClients), m_now(now), m_latency(latency), m_jitter(jitter)
    {
    }
    void sendStart(std::uint32_t session, const PB::Battle::BattleStartPush& p) override
    {
        m_wire.push(link(session).deliverAt(m_now), {Message::Kind::Start, session, p.SerializeAsString()});
    }
    void sendFrames(std::uint32_t session, const PB::Battle::BattleFramesPush& p) override
    {
        m_wire.push(link(session).deliverAt(m_now), {Message::Kind::Frames, session, p.SerializeAsString()});
    }
    void sendSnapshot(std::uint32_t session, const PB::Battle::BattleSnapshotPush& p) override
    {
        ++snapshots;
        m_wire.push(link(session).deliverAt(m_now), {Message::Kind::Snapshot, session, p.SerializeAsString()});
    }
    void sendEnd(std::uint32_t, const PB::Battle::BattleEndPush&) override {}
    void sendResult(const PB::BattleInternal::BattleResultReq&) override {}

    // 运行中改变所有下行链路的基础时延。
    void setLatency(Micros latency)
    {
        m_latency = latency;
        for (auto& [session, l] : m_links)
            l.oneWayMs = latency;
    }

    int snapshots = 0;

private:
    Link& link(std::uint32_t session)
    {
        auto it = m_links.find(session);
        if (it == m_links.end())
        {
            Link l;
            l.oneWayMs = m_latency;
            l.jitterMs  = m_jitter;
            l.rng       = 777u + session;
            it = m_links.emplace(session, l).first;
        }
        return it->second;
    }

    Wire& m_wire;
    const Micros& m_now;
    Micros m_latency;
    Micros m_jitter;
    std::map<std::uint32_t, Link> m_links;
};

// 单客户端的性能与回滚度量：区分网络回调（确认输入触发回滚）与逐帧推进两处耗时。
struct ClientPerf
{
    // 网络回调（onFrames）调用次数与耗时（毫秒）。
    std::uint64_t framesCalls = 0;
    double framesMsTotal      = 0.0;
    double framesMsMax        = 0.0;
    // 逐帧推进（update）中实际推进了帧的调用次数与耗时（毫秒）。
    std::uint64_t updateCalls = 0;
    double updateMsTotal      = 0.0;
    double updateMsMax        = 0.0;
    // 单次网络回调内重推帧数的最大值。
    std::uint64_t maxResimInCall = 0;
    // 单次 update 内追帧（推进帧数）的最大值。
    std::uint64_t maxCatchUp = 0;
    // 单个渲染帧内 网络回调 + 推进 的最大总耗时（毫秒）。
    double frameMsMax = 0.0;
};

// 模拟表现层的实体跟踪：统计每个渲染帧可见实体的创建 / 销毁次数与动作切换次数，
// 用来量化回滚造成的表现层返工（节点重建、setMotion 重放）。
struct PresenterProbe
{
    std::map<std::uint32_t, std::string> live;
    std::uint64_t created = 0;
    std::uint64_t removed = 0;
    std::uint64_t motionChanges = 0;

    void observe(mugen::sim::World& world)
    {
        std::map<std::uint32_t, std::string> now;
        world.ecs().each<mugen::sim::IdentityComponent, mugen::sim::TransformComponent, mugen::sim::MotionStateComponent>(
            [&](mugen::Entity entity, const mugen::sim::IdentityComponent&, const mugen::sim::TransformComponent&,
                const mugen::sim::MotionStateComponent& motion) { now[entity.value] = motion.motionName + "|" + motion.entryId; });
        for (const auto& [id, motion] : now)
        {
            const auto it = live.find(id);
            if (it == live.end())
                ++created;
            else if (it->second != motion)
                ++motionChanges;
        }
        for (const auto& [id, motion] : live)
            if (!now.contains(id))
                ++removed;
        live = std::move(now);
    }
};

double elapsedMs(std::chrono::steady_clock::time_point begin)
{
    return std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - begin).count();
}

// 复刻 NetBattleMode 的网络与预测逻辑（不含引擎表现层）。
class TestClient
{
public:
    // 断线重连的新客户端收到 resume=true 的开始参数：它只引导帧 0 的世界，
    // 必须等快照复位后才允许推进，绝不能从帧 0 重新模拟到当前帧。
    TestClient(std::uint32_t session, std::int64_t clockDomainOffsetMs,
               mugen::sim::net::LocalDelayMode mode = mugen::sim::net::LocalDelayMode::Auto,
               mugen::CorrectionProfile profile = mugen::CorrectionProfile::Remote)
        : m_session(session), m_domainOffsetMs(clockDomainOffsetMs), m_localDelayMode(mode)
    {
        remoteTrack.setProfile(profile);
    }

    // 本地单调时钟（毫秒），与服务器时钟域相差固定偏移。
    std::uint64_t localNowMs(Micros now) const
    {
        return static_cast<std::uint64_t>(static_cast<std::int64_t>(kClockBaseMs) + m_domainOffsetMs + now / 1000);
    }

    // 正常线路只交付有序的房间推送。乱序、重发探针直接走同一个 onFrames 入口。
    [[nodiscard]] bool deliver(const Message& message, Micros now)
    {
        if (message.kind == Message::Kind::Start)
        {
            PB::Battle::BattleStartPush push;
            if (!push.ParseFromString(message.bytes))
                return fail("client parses start push");
            return onStart(push, now);
        }
        if (message.kind == Message::Kind::Snapshot)
        {
            PB::Battle::BattleSnapshotPush push;
            if (!push.ParseFromString(message.bytes))
                return fail("client parses snapshot push");
            return onSnapshot(push, now);
        }
        PB::Battle::BattleFramesPush push;
        if (message.kind != Message::Kind::Frames || !push.ParseFromString(message.bytes))
            return fail("client parses frames push");
        if (!onFrames(push, now))
            return false;
        if (m_sync->authoritativeThrough() < push.server_frame())
            return fail("ordered room pushes confirm every frame through the server frontier");
        return true;
    }

    [[nodiscard]] bool onStart(const PB::Battle::BattleStartPush& push, Micros now)
    {
        if (m_started)
            return true;  // 重复开始包不得重挂世界或清空确认基线。
        mugen::sim::WorldSetup setup;
        const bool decoded = mugen::sim::net::decodeWorldSetup(push.setup(), setup);
        expect(decoded, "client decodes WorldSetup");
        if (!decoded)
            return false;
        m_battleId  = push.battle_id();
        m_awaitSnapshot = push.resume();
        m_localSlot = push.local_slot();
        m_frameMs   = push.frame_ms();

        mugen::sim::World world;
        const auto heroes = mugen::sim::bootstrapBattle(world, setup);
        expect(!heroes.empty(), "client bootstraps battle world");
        if (heroes.empty())
            return false;

        mugen::sim::net::NetBattleSyncConfig config;
        config.inputDelayFrames = push.input_delay_frames();
        config.frameMs          = m_frameMs;
        config.localDelayMode   = m_localDelayMode;
        m_sync = std::make_unique<mugen::sim::net::NetBattleSync>(m_localSlot, push.slot_count(), config);
        m_sync->start(std::move(world), push.start_server_time_ms(), localNowMs(now));
        if (m_sync->session().currentFrame() != 0 || m_sync->authoritativeThrough() != 0 ||
            m_sync->session().confirmedFrame() != 0)
            return fail("start establishes the initial frame-zero baseline");
        m_started = true;
        return true;
    }

    // 对应 NetBattleMode::onSnapshot：复位世界并以快照服务器时间重置时钟。
    [[nodiscard]] bool onSnapshot(const PB::Battle::BattleSnapshotPush& push, Micros now)
    {
        if (!m_started || push.battle_id() != m_battleId)
            return fail("snapshot belongs to the started battle");
        mugen::ByteBuffer buffer;
        for (const char byte : push.world())
            buffer.writeByte(static_cast<std::uint8_t>(byte));
        buffer.writeFinish();
        const bool ok = m_sync->resync(push.frame(), buffer, m_sampler);
        expect(ok, "client applies snapshot");
        if (!ok)
            return false;
        if (m_sync->session().currentFrame() != push.frame() || m_sync->authoritativeThrough() != push.frame() ||
            m_sync->session().confirmedFrame() != push.frame())
            return fail("snapshot resets both confirmation frontiers to its actual frame");
        m_sync->resetClock(push.server_time_ms(), localNowMs(now));
        ticksBeforeSnapshot = ticks;
        frameAfterSnapshot  = m_sync->session().currentFrame();
        m_awaitSnapshot     = false;
        return true;
    }

    [[nodiscard]] bool onFrames(const PB::Battle::BattleFramesPush& push, Micros now)
    {
        if (!m_started || m_awaitSnapshot || push.battle_id() != m_battleId)
            return fail("frames belong to a battle with an established baseline");
        const auto begin           = std::chrono::steady_clock::now();
        const auto resimBefore     = m_sync->session().stats().resimFrames;
        const auto rollbacksBefore = m_sync->session().stats().rollbacks;
        const auto heroBefore      = heroXZ(m_localSlot);
        const auto remoteBefore    = heroXZ(remoteSlot());
        for (const auto& frame : push.frames())
        {
            mugen::sim::FrameInput input;
            if (!mugen::sim::net::decodeFrameInput(frame.input(), input))
                return fail("client decodes the authoritative frame");
            if (frame.frame() != input.frame)
                return fail("frame wrapper matches the encoded frame number");
            // 迟到不等于过期：窗口内预测帧仍须纠错，相同整帧重发由会话幂等确认。
            if (!m_sync->confirmAuthoritativeFrame(frame.frame(), input))
                return fail("client accepts the complete authoritative frame");
            if (m_sync->authoritativeThrough() != m_sync->session().confirmedFrame())
                return fail("whole-frame and slot frontiers agree after each confirmation");
        }
        m_sync->onServerClock(push.server_frame(), push.server_time_ms(), localNowMs(now));
        mugen::sim::net::ServerInputFeedback feedback;
        feedback.echoClientTimeMs = push.echo_client_time_ms();
        feedback.slackMin         = push.input_slack_min();
        feedback.slackFrame       = push.input_slack_frame();
        feedback.slackSamples     = push.input_slack_samples();
        feedback.lateInputs       = push.late_inputs();
        m_sync->onServerFeedback(feedback, localNowMs(now));
        leadMax = std::max(leadMax, m_sync->inputLeadFrames());
        delayMax = std::max(delayMax, m_sync->localInputDelayFrames());
        if (!m_sync->flushRollback())
            return fail("client flushes rollback before observing corrections or hashes");
        if (m_sync->session().stats().rollbacks != rollbacksBefore)
        {
            // 回滚在同一帧号上重推：本地英雄位置的前后差就是这次回滚的纠正量。
            const auto heroAfter = heroXZ(m_localSlot);
            corrections.push_back({now, heroAfter.first - heroBefore.first, heroAfter.second - heroBefore.second});
            track.applyCorrection({heroAfter.first - heroBefore.first, 0.0f, heroAfter.second - heroBefore.second});
            // 对端英雄同理：回滚把它的位置改写多少，表现层轨迹就收到多大的纠正（WorldPresenter 对每个角色都这样做）。
            const auto remoteAfter = heroXZ(remoteSlot());
            const float rdx        = remoteAfter.first - remoteBefore.first;
            const float rdz        = remoteAfter.second - remoteBefore.second;
            if (rdx != 0.0f || rdz != 0.0f)
            {
                remoteTrack.applyCorrection({rdx, 0.0f, rdz});
                ++remoteCorrections;
                remoteCorrectionMax = std::max(remoteCorrectionMax, std::sqrt(rdx * rdx + rdz * rdz));
            }
        }
        for (const auto& hash : push.hashes())
        {
            if (hash.hash() == 0 || hash.frame() > m_sync->authoritativeThrough())
                return fail("server hash covers a continuous authoritative frame");
            // 开局阻塞时确认可先于模拟；缺本地快照不能算匹配，重发也不能增加覆盖帧数。
            const auto local = m_sync->session().hashAt(hash.frame());
            const auto matches = m_sync->hashMatchCount();
            if (m_sync->checkServerHash(hash.frame(), hash.hash()) || (local != 0 && local != hash.hash()))
            {
                ++hashMismatches;
                return fail("client hash matches the server after rollback");
            }
            if (local != 0)
            {
                if (m_sync->hashMatchCount() != matches + 1)
                    return fail("sync records the comparable server hash");
                comparedHashFrames.insert(hash.frame());
            }
        }
        const double ms = elapsedMs(begin);
        ++perf.framesCalls;
        perf.framesMsTotal += ms;
        perf.framesMsMax = std::max(perf.framesMsMax, ms);
        perf.maxResimInCall = std::max(perf.maxResimInCall, m_sync->session().stats().resimFrames - resimBefore);
        m_frameMsSoFar += ms;
        return true;
    }

    // 对应 NetBattleMode::onUpdate 的推进部分；返回需要上送的 BattleInputPush。
    bool update(Micros now, std::string& outPush)
    {
        if (!m_started || m_awaitSnapshot)
            return false;
        const auto begin           = std::chrono::steady_clock::now();
        const std::uint64_t target = m_sync->targetFrame(localNowMs(now));
        std::uint32_t catchUp      = 0;
        bool advanced              = false;
        while (m_sync->session().currentFrame() < target && catchUp < kMaxCatchUpFrames &&
               m_sync->session().admitAdvance())
        {
            std::optional<mugen::sim::PlayerInput> input;
            if (m_sync->inputReady(localNowMs(now), m_sync->session().currentFrame() + 1))
                input = m_sampler.sample(m_localSlot);
            m_sync->submitLocalInput(m_sync->session().currentFrame() + 1, std::move(input));
            if (!m_sync->session().tick())
                break;
            ++ticks;
            advanced = true;
            ++catchUp;
        }
        const double ms = elapsedMs(begin);
        probe.observe(m_sync->session().world());
        steppedThisRender = advanced;
        m_frameMsSoFar += ms;
        perf.frameMsMax = std::max(perf.frameMsMax, m_frameMsSoFar);
        m_frameMsSoFar  = 0.0;
        if (!advanced)
            return false;
        ++perf.updateCalls;
        perf.updateMsTotal += ms;
        perf.updateMsMax = std::max(perf.updateMsMax, ms);
        perf.maxCatchUp  = std::max<std::uint64_t>(perf.maxCatchUp, catchUp);

        PB::Battle::BattleInputPush push;
        push.set_battle_id(m_battleId);
        push.set_ack_frame(static_cast<std::uint32_t>(m_sync->session().confirmedFrame()));
        push.set_client_time_ms(localNowMs(now));
        std::vector<std::pair<std::uint64_t, mugen::sim::PlayerInput>> inputs;
        m_sync->collectPendingInputs(inputs);
        for (auto& [frame, input] : inputs)
        {
            auto* entry = push.add_inputs();
            entry->set_frame(static_cast<std::uint32_t>(frame));
            std::string encoded = mugen::sim::net::encodePlayerInput(input);
            // 每个帧号只能有一份内容：冗余重发必须与首次发送逐字节一致。
            const auto [it, inserted] = sentInputs.emplace(frame, encoded);
            if (!inserted && it->second != encoded)
                ++resendConflicts;
            entry->set_input(std::move(encoded));
        }
        std::vector<std::pair<std::uint64_t, std::uint64_t>> hashes;
        m_sync->collectClientHashes(hashes);
        for (const auto& [frame, hash] : hashes)
        {
            auto* entry = push.add_client_hashes();
            entry->set_frame(static_cast<std::uint32_t>(frame));
            entry->set_hash(hash);
        }
        outPush = push.SerializeAsString();
        return true;
    }

    void setKey(mugen::sim::DirectionKey key, bool pressed) { m_sampler.setDirectionKey(key, pressed); }
    void setKey(mugen::sim::InputKey key, bool pressed) { m_sampler.setKey(key, pressed); }

    // 指定槽位英雄在客户端世界中的水平 / 纵深位置（渲染单位，仅测试度量）。
    std::pair<float, float> heroXZ(std::uint32_t slot) const
    {
        const auto& world = m_sync->session().world();
        const auto entity = mugen::sim::view::playerEntity(world, slot);
        const auto& t     = world.ecs().get<mugen::sim::TransformComponent>(entity);
        return {t.position.x.toFloatForRender(), t.position.z.toFloatForRender()};
    }

    // 一次回滚对本地英雄位置的纠正量。
    struct Correction
    {
        Micros at = 0;
        float dx  = 0.0f;
        float dz  = 0.0f;
    };
    std::vector<Correction> corrections;

    // 与 WorldPresenter 同一套表现层位置轨迹：每个渲染帧采样本地英雄，返回其显示位置（x, z）。
    // 与 NetBattleMode 一致：回滚纠正在 onFrames 里即时作用于轨迹，tick 进度从 tick 那一刻起算。
    mugen::PoseTrack track;
    mugen::TickAlpha tickAlpha;
    bool steppedThisRender = false;
    std::pair<float, float> presentStep(float deltaSec)
    {
        const auto pos = heroXZ(m_localSlot);
        track.sample(m_sync->session().currentFrame(), {pos.first, 0.0f, pos.second});
        tickAlpha.onRenderFrame(deltaSec, steppedThisRender);
        track.advance(deltaSec);
        const float alpha = tickAlpha.alpha(static_cast<float>(m_frameMs) / 1000.0f);
        const auto remotePos = heroXZ(remoteSlot());
        remoteTrack.sample(m_sync->session().currentFrame(), {remotePos.first, 0.0f, remotePos.second});
        remoteTrack.advance(deltaSec);
        const auto remote = remoteTrack.display(alpha);
        remoteShown       = {remote.x, remote.z};
        const auto shown = track.display(alpha);
        return {shown.x, shown.z};
    }
    // 最近一次 presentStep 算出的对端英雄显示位置（x, z）。
    std::pair<float, float> remoteShown{0.0f, 0.0f};
    // 对端英雄的表现层轨迹：度量本客户端看到的对端被回滚拉回。
    mugen::PoseTrack remoteTrack;
    // 回滚改写对端英雄位置的次数与最大改写距离（渲染单位）。
    std::uint32_t remoteCorrections = 0;
    float remoteCorrectionMax       = 0.0f;
    // 对端槽位（决斗只有两个槽位）。
    std::uint32_t remoteSlot() const { return m_localSlot == 0 ? 1u : 0u; }

    std::uint32_t session() const { return m_session; }
    mugen::sim::net::NetBattleSync& sync() { return *m_sync; }
    bool started() const { return m_started; }

    ClientPerf perf;
    PresenterProbe probe;
    int hashMismatches = 0;
    // 实际对账成功的不同帧号，不包含缺失的本地快照。
    std::set<std::uint64_t> comparedHashFrames;
    // 本客户端累计推进的逻辑帧数，以及收到快照时已推进的帧数。
    std::uint64_t ticks               = 0;
    std::uint64_t ticksBeforeSnapshot = 0;
    std::uint64_t frameAfterSnapshot  = 0;
    // 观察到的最大自适应输入领先量。
    std::uint32_t leadMax = 0;
    // 观察到的最大本地输入延迟 D。
    std::uint32_t delayMax = 0;
    // 已发送输入帧的内容，以及同一帧号被发出不同内容的次数（必须为 0）。
    std::map<std::uint64_t, std::string> sentInputs;
    int resendConflicts = 0;

private:
    bool fail(const char* reason) const
    {
        std::printf("  client session=%u battle=%u ticks=%llu\n", m_session, m_battleId,
                    static_cast<unsigned long long>(ticks));
        expect(false, reason);
        return false;
    }

    static constexpr std::uint32_t kMaxCatchUpFrames = 4;
    // 任意的本地时钟基准，避免偏移样本落在 0 附近。
    static constexpr std::uint64_t kClockBaseMs = 5000000;

    // 自上次 update 以来累计的网络回调耗时，update 时并入同一渲染帧的总耗时。
    double m_frameMsSoFar = 0.0;
    std::uint32_t m_session = 0;
    std::int64_t m_domainOffsetMs = 0;
    mugen::sim::net::LocalDelayMode m_localDelayMode;
    std::uint32_t m_battleId = 0;
    std::uint32_t m_localSlot = 0;
    std::uint32_t m_frameMs = 33;
    bool m_started = false;
    bool m_awaitSnapshot = false;
    std::unique_ptr<mugen::sim::net::NetBattleSync> m_sync;
    mugen::sim::InputSampler m_sampler;
};

mugen::sim::TransformComponent heroTransform(const mugen::sim::World& world, std::uint32_t slot)
{
    const auto entity = mugen::sim::view::playerEntity(world, slot);
    return world.ecs().get<mugen::sim::TransformComponent>(entity);
}

// 三帧方向点动：先预测到松开后的静止帧，再交付真实房间确认包。只度量逻辑轨迹。
void testShortTapConfirmedTrajectory()
{
    using namespace mugen::sim;
    constexpr std::uint32_t kBattleId = 102;
    constexpr std::uint32_t kMover = 1001;
    constexpr std::uint32_t kObserver = 1002;
    constexpr std::uint32_t kPress = mugen::sim::net::kHashInterval;
    constexpr std::uint32_t kRelease = kPress + 3;
    constexpr std::uint32_t kEnd = kRelease + 3;
    constexpr Micros kTickUs = static_cast<Micros>(battle::kBattleFrameMs) * 1000 + 1;
    constexpr float kTickSec = static_cast<float>(kTickUs) / 1000000.0f;

    std::printf("--- scenario: late short-tap confirmation trajectory\n");
    Micros now = 0;
    Wire wire;
    WireSender sender(wire, now, 0);
    auto room = battle::BattleRoom::create(sender, makeDuelConfig(kBattleId));
    expect(room != nullptr, "short tap: room created");
    if (!room)
        return;
    TestClient grouped(kObserver, 0), split(kObserver, 0);
    room->markReady(kMover);
    room->markReady(kObserver);
    room->tick(kTickSec);
    const auto starts = wire.popDue(now);
    const auto start = std::find_if(starts.begin(), starts.end(), [](const Message& message) {
        return message.kind == Message::Kind::Start && message.session == kObserver;
    });
    expect(start != starts.end(), "short tap: observer receives the start push");
    if (start == starts.end() || !grouped.deliver(*start, now) || !split.deliver(*start, now))
        return;

    const auto advance = [&](std::uint32_t frame) {
        const bool ok = grouped.sync().session().advanceTo(frame) && split.sync().session().advanceTo(frame);
        if (!ok)
            expect(false, "short tap: observers reach the target simulation frame");
        return ok;
    };
    const auto submitDirection = [&](std::uint32_t frame, InputDirection direction) {
        PlayerInput input;
        input.slot = 0;
        input.direction = direction;
        PB::Battle::BattleInputPush push;
        push.set_battle_id(kBattleId);
        auto* entry = push.add_inputs();
        entry->set_frame(frame);
        entry->set_input(mugen::sim::net::encodePlayerInput(input));
        room->submitInput(kMover, push);
    };

    const auto before = heroTransform(room->authority().world(), 0);
    const auto direction = before.towardX > 0 ? InputDirection::Right : InputDirection::Left;
    const auto sign = mugen::Fixed::fromInt(before.towardX);
    using Push = PB::Battle::BattleFramesPush;
    struct Sample
    {
        TransformComponent pose;
        std::uint64_t hash;
        Push push;
    };
    std::array<Sample, kEnd - kPress + 1> samples;
    for (std::uint32_t frame = 1; frame <= kEnd; ++frame)
    {
        if (frame == kPress)
            submitDirection(frame, direction);
        else if (frame == kRelease)
            submitDirection(frame, InputDirection::Neutral);
        now += kTickUs;
        room->tick(kTickSec);
        const auto messages = wire.popDue(now);
        const auto message = std::find_if(messages.begin(), messages.end(), [](const Message& value) {
            return value.kind == Message::Kind::Frames && value.session == kObserver;
        });
        const bool ticked = room->authority().currentFrame() == frame && message != messages.end();
        if (!ticked)
        {
            expect(false, "short tap: room emits the expected frame");
            return;
        }
        if (frame < kPress)
        {
            if (!advance(frame) || !grouped.deliver(*message, now) || !split.deliver(*message, now))
                return;
            continue;
        }
        auto& sample = samples[frame - kPress];
        sample.pose = heroTransform(room->authority().world(), 0);
        sample.hash = room->authority().world().hash();
        const bool parsed = sample.push.ParseFromString(message->bytes) && sample.push.frames_size() == 1 &&
                            sample.push.frames(0).frame() == frame;
        expect(parsed, "short tap: packet contains exactly the sampled authoritative frame");
        if (!parsed)
            return;
    }

    const auto baseX = heroTransform(grouped.sync().session().world(), 0).position.x;
    if (!advance(kEnd))
        return;
    expect(heroTransform(grouped.sync().session().world(), 0).position.x == baseX &&
               heroTransform(split.sync().session().world(), 0).position.x == baseX &&
               grouped.sync().authoritativeThrough() == kPress - 1 && split.sync().authoritativeThrough() == kPress - 1,
           "short tap: neither neutral prediction nor advancing the world confirms the missing tap");

    const auto batch = [&](std::uint32_t first, std::uint32_t last) {
        Push push = samples[last - kPress].push;
        push.clear_frames();
        push.clear_hashes();
        for (auto frame = first; frame <= last; ++frame)
        {
            const auto& source = samples[frame - kPress].push;
            *push.add_frames() = source.frames(0);
            for (const auto& hash : source.hashes())
                *push.add_hashes() = hash;
        }
        return push;
    };
    if (!grouped.onFrames(batch(kPress, kEnd), now))
        return;
    if (!split.onFrames(samples.back().push, now))
        return;
    World unconfirmed;
    expect(split.sync().session().hasCompleteFrame(kEnd) && split.sync().authoritativeThrough() == kPress - 1 &&
               split.sync().session().stats().rollbacks == 0 && !split.sync().copyAuthoritativeWorldAt(kEnd, unconfirmed),
           "short tap: an early tail frame is complete but cannot skip the confirmation gap");
    if (!split.onFrames(batch(kPress, kRelease - 1), now))
        return;
    expect(split.sync().authoritativeThrough() == kRelease - 1 && split.sync().session().stats().rollbacks == 1,
           "short tap: the first split batch repairs the press without confirming the missing release");
    const float splitBeforeRelease = split.heroXZ(0).first;
    if (!split.onFrames(batch(kRelease, kEnd - 1), now))
        return;

    const auto travel = (samples.back().pose.position.x - baseX) * sign;
    const float overrun = (splitBeforeRelease - split.heroXZ(0).first) * static_cast<float>(before.towardX);
    const auto& groupedStats = grouped.sync().session().stats();
    const auto& splitStats   = split.sync().session().stats();
    std::printf("  short tap: travel=%.2f overrun=%.2f grouped rollbacks/resim=%llu/%llu split=%llu/%llu\n",
                travel.toFloatForRender(), overrun, static_cast<unsigned long long>(groupedStats.rollbacks),
                static_cast<unsigned long long>(groupedStats.resimFrames),
                static_cast<unsigned long long>(splitStats.rollbacks),
                static_cast<unsigned long long>(splitStats.resimFrames));
    expect(travel > mugen::Fixed{} && samples.back().pose.position.x == samples[samples.size() - 2].pose.position.x,
           "short tap: the authority moves in the requested direction and settles after release");
    expect(overrun > 0.0f && groupedStats.rollbacks == 1 && groupedStats.resimFrames == kEnd - kPress + 1 &&
               splitStats.rollbacks == 2 && splitStats.resimFrames == groupedStats.resimFrames + kEnd - kRelease + 1,
           "short tap: split confirmation corrects the predicted overrun; a combined push rolls back once");
    expect(room->authority().inputStats(0).lateInputs == 0,
           "short tap: only downlink confirmation is late, not the sampled authority input");

    for (auto* client : {&grouped, &split})
    {
        const auto& sync = client->sync();
        expect(sync.authoritativeThrough() == kEnd && sync.session().currentFrame() == kEnd,
               "short tap: filling the gap confirms through the previously received tail without advancing simulation");
        expect(client->comparedHashFrames.size() == 1 && client->comparedHashFrames.contains(kPress),
               "short tap: the periodic server hash on the press frame actually matches");
        for (auto frame = kPress; frame <= kEnd; ++frame)
        {
            const auto& sample = samples[frame - kPress];
            World confirmed;
            const bool copied = sync.copyAuthoritativeWorldAt(frame, confirmed);
            expect(copied, "short tap: each repaired frame has an exact authoritative snapshot");
            if (!copied)
                return;
            const auto pose = heroTransform(confirmed, 0);
            expect(sample.hash != 0 && confirmed.hash() == sample.hash && confirmed.frame() == frame &&
                       pose.position.x == sample.pose.position.x && pose.position.z == sample.pose.position.z,
                   "short tap: confirmed hash and horizontal trajectory match the authority frame by frame");
        }

        const auto rollbacks = sync.session().stats().rollbacks;
        const auto resim = sync.session().stats().resimFrames;
        const auto corrections = client->remoteCorrections;
        // 已模拟的同帧重发仍在窗口内；不应再产生重推或位置纠正，也不能算新的 hash 覆盖帧。
        now += kTickUs;
        if (!client->deliver(*start, now) || !client->onFrames(batch(kPress, kRelease), now))
            return;
        const auto& repeated = client->sync();
        expect(repeated.authoritativeThrough() == kEnd && repeated.session().currentFrame() == kEnd &&
                   repeated.session().hash() == samples.back().hash && repeated.session().stats().rollbacks == rollbacks &&
                   repeated.session().stats().resimFrames == resim && client->remoteCorrections == corrections &&
                   client->comparedHashFrames.size() == 1,
               "short tap: repeated start and confirmed frames neither reset nor correct the same frame again");
    }
}

// 以给定单向时延与时钟域偏移运行一场决斗：槽位 0 在 pressAt 后持续朝对手方向移动。
void runDuelScenario(const char* label, Micros latencyUs, std::int64_t clockDomainOffsetMs, Micros startStallUs = 0)
{
    std::printf("--- scenario: %s (latency %lld us, clock offset %lld ms, start stall %lld us)\n",
                label,
                static_cast<long long>(latencyUs),
                static_cast<long long>(clockDomainOffsetMs),
                static_cast<long long>(startStallUs));

    Micros now = 0;
    Wire toClients;
    Wire toServer;
    WireSender sender(toClients, now, latencyUs);

    auto room = battle::BattleRoom::create(sender, makeDuelConfig(100));
    expect(room != nullptr, "room created for net scenario");
    if (!room)
        return;

    std::vector<std::unique_ptr<TestClient>> clients;
    clients.push_back(std::make_unique<TestClient>(1001, clockDomainOffsetMs));
    clients.push_back(std::make_unique<TestClient>(1002, clockDomainOffsetMs));
    room->markReady(1001);
    room->markReady(1002);

    constexpr Micros kServerTickUs = 33333;  // 与 battle 服 tick_rate=30 一致。
    constexpr Micros kClientTickUs = 16667;  // 客户端 60 FPS。
    // 客户端收到开始包后的主线程阻塞（地图 / 骨骼同步加载），期间不收包也不推进。
    Micros stallUntil      = 0;
    const Micros kPressAt  = 1000000 + startStallUs;
    const Micros kEndAt    = 4000000 + startStallUs;

    Micros nextServerTick = 0;
    Micros nextClientTick = 0;
    bool pressed          = false;
    mugen::sim::TransformComponent clientBefore{};
    mugen::sim::TransformComponent serverBefore{};
    // 朝对手方向（出生朝向）移动，保证不会撞到地图边界。
    std::int32_t moveSign = 1;

    for (now = 0; now <= kEndAt; now += 1000)
    {
        const bool clientBlocked = now < stallUntil;
        for (auto& message : clientBlocked ? std::vector<Message>{} : toClients.popDue(now))
        {
            auto& client = *clients[message.session == 1001 ? 0 : 1];
            if (!client.deliver(message, now))
                return;
            if (message.kind == Message::Kind::Start)
                stallUntil = now + startStallUs;
        }
        for (auto& message : toServer.popDue(now))
        {
            PB::Battle::BattleInputPush push;
            push.ParseFromString(message.bytes);
            room->submitInput(message.session, push);
        }

        if (now >= nextServerTick)
        {
            room->tick(1.0f / 30.0f);
            nextServerTick += kServerTickUs;
        }
        if (now >= nextClientTick && !clientBlocked)
        {
            for (auto& client : clients)
            {
                std::string bytes;
                if (client->update(now, bytes))
                    toServer.push(now + latencyUs, {Message::Kind::Input, client->session(), std::move(bytes)});
            }
            nextClientTick += kClientTickUs;
        }

        if (!pressed && now >= kPressAt && clients[0]->started())
        {
            pressed      = true;
            clientBefore = heroTransform(clients[0]->sync().session().world(), 0);
            serverBefore = heroTransform(room->authority().world(), 0);
            moveSign     = clientBefore.towardX;
            clients[0]->setKey(moveSign > 0 ? mugen::sim::DirectionKey::Right : mugen::sim::DirectionKey::Left, true);
        }
    }

    expect(clients[0]->started() && clients[1]->started(), "both clients received start");
    if (!(clients[0]->started() && clients[1]->started()))
        return;

    const auto& stats = clients[0]->sync().session().stats();
    std::printf("client0 frame=%llu confirmed=%llu server=%llu rollbacks=%llu mispredict=%llu stalls=%llu\n",
                static_cast<unsigned long long>(clients[0]->sync().session().currentFrame()),
                static_cast<unsigned long long>(clients[0]->sync().session().confirmedFrame()),
                static_cast<unsigned long long>(room->authority().currentFrame()),
                static_cast<unsigned long long>(stats.rollbacks),
                static_cast<unsigned long long>(stats.mispredictions),
                static_cast<unsigned long long>(stats.stalls));

    const auto clientAfter = heroTransform(clients[0]->sync().session().world(), 0);
    const auto serverAfter = heroTransform(room->authority().world(), 0);
    std::printf("hero0 x: client %.2f -> %.2f, server %.2f -> %.2f\n",
                clientBefore.position.x.toFloatForRender(),
                clientAfter.position.x.toFloatForRender(),
                serverBefore.position.x.toFloatForRender(),
                serverAfter.position.x.toFloatForRender());
    const auto moved = mugen::Fixed::fromInt(20);
    expect((clientAfter.position.x - clientBefore.position.x) * mugen::Fixed::fromInt(moveSign) > moved,
           "local move changes local hero position in client world");
    expect((serverAfter.position.x - serverBefore.position.x) * mugen::Fixed::fromInt(moveSign) > moved,
           "local move changes hero position in server world");

    // 对端客户端也能看到权威结果：槽位 0 的位置朝对手移动。
    const auto peerAfter = heroTransform(clients[1]->sync().session().world(), 0);
    expect((peerAfter.position.x - serverBefore.position.x) * mugen::Fixed::fromInt(moveSign) > moved,
           "remote client sees the moving hero");
    expect(clients[0]->hashMismatches == 0 && clients[1]->hashMismatches == 0, "no client hash mismatch");
    expect(!clients[0]->comparedHashFrames.empty() && !clients[1]->comparedHashFrames.empty(),
           "both duel clients compared server hashes");
    expect(sender.snapshots == 0, "no resync snapshot requested");
}


// 打印单个客户端的回滚与耗时度量；seconds 为战斗持续的模拟秒数。
void printClientPerf(const char* name, TestClient& client, double seconds)
{
    const auto& stats = client.sync().session().stats();
    const auto& perf  = client.perf;
    const double perRollback = stats.rollbacks > 0 ? static_cast<double>(stats.resimFrames) / stats.rollbacks : 0.0;
    std::printf(
        "  %s: rollbacks=%llu (%.1f/s) mispredict=%llu (local=%llu) resim/rollback=%.1f maxDepth=%llu maxResimInCall=%llu "
        "stalls=%llu maxCatchUp=%llu\n",
        name,
        static_cast<unsigned long long>(stats.rollbacks),
        static_cast<double>(stats.rollbacks) / seconds,
        static_cast<unsigned long long>(stats.mispredictions),
        static_cast<unsigned long long>(stats.localMispredictions),
        perRollback,
        static_cast<unsigned long long>(stats.maxDepth),
        static_cast<unsigned long long>(perf.maxResimInCall),
        static_cast<unsigned long long>(stats.stalls),
        static_cast<unsigned long long>(perf.maxCatchUp));
    std::printf(
        "  %s: update avg=%.3fms max=%.3fms (n=%llu) | frames-push avg=%.3fms max=%.3fms (n=%llu) | worst render "
        "frame=%.3fms\n",
        name,
        perf.updateCalls > 0 ? perf.updateMsTotal / perf.updateCalls : 0.0,
        perf.updateMsMax,
        static_cast<unsigned long long>(perf.updateCalls),
        perf.framesCalls > 0 ? perf.framesMsTotal / perf.framesCalls : 0.0,
        perf.framesMsMax,
        static_cast<unsigned long long>(perf.framesCalls),
        perf.frameMsMax);
}

// 普通攻击连点场景：槽位 0 先朝对手移动进入攻击距离，随后以固定节奏连点普攻；槽位 1 保持空闲。
// 因此客户端 0 的错误预测只可能来自本地攻击被服务器改写，客户端 1 的错误预测来自对端攻击。
void runAttackSpamScenario(const char* label, Micros latencyUs, std::int64_t clockDomainOffsetMs,
                           bool expectLocalAccepted = false, std::int32_t attackerClass = 1, std::int32_t defenderClass = 2)
{
    std::printf("--- scenario: %s (latency %lld us)\n", label, static_cast<long long>(latencyUs));

    Micros now = 0;
    Wire toClients;
    Wire toServer;
    WireSender sender(toClients, now, latencyUs);

    auto config = makeDuelConfig(300);
    config.players[0].classId = attackerClass;
    config.players[1].classId = defenderClass;
    setDefaultLoadout(config.players[0]);
    setDefaultLoadout(config.players[1]);
    auto room = battle::BattleRoom::create(sender, config);
    expect(room != nullptr, "room created for attack spam scenario");
    if (!room)
        return;

    std::vector<std::unique_ptr<TestClient>> clients;
    clients.push_back(std::make_unique<TestClient>(1001, clockDomainOffsetMs));
    clients.push_back(std::make_unique<TestClient>(1002, clockDomainOffsetMs));
    room->markReady(1001);
    room->markReady(1002);

    constexpr Micros kServerTickUs = 33333;
    constexpr Micros kClientTickUs = 16667;
    constexpr Micros kApproachAt   = 1000000;
    constexpr Micros kApproachEnd  = 6000000;
    constexpr Micros kSpamBegin    = 6300000;
    constexpr Micros kSpamPeriod   = 300000;  // 约每 0.3s 一次轻点。
    constexpr Micros kSpamHold     = 50000;
    constexpr Micros kEndAt        = 14000000;

    Micros nextServerTick = 0;
    Micros nextClientTick = 0;
    bool approaching      = false;
    bool approachDone     = false;
    std::set<std::string> seenMotions;
    PresenterProbe serverProbe;
    bool keyDown          = false;
    Micros lastPress      = 0;
    mugen::sim::DirectionKey approachKey = mugen::sim::DirectionKey::Right;

    for (now = 0; now <= kEndAt; now += 1000)
    {
        for (auto& message : toClients.popDue(now))
        {
            auto& client = *clients[message.session == 1001 ? 0 : 1];
            if (!client.deliver(message, now))
                return;
        }
        for (auto& message : toServer.popDue(now))
        {
            PB::Battle::BattleInputPush push;
            push.ParseFromString(message.bytes);
            room->submitInput(message.session, push);
        }
        if (now >= nextServerTick)
        {
            room->tick(1.0f / 30.0f);
            nextServerTick += kServerTickUs;
        }
        if (now >= nextClientTick)
        {
            for (auto& client : clients)
            {
                std::string bytes;
                if (client->update(now, bytes))
                    toServer.push(now + latencyUs, {Message::Kind::Input, client->session(), std::move(bytes)});
            }
            serverProbe.observe(const_cast<mugen::sim::World&>(room->authority().world()));
            nextClientTick += kClientTickUs;
        }

        if (!clients[0]->started())
            continue;
        if (now % 1000 == 0)
        {
            const auto& w     = room->authority().world();
            const auto entity0 = mugen::sim::view::playerEntity(w, 0);
            const auto entity1 = mugen::sim::view::playerEntity(w, 1);
            seenMotions.insert(w.ecs().get<mugen::sim::MotionStateComponent>(entity0).motionName + "/" +
                               w.ecs().get<mugen::sim::MotionStateComponent>(entity1).motionName);
        }
        if (!approaching && now >= kApproachAt)
        {
            approaching = true;
            const auto self   = heroTransform(clients[0]->sync().session().world(), 0);
            const auto target = heroTransform(clients[0]->sync().session().world(), 1);
            approachKey = target.position.x > self.position.x ? mugen::sim::DirectionKey::Right : mugen::sim::DirectionKey::Left;
            clients[0]->setKey(approachKey, true);
        }
        // 进入攻击距离（约 120 单位）后松开方向键开始连点，保证攻击能够命中。
        if (approaching && !approachDone)
        {
            const auto self   = heroTransform(clients[0]->sync().session().world(), 0);
            const auto target = heroTransform(clients[0]->sync().session().world(), 1);
            const auto gap    = self.position.x > target.position.x ? self.position.x - target.position.x
                                                                    : target.position.x - self.position.x;
            if (gap < mugen::Fixed::fromInt(120) || now >= kApproachEnd)
            {
                std::printf("  approach done at t=%lldms gap=%.1f hero0.x=%.1f\n", static_cast<long long>(now / 1000),
                            gap.toFloatForRender(), self.position.x.toFloatForRender());
                approachDone = true;
                clients[0]->setKey(approachKey, false);
            }
        }
        if (now >= kSpamBegin)
        {
            if (!keyDown && now - lastPress >= kSpamPeriod)
            {
                keyDown   = true;
                lastPress = now;
                clients[0]->setKey(mugen::sim::InputKey::Attack, true);
            }
            else if (keyDown && now - lastPress >= kSpamHold)
            {
                keyDown = false;
                clients[0]->setKey(mugen::sim::InputKey::Attack, false);
            }
        }
    }

    std::printf("  distinct (attacker/defender) motion pairs seen on server: %zu\n", seenMotions.size());
    const double seconds = static_cast<double>(kEndAt - kSpamBegin) / 1.0e6;
    std::printf("  spam window %.1fs, server frame=%llu\n", seconds,
                static_cast<unsigned long long>(room->authority().currentFrame()));
    {
        // 确认攻击确实命中：统计客户端 1 看到的受击数字事件与世界内实体数。
        std::size_t hurt = 0;
        const auto& events = clients[1]->sync().session().eventsToPresent();
        for (const auto& event : events)
            if (std::holds_alternative<mugen::sim::HurtNumber>(event.payload))
                ++hurt;
        std::size_t entities = 0;
        clients[1]->sync().session().world().ecs().each<mugen::sim::TransformComponent>(
            [&](mugen::Entity, const mugen::sim::TransformComponent&) { ++entities; });
        const auto a = heroTransform(clients[1]->sync().session().world(), 0);
        const auto b = heroTransform(clients[1]->sync().session().world(), 1);
        {
            const auto& world = clients[1]->sync().session().world();
            const auto hero0  = mugen::sim::view::playerEntity(world, 0);
            const auto hero1  = mugen::sim::view::playerEntity(world, 1);
            std::printf("  hero1 hp=%.1f/%.1f hero0 motion=%s\n",
                        world.ecs().get<mugen::sim::HealthComponent>(hero1).hp.toFloatForRender(),
                        world.ecs().get<mugen::sim::HealthComponent>(hero1).maxHp.toFloatForRender(),
                        world.ecs().get<mugen::sim::MotionStateComponent>(hero0).motionName.c_str());
        }
        std::printf("  hero0 z=%.1f toward=%d | hero1 z=%.1f toward=%d\n", a.position.z.toFloatForRender(), a.towardX,
                    b.position.z.toFloatForRender(), b.towardX);
        std::printf("  client1 world: events=%zu hurtNumbers=%zu entities=%zu hero0.x=%.1f hero1.x=%.1f\n",
                    events.size(), hurt, entities, a.position.x.toFloatForRender(), b.position.x.toFloatForRender());
    }
    {
        // 单次操作成本探针：在战斗进行中的世界上测量克隆 / 哈希 / 序列化 / 单帧推进耗时。
        const mugen::sim::World& live = clients[1]->sync().session().world();
        constexpr int kIters          = 500;
        auto begin                    = std::chrono::steady_clock::now();
        for (int i = 0; i < kIters; ++i)
        {
            mugen::sim::World copy = live;
            if (copy.ecs().singleton<mugen::sim::WorldClock>().frame == ~0ull)
                std::printf("unreachable\n");
        }
        const double cloneUs = elapsedMs(begin) * 1000.0 / kIters;
        begin                = std::chrono::steady_clock::now();
        std::uint64_t sink   = 0;
        for (int i = 0; i < kIters; ++i)
            sink ^= live.hash();
        const double hashUs = elapsedMs(begin) * 1000.0 / kIters;
        begin               = std::chrono::steady_clock::now();
        for (int i = 0; i < kIters; ++i)
        {
            mugen::ByteBuffer buffer;
            live.serialize(buffer);
            sink ^= buffer.len();
        }
        const double serializeUs = elapsedMs(begin) * 1000.0 / kIters;
        mugen::sim::World scratch = live;
        begin                     = std::chrono::steady_clock::now();
        for (int i = 0; i < kIters; ++i)
        {
            mugen::sim::FrameInput input;
            input.frame = scratch.ecs().singleton<mugen::sim::WorldClock>().frame + 1;
            input.players.resize(2);
            input.players[0].slot = 0;
            input.players[1].slot = 1;
            scratch.tick(input);
        }
        const double tickUs = elapsedMs(begin) * 1000.0 / kIters;
        std::printf("  op cost (us): clone=%.1f hash=%.1f serialize=%.1f tick=%.1f (sink %llu)\n", cloneUs, hashUs,
                    serializeUs, tickUs, static_cast<unsigned long long>(sink & 1));
    }
    std::printf("  presenter churn (created/removed/motionChanges): server-ref=%llu/%llu/%llu client0=%llu/%llu/%llu "
                "client1=%llu/%llu/%llu\n",
                static_cast<unsigned long long>(serverProbe.created), static_cast<unsigned long long>(serverProbe.removed),
                static_cast<unsigned long long>(serverProbe.motionChanges),
                static_cast<unsigned long long>(clients[0]->probe.created),
                static_cast<unsigned long long>(clients[0]->probe.removed),
                static_cast<unsigned long long>(clients[0]->probe.motionChanges),
                static_cast<unsigned long long>(clients[1]->probe.created),
                static_cast<unsigned long long>(clients[1]->probe.removed),
                static_cast<unsigned long long>(clients[1]->probe.motionChanges));
    printClientPerf("client0(local spammer)", *clients[0], static_cast<double>(kEndAt) / 1.0e6);
    printClientPerf("client1(remote observer)", *clients[1], static_cast<double>(kEndAt) / 1.0e6);

    expect(clients[0]->hashMismatches == 0 && clients[1]->hashMismatches == 0, "attack spam: no hash mismatch");
    expect(!clients[0]->comparedHashFrames.empty() && !clients[1]->comparedHashFrames.empty(),
           "attack spam: both clients compared server hashes");
    expect(sender.snapshots == 0, "attack spam: no resync snapshot requested");
    if (expectLocalAccepted)
    {
        const auto& local  = clients[0]->sync().session().stats();
        const auto& remote = clients[1]->sync().session().stats();
        expect(local.localMispredictions == 0 && local.rollbacks == 0,
               "attack spam: accepted local inputs never mispredict or roll back");
        // 对端攻击是边缘输入，空输入预测必然错误：每次点击一次回滚，深度约为输入延迟加单向时延。
        expect(remote.remoteMispredictions > 10, "attack spam: remote attacks mispredict as expected");
        expect(remote.resimFrames <= remote.rollbacks * 8, "attack spam: each rollback resimulates at most 8 frames");
        // 回滚不应让表现层重建实体：可见实体的创建 / 销毁次数与权威世界基本一致。
        expect(clients[1]->probe.created <= serverProbe.created + 3 && clients[1]->probe.removed <= serverProbe.removed + 3,
               "attack spam: rollbacks do not churn presenter entities");
    }
}

// 断线重连场景：槽位 1 的客户端在 kDropAt 掉线（战斗继续、角色待机），在 kRejoinAt 由全新客户端
// 用新会话接入（开始参数 + 快照），之后新客户端移动角色。全程不得出现哈希不一致，
// 重连客户端不得从帧 0 重新模拟。
void runReconnectScenario(const char* label, Micros latencyUs, std::int64_t clockDomainOffsetMs)
{
    std::printf("--- scenario: %s (latency %lld us, clock offset %lld ms)\n",
                label,
                static_cast<long long>(latencyUs),
                static_cast<long long>(clockDomainOffsetMs));

    constexpr std::uint32_t kPeerSession   = 1001;
    constexpr std::uint32_t kOldSession    = 1002;
    constexpr std::uint32_t kNewSession    = 2002;
    constexpr std::int64_t kRejoinPlayerId = 22;

    Micros now = 0;
    Wire toClients;
    Wire toServer;
    WireSender sender(toClients, now, latencyUs);

    auto room = battle::BattleRoom::create(sender, makeDuelConfig(200));
    expect(room != nullptr, "room created for reconnect scenario");
    if (!room)
        return;

    std::vector<std::unique_ptr<TestClient>> clients;
    clients.push_back(std::make_unique<TestClient>(kPeerSession, clockDomainOffsetMs));
    clients.push_back(std::make_unique<TestClient>(kOldSession, clockDomainOffsetMs));
    room->markReady(kPeerSession);
    room->markReady(kOldSession);

    constexpr Micros kServerTickUs = 33333;
    constexpr Micros kClientTickUs = 16667;
    constexpr Micros kPeerPressAt  = 1500000;
    constexpr Micros kDropAt       = 2500000;
    // 掉线期间对端继续移动，战斗已推进上百帧，重连后帧号远大于 0。
    constexpr Micros kPeerReleaseAt = 4500000;
    constexpr Micros kRejoinAt      = 7000000;
    constexpr Micros kRejoinPressAt = 9000000;
    constexpr Micros kEndAt         = 12000000;

    Micros nextServerTick = 0;
    Micros nextClientTick = 0;
    bool peerPressed      = false;
    bool peerReleased     = false;
    bool dropped          = false;
    bool rejoined         = false;
    bool rejoinPressed    = false;
    std::uint64_t serverFrameAtRejoin = 0;
    float rejoinHeroBefore            = 0.0f;
    int rejoinMoveSign                = 1;

    auto findClient = [&](std::uint32_t session) -> TestClient* {
        for (auto& c : clients)
            if (c && c->session() == session)
                return c.get();
        return nullptr;
    };

    for (now = 0; now <= kEndAt; now += 1000)
    {
        for (auto& message : toClients.popDue(now))
        {
            TestClient* client = findClient(message.session);
            if (!client)
                continue;  // 掉线客户端：在途消息丢弃。
            if (!client->deliver(message, now))
                return;
        }
        for (auto& message : toServer.popDue(now))
        {
            if (message.kind == Message::Kind::Ready)
            {
                room->markReady(message.session);
                continue;
            }
            PB::Battle::BattleInputPush push;
            push.ParseFromString(message.bytes);
            room->submitInput(message.session, push);
        }

        if (now >= nextServerTick)
        {
            room->tick(1.0f / 30.0f);
            nextServerTick += kServerTickUs;
        }
        if (now >= nextClientTick)
        {
            for (auto& client : clients)
            {
                if (!client)
                    continue;
                std::string bytes;
                if (client->update(now, bytes))
                    toServer.push(now + latencyUs, {Message::Kind::Input, client->session(), std::move(bytes)});
            }
            nextClientTick += kClientTickUs;
        }

        if (!peerPressed && now >= kPeerPressAt && clients[0]->started())
        {
            peerPressed = true;
            const auto before = heroTransform(clients[0]->sync().session().world(), 0);
            clients[0]->setKey(before.towardX > 0 ? mugen::sim::DirectionKey::Right : mugen::sim::DirectionKey::Left, true);
        }
        if (peerPressed && !peerReleased && now >= kPeerReleaseAt)
        {
            peerReleased = true;
            clients[0]->setKey(mugen::sim::DirectionKey::Right, false);
            clients[0]->setKey(mugen::sim::DirectionKey::Left, false);
        }
        if (!dropped && now >= kDropAt)
        {
            dropped = true;
            expect(!clients[1]->comparedHashFrames.empty() && clients[1]->hashMismatches == 0,
                   "old session compared server hashes before disconnect");
            clients[1].reset();  // 客户端进程消失
            room->setSessionOnline(kOldSession, false);
        }
        if (dropped && !rejoined && now >= kRejoinAt)
        {
            rejoined = true;
            std::uint32_t oldSession = 0;
            const auto result = room->rejoin(kRejoinPlayerId, kNewSession, oldSession);
            expect(result == battle::RejoinResult::Ok && oldSession == kOldSession, "server accepts the rejoin");
            serverFrameAtRejoin = room->authority().currentFrame();
            clients[1] = std::make_unique<TestClient>(kNewSession, clockDomainOffsetMs);
            // 新客户端进入战斗界面后发 BattleReadyReq。
            toServer.push(now + latencyUs, {Message::Kind::Ready, kNewSession, {}});
        }
        if (rejoined && !rejoinPressed && now >= kRejoinPressAt && clients[1] && clients[1]->started())
        {
            rejoinPressed   = true;
            const auto self = heroTransform(room->authority().world(), 1);
            rejoinHeroBefore = self.position.x.toFloatForRender();
            rejoinMoveSign   = self.towardX;
            clients[1]->setKey(rejoinMoveSign > 0 ? mugen::sim::DirectionKey::Right : mugen::sim::DirectionKey::Left, true);
        }
    }

    expect(rejoined && clients[1] != nullptr && clients[1]->started(), "rejoined client received the start push");
    if (!(rejoined && clients[1] && clients[1]->started()))
        return;
    auto& fresh = *clients[1];
    auto& peer  = *clients[0];

    std::printf("server frame at rejoin=%llu, fresh client frame after snapshot=%llu, ticks before snapshot=%llu\n",
                static_cast<unsigned long long>(serverFrameAtRejoin),
                static_cast<unsigned long long>(fresh.frameAfterSnapshot),
                static_cast<unsigned long long>(fresh.ticksBeforeSnapshot));
    expect(sender.snapshots == 1, "exactly one snapshot sent (rejoin sync)");
    expect(serverFrameAtRejoin > 150, "battle ran on while the slot was offline");
    expect(fresh.frameAfterSnapshot >= serverFrameAtRejoin, "rejoined client loads a snapshot far ahead of frame 0");
    expect(fresh.ticksBeforeSnapshot == 0, "rejoined client never simulates from frame 0");
    expect(fresh.ticks < 700, "rejoined client only simulates frames after the snapshot");

    const std::uint64_t serverFrame = room->authority().currentFrame();
    const std::uint64_t clientFrame = fresh.sync().session().currentFrame();
    const std::uint64_t lead        = clientFrame > serverFrame ? clientFrame - serverFrame : serverFrame - clientFrame;
    std::printf("end: server frame=%llu rejoined client frame=%llu confirmed=%llu\n",
                static_cast<unsigned long long>(serverFrame),
                static_cast<unsigned long long>(clientFrame),
                static_cast<unsigned long long>(fresh.sync().session().confirmedFrame()));
    expect(lead < 20, "rejoined client frame tracks the server frame");
    expect(fresh.sync().session().confirmedFrame() + 12 >= serverFrame, "rejoined client confirms server frames");

    const float heroAfter = heroTransform(room->authority().world(), 1).position.x.toFloatForRender();
    expect((heroAfter - rejoinHeroBefore) * static_cast<float>(rejoinMoveSign) > 20.0f,
           "rejoined player can move the character again");
    const float peerSees = heroTransform(peer.sync().session().world(), 1).position.x.toFloatForRender();
    expect((peerSees - rejoinHeroBefore) * static_cast<float>(rejoinMoveSign) > 20.0f,
           "peer client sees the rejoined player moving");
    const float freshSeesPeer = heroTransform(fresh.sync().session().world(), 0).position.x.toFloatForRender();
    const float serverPeer    = heroTransform(room->authority().world(), 0).position.x.toFloatForRender();
    expect(freshSeesPeer == serverPeer || std::abs(freshSeesPeer - serverPeer) < 80.0f,
           "rejoined client world matches the server for the peer hero");

    expect(peer.hashMismatches == 0 && fresh.hashMismatches == 0, "no hash mismatch across drop and rejoin");
    expect(fresh.comparedHashFrames.size() >= 3, "rejoined client actually compared several server hashes");
    expect(peer.comparedHashFrames.size() >= 10, "peer client compared hashes throughout");
    expect(!room->finished() && sender.snapshots == 1, "no forfeit and no extra resync");
}

// 自适应输入领先量场景：两名玩家持续做方向切换与攻击连点（命令几乎每隔几十毫秒就出现一次），
// 链路带抖动；kLatencySwitchAt 时双向基础时延切换为 latencyAfterUs（<0 表示不切换）。
// 收敛（或切换后稳定）之后，服务器不得再记录任何迟到输入，客户端本地输入也不得被服务器改写。
void runAdaptiveLeadScenario(const char* label, Micros latencyUs, Micros jitterUs, Micros latencyAfterUs = -1)
{
    std::printf("--- scenario: %s (one-way %lld us, jitter %lld us, after-switch %lld us)\n",
                label,
                static_cast<long long>(latencyUs),
                static_cast<long long>(jitterUs),
                static_cast<long long>(latencyAfterUs));

    Micros now = 0;
    Wire toClients;
    Wire toServer;
    WireSender sender(toClients, now, latencyUs, jitterUs);
    std::map<std::uint32_t, Link> upLinks;
    for (std::uint32_t session : {1001u, 1002u})
    {
        Link l;
        l.oneWayMs = latencyUs;
        l.jitterMs  = jitterUs;
        l.rng       = 9001u + session;
        upLinks.emplace(session, l);
    }

    auto room = battle::BattleRoom::create(sender, makeDuelConfig(400));
    expect(room != nullptr, "room created for adaptive lead scenario");
    if (!room)
        return;

    std::vector<std::unique_ptr<TestClient>> clients;
    clients.push_back(std::make_unique<TestClient>(1001, 0));
    clients.push_back(std::make_unique<TestClient>(1002, 55555));
    room->markReady(1001);
    room->markReady(1002);

    constexpr Micros kServerTickUs   = 33333;
    constexpr Micros kClientTickUs   = 16667;
    constexpr Micros kSwitchAt       = 8000000;
    constexpr Micros kSettleAfter    = 4500000;  // 收敛 / 切换后留给领先量调整的时间。
    constexpr Micros kEndAt          = 16000000;
    const Micros kFirstCheckAt       = kSettleAfter;
    const Micros kSecondCheckAt      = latencyAfterUs >= 0 ? kSwitchAt + kSettleAfter : kEndAt;

    Micros nextServerTick = 0;
    Micros nextClientTick = 0;
    bool switched         = false;
    // 稳定期起点的累计计数快照。
    struct Mark
    {
        bool taken = false;
        std::uint32_t late[2]  = {0, 0};
        std::uint32_t carried[2] = {0, 0};
        std::uint64_t localMispredict[2] = {0, 0};
        std::uint32_t lead[2] = {0, 0};
    } mark;
    std::uint32_t leadAtEnd[2] = {0, 0};

    auto takeMark = [&]() {
        mark.taken = true;
        for (std::size_t i = 0; i < 2; ++i)
        {
            const auto& st      = room->authority().inputStats(static_cast<std::uint32_t>(i));
            mark.late[i]        = st.lateInputs;
            mark.carried[i]     = st.carriedInputs;
            mark.localMispredict[i] = clients[i]->sync().session().stats().localMispredictions;
            mark.lead[i]        = clients[i]->sync().inputLeadFrames();
        }
    };

    for (now = 0; now <= kEndAt; now += 1000)
    {
        for (auto& message : toClients.popDue(now))
        {
            auto& client = *clients[message.session == 1001 ? 0 : 1];
            if (!client.deliver(message, now))
                return;
        }
        for (auto& message : toServer.popDue(now))
        {
            PB::Battle::BattleInputPush push;
            push.ParseFromString(message.bytes);
            room->submitInput(message.session, push);
        }
        if (now >= nextServerTick)
        {
            room->tick(1.0f / 30.0f);
            nextServerTick += kServerTickUs;
        }
        if (now >= nextClientTick)
        {
            for (auto& client : clients)
            {
                std::string bytes;
                if (client->update(now, bytes))
                    toServer.push(upLinks[client->session()].deliverAt(now),
                                  {Message::Kind::Input, client->session(), std::move(bytes)});
            }
            nextClientTick += kClientTickUs;
        }

        if (!clients[0]->started() || !clients[1]->started())
            continue;

        // 方向每 600ms 在左右之间切换，攻击键每 450ms 轻点一次（按住 60ms），两名玩家相位错开。
        for (std::size_t i = 0; i < 2; ++i)
        {
            const Micros t     = now + static_cast<Micros>(i) * 130000;
            const bool right   = (t / 600000) % 2 == 0;
            clients[i]->setKey(mugen::sim::DirectionKey::Right, right);
            clients[i]->setKey(mugen::sim::DirectionKey::Left, !right);
            clients[i]->setKey(mugen::sim::InputKey::Attack, (t % 450000) < 60000);
        }

        if (latencyAfterUs >= 0 && !switched && now >= kSwitchAt)
        {
            switched = true;
            sender.setLatency(latencyAfterUs);
            for (auto& [session, l] : upLinks)
                l.oneWayMs = latencyAfterUs;
        }
        // 第一个检查点：快照累计计数；到终点或切换后稳定点再比较。
        if (!mark.taken && now >= (latencyAfterUs >= 0 ? kSwitchAt + kSettleAfter : kFirstCheckAt))
            takeMark();
        if (now == kEndAt - 1000)
            for (std::size_t i = 0; i < 2; ++i)
                leadAtEnd[i] = clients[i]->sync().inputLeadFrames();
    }
    (void)kSecondCheckAt;

    const std::int64_t oneWayMs     = (switched ? latencyAfterUs : latencyUs) / 1000;
    const std::int64_t peakOneWayMs = std::max(latencyUs, latencyAfterUs) / 1000;
    for (std::size_t i = 0; i < 2; ++i)
    {
        const auto& st    = room->authority().inputStats(static_cast<std::uint32_t>(i));
        const auto& sync  = clients[i]->sync();
        const std::uint64_t local = sync.session().stats().localMispredictions;
        std::printf("  slot%zu: lead=%u (max %u, at-mark %u) rtt=%lldms jitter=%lldms | server late=%u (carried %u dropped %u) "
                    "| late after mark=%u carried after mark=%u | local mispredict total=%llu after mark=%llu | stalls=%llu\n",
                    i,
                    sync.inputLeadFrames(),
                    clients[i]->leadMax,
                    mark.lead[i],
                    static_cast<long long>(sync.rttMs()),
                    static_cast<long long>(sync.rttJitterMs()),
                    st.lateInputs,
                    st.carriedInputs,
                    st.droppedInputs,
                    st.lateInputs - mark.late[i],
                    st.carriedInputs - mark.carried[i],
                    static_cast<unsigned long long>(local),
                    static_cast<unsigned long long>(local - mark.localMispredict[i]),
                    static_cast<unsigned long long>(sync.session().stats().stalls));

        expect(st.lateInputs == mark.late[i], "adaptive lead: no late input after convergence");
        expect(local == mark.localMispredict[i], "adaptive lead: server never rewrites a local input after convergence");
        expect(clients[i]->resendConflicts == 0, "adaptive lead: every input frame is sent with exactly one content");
        // 领先量足以覆盖 RTT，但不过度：RTT（含抖动）帧数 + 少量余量以内。
        const std::int64_t rttFrames = (2 * peakOneWayMs + 2 * (jitterUs / 1000) + 32) / 33;
        expect(static_cast<std::int64_t>(sync.inputLeadFrames()) >= (2 * oneWayMs + 32) / 33,
               "adaptive lead: lead covers the round trip");
        expect(static_cast<std::int64_t>(clients[i]->leadMax) <= rttFrames + 10, "adaptive lead: lead does not run away");
        expect(clients[i]->hashMismatches == 0, "adaptive lead: no hash mismatch");
        // 链路变好后领先量要降下来（缩小是缓慢的，但稳定期结束时应已明显低于峰值）。
        if (latencyAfterUs >= 0 && latencyAfterUs < latencyUs)
            expect(sync.inputLeadFrames() + 6 <= clients[i]->leadMax, "adaptive lead: lead shrinks after the link recovers");
    }
    expect(sender.snapshots == 0, "adaptive lead: no resync snapshot requested");
    expect(clients[0]->comparedHashFrames.size() >= 10 && clients[1]->comparedHashFrames.size() >= 10,
           "adaptive lead: hashes compared");
}

// 本地玩家持续移动场景的度量：按「按键状态不变期间位置是否反向」检测被拉回。
struct PullbackTracker
{
    bool has = false;
    float lastPos[2]    = {0, 0};
    float lastMove[2]   = {0, 0};  // 各轴最近一次非零位移。
    std::uint32_t keys  = 0;
    int keysRun         = 0;
    // 累计度量。
    int events          = 0;
    float maxJump       = 0.0f;
    float sumJump       = 0.0f;

    // grace：按键状态变化后忽略方向反转的观察次数（本地输入延迟越大，英雄响应越晚，忽略越久）。
    void observe(float x, float z, std::uint32_t keyMask, int grace = 6)
    {
        if (!has)
        {
            has = true;
            lastPos[0] = x;
            lastPos[1] = z;
            keys = keyMask;
            return;
        }
        if (keyMask != keys)
        {
            keys    = keyMask;
            keysRun = 0;
            lastMove[0] = lastMove[1] = 0.0f;
        }
        else
            ++keysRun;
        const float cur[2] = {x - lastPos[0], z - lastPos[1]};
        for (int axis = 0; axis < 2; ++axis)
        {
            if (std::abs(cur[axis]) < 0.01f)
                continue;
            if (keysRun >= grace && lastMove[axis] * cur[axis] < 0.0f && std::abs(cur[axis]) > 0.05f)
            {
                ++events;
                maxJump = std::max(maxJump, std::abs(cur[axis]));
                sumJump += std::abs(cur[axis]);
            }
            lastMove[axis] = cur[axis];
        }
        lastPos[0] = x;
        lastPos[1] = z;
    }
};

// 当前（修复前）表现层的采样模型：墙钟锯齿 alpha + 逻辑帧门控的 previous/current。
struct LegacyPresenterModel
{
    float prev[2] = {0, 0}, cur[2] = {0, 0};
    std::uint64_t lastFrame = 0;
    bool has = false;
    float accum = 0.0f;

    void step(std::uint64_t frame, float x, float z, float deltaSec, float frameSec, float out[2])
    {
        if (!has)
        {
            has = true;
            prev[0] = cur[0] = x;
            prev[1] = cur[1] = z;
            lastFrame = frame;
        }
        else if (frame != lastFrame)
        {
            const bool snap = frame - lastFrame > 1;
            prev[0] = snap ? x : cur[0];
            prev[1] = snap ? z : cur[1];
            cur[0] = x;
            cur[1] = z;
            lastFrame = frame;
        }
        accum += deltaSec;
        if (accum >= frameSec)
            accum -= frameSec;
        const float alpha = accum / frameSec;
        out[0] = prev[0] + (cur[0] - prev[0]) * alpha;
        out[1] = prev[1] + (cur[1] - prev[1]) * alpha;
    }
};

struct MovementParams
{
    const char* label  = "";
    Micros latencyUs   = 0;
    Micros jitterUs    = 0;
    // 大于等于 0：kSwitchAt 时双向基础时延切换为该值。
    Micros latencyAfterUs = -1;
    // 摇杆式（每 120~400ms 随机换八方向 / 松开）或键盘式（按住 / 直接转向 / 松开）。
    bool joystick = false;
};

// 本地玩家持续移动场景：槽位 0 按脚本持续移动（起点就在领先量收敛期内），槽位 1 空闲，
// 链路带抖动。度量本地客户端的错误预测、回滚、位置被拉回次数（模拟世界与表现层各一份）。
void runMovementScenario(const MovementParams& params)
{
    std::printf("--- scenario: move %s (one-way %lld us, jitter %lld us, after-switch %lld us, %s)\n",
                params.label,
                static_cast<long long>(params.latencyUs),
                static_cast<long long>(params.jitterUs),
                static_cast<long long>(params.latencyAfterUs),
                params.joystick ? "joystick" : "keyboard");

    Micros now = 0;
    Wire toClients;
    Wire toServer;
    WireSender sender(toClients, now, params.latencyUs, params.jitterUs);
    std::map<std::uint32_t, Link> upLinks;
    for (std::uint32_t session : {1001u, 1002u})
    {
        Link l;
        l.oneWayMs = params.latencyUs;
        l.jitterMs  = params.jitterUs;
        l.rng       = 9001u + session;
        upLinks.emplace(session, l);
    }

    auto room = battle::BattleRoom::create(sender, makeDuelConfig(500));
    expect(room != nullptr, "room created for movement scenario");
    if (!room)
        return;

    std::vector<std::unique_ptr<TestClient>> clients;
    clients.push_back(std::make_unique<TestClient>(1001, 0));
    clients.push_back(std::make_unique<TestClient>(1002, 55555));
    room->markReady(1001);
    room->markReady(1002);

    constexpr Micros kServerTickUs = 33333;
    constexpr Micros kClientTickUs = 16667;
    constexpr Micros kSwitchAt     = 12000000;
    constexpr Micros kEndAt        = 22000000;
    // 收敛期：移动从启动即开始，量化「收敛之后」的稳态指标取该时刻之后的数据。
    const Micros kMarkAt = params.latencyAfterUs >= 0 ? kSwitchAt + 5000000 : 6000000;

    Micros nextServerTick = 0;
    Micros nextClientTick = 0;
    Micros moveStart      = -1;
    bool switched         = false;
    std::uint32_t scriptRng = 4242;

    PullbackTracker simAll, simAfter, dispAll, dispAfter, shownAll, shownAfter;
    LegacyPresenterModel legacy;
    // 近 1 秒的按键掩码历史（时间, 掩码），用于按本地输入延迟折算英雄响应的时刻。
    std::deque<std::pair<Micros, std::uint32_t>> maskHistory;
    struct Snapshot
    {
        bool taken = false;
        std::uint32_t late = 0, carried = 0, dropped = 0;
        std::uint64_t localMis = 0, rollbacks = 0;
        std::size_t corrections = 0;
    } mark;
    std::uint32_t leadAtMark = 0;

    // 脚本：返回 now 时刻应按住的方向键掩码（bit0 左 bit1 右 bit2 上 bit3 下）。
    std::uint32_t scriptMask = 0;
    Micros scriptNextAt      = 0;
    int scriptIndex          = 0;
    auto advanceScript = [&](Micros t) {
        if (t < scriptNextAt)
            return;
        if (params.joystick)
        {
            scriptRng = scriptRng * 1664525u + 1013904223u;
            const std::uint32_t r = scriptRng >> 8;
            static constexpr std::uint32_t kMasks[] = {0, 2, 2, 1, 1, 4, 8, 2 | 4, 2 | 8, 1 | 4, 1 | 8};
            scriptMask   = kMasks[r % (sizeof(kMasks) / sizeof(kMasks[0]))];
            scriptNextAt = t + 120000 + static_cast<Micros>((r >> 4) % 280000);
        }
        else
        {
            struct Step { std::uint32_t mask; Micros us; };
            static constexpr Step kSteps[] = {{2, 900000}, {0, 300000}, {1, 900000}, {2, 700000}, {8, 400000},
                                              {2 | 4, 600000}, {0, 500000}, {1, 1200000}, {2, 1500000}, {0, 400000}};
            const Step& s = kSteps[scriptIndex % (sizeof(kSteps) / sizeof(kSteps[0]))];
            ++scriptIndex;
            scriptMask   = s.mask;
            scriptNextAt = t + s.us;
        }
    };

    for (now = 0; now <= kEndAt; now += 1000)
    {
        for (auto& message : toClients.popDue(now))
        {
            auto& client = *clients[message.session == 1001 ? 0 : 1];
            if (!client.deliver(message, now))
                return;
        }
        for (auto& message : toServer.popDue(now))
        {
            PB::Battle::BattleInputPush push;
            push.ParseFromString(message.bytes);
            room->submitInput(message.session, push);
        }
        if (now >= nextServerTick)
        {
            room->tick(1.0f / 30.0f);
            nextServerTick += kServerTickUs;
        }
        if (now >= nextClientTick)
        {
            for (auto& client : clients)
            {
                std::string bytes;
                if (client->update(now, bytes))
                    toServer.push(upLinks[client->session()].deliverAt(now),
                                  {Message::Kind::Input, client->session(), std::move(bytes)});
            }
            nextClientTick += kClientTickUs;

            if (clients[0]->started())
            {
                // 本地输入延迟 D 让英雄晚 D 帧响应按键：拉回判定用「晚 D - 1 帧」的按键状态，
                // 使按键变化先于英雄转向被记录（留出一个余量），D 变化瞬间也不会把正常的延迟响应误判成拉回。
                maskHistory.emplace_back(now, scriptMask);
                const std::uint32_t delayFrames = clients[0]->sync().localInputDelayFrames();
                const int grace = 6 + static_cast<int>(delayFrames);
                const Micros shift = delayFrames > 1 ? static_cast<Micros>(delayFrames - 1) * 33000 : 0;
                std::uint32_t observedMask = maskHistory.front().second;
                for (const auto& [at, mask] : maskHistory)
                    if (at <= now - shift)
                        observedMask = mask;
                while (maskHistory.size() > 2 && maskHistory[1].first <= now - 1000000)
                    maskHistory.pop_front();
                const auto pos = clients[0]->heroXZ(0);
                simAll.observe(pos.first, pos.second, observedMask, grace);
                if (mark.taken)
                    simAfter.observe(pos.first, pos.second, observedMask, grace);
                float out[2];
                legacy.step(clients[0]->sync().session().currentFrame(), pos.first, pos.second, 0.016667f, 0.033f, out);
                dispAll.observe(out[0], out[1], observedMask, grace);
                if (mark.taken)
                    dispAfter.observe(out[0], out[1], observedMask, grace);
                const auto shown = clients[0]->presentStep(0.016667f);
                shownAll.observe(shown.first, shown.second, observedMask, grace);
                if (mark.taken)
                    shownAfter.observe(shown.first, shown.second, observedMask, grace);
            }
        }

        if (!clients[0]->started() || !clients[1]->started())
            continue;
        if (moveStart < 0)
            moveStart = now;
        advanceScript(now - moveStart);
        clients[0]->setKey(mugen::sim::DirectionKey::Left, (scriptMask & 1) != 0);
        clients[0]->setKey(mugen::sim::DirectionKey::Right, (scriptMask & 2) != 0);
        clients[0]->setKey(mugen::sim::DirectionKey::Up, (scriptMask & 4) != 0);
        clients[0]->setKey(mugen::sim::DirectionKey::Down, (scriptMask & 8) != 0);

        if (params.latencyAfterUs >= 0 && !switched && now >= kSwitchAt)
        {
            switched = true;
            sender.setLatency(params.latencyAfterUs);
            for (auto& [session, l] : upLinks)
                l.oneWayMs = params.latencyAfterUs;
        }
        if (!mark.taken && now >= kMarkAt)
        {
            mark.taken       = true;
            const auto& st   = room->authority().inputStats(0);
            mark.late        = st.lateInputs;
            mark.carried     = st.carriedInputs;
            mark.dropped     = st.droppedInputs;
            mark.localMis    = clients[0]->sync().session().stats().localMispredictions;
            mark.rollbacks   = clients[0]->sync().session().stats().rollbacks;
            mark.corrections = clients[0]->corrections.size();
            leadAtMark       = clients[0]->sync().inputLeadFrames();
        }
    }

    const auto& st    = room->authority().inputStats(0);
    const auto& stats = clients[0]->sync().session().stats();
    float corrMax = 0.0f, corrSum = 0.0f;
    std::size_t corrCount = 0;
    for (std::size_t i = mark.corrections; i < clients[0]->corrections.size(); ++i)
    {
        const float mag = std::abs(clients[0]->corrections[i].dx) + std::abs(clients[0]->corrections[i].dz);
        corrMax = std::max(corrMax, mag);
        corrSum += mag;
        ++corrCount;
    }
    std::printf("  lead: mark=%u max=%u end=%u rtt=%lldms jitter=%lldms | server slot0 late=%u carried=%u dropped=%u "
                "(after mark late=%u carried=%u dropped=%u)\n",
                leadAtMark, clients[0]->leadMax, clients[0]->sync().inputLeadFrames(),
                static_cast<long long>(clients[0]->sync().rttMs()),
                static_cast<long long>(clients[0]->sync().rttJitterMs()),
                st.lateInputs, st.carriedInputs, st.droppedInputs,
                st.lateInputs - mark.late, st.carriedInputs - mark.carried, st.droppedInputs - mark.dropped);
    std::printf("  local mispredict total=%llu after-mark=%llu | rollbacks total=%llu after-mark=%llu | hero corrections after-mark: "
                "n=%zu max=%.1f sum=%.1f\n",
                static_cast<unsigned long long>(stats.localMispredictions),
                static_cast<unsigned long long>(stats.localMispredictions - mark.localMis),
                static_cast<unsigned long long>(stats.rollbacks),
                static_cast<unsigned long long>(stats.rollbacks - mark.rollbacks),
                corrCount, corrMax, corrSum);
    std::printf("  pullbacks sim: total=%d (max %.1f) after-mark=%d (max %.1f sum %.1f) | legacy display: total=%d (max %.1f) "
                "after-mark=%d (max %.1f sum %.1f)\n",
                simAll.events, simAll.maxJump, simAfter.events, simAfter.maxJump, simAfter.sumJump,
                dispAll.events, dispAll.maxJump, dispAfter.events, dispAfter.maxJump, dispAfter.sumJump);
    std::printf("  pullbacks shown (tick-aligned alpha + smoothed corrections): total=%d (max %.1f sum %.1f) after-mark=%d (max %.1f sum %.1f)\n",
                shownAll.events, shownAll.maxJump, shownAll.sumJump, shownAfter.events, shownAfter.maxJump, shownAfter.sumJump);

    // 回归：领先量收敛之后，服务器不得再记录本地玩家的迟到输入，本地输入不被改写、英雄位置不被回滚，
    // 模拟位置与表现层显示位置都不得反向（被拉回）。
    expect(st.lateInputs == mark.late, "movement: no late input after convergence");
    expect(stats.localMispredictions == mark.localMis, "movement: server never rewrites the local move input after convergence");
    expect(stats.rollbacks == mark.rollbacks, "movement: local client never rolls back after convergence");
    expect(simAfter.events == 0, "movement: simulated local hero never moves backwards after convergence");
    expect(shownAfter.events == 0, "movement: displayed local hero never moves backwards after convergence");
    expect(clients[0]->hashMismatches == 0 && clients[1]->hashMismatches == 0, "movement: no hash mismatch");
    expect(!clients[0]->comparedHashFrames.empty() && !clients[1]->comparedHashFrames.empty(),
           "movement: both clients compared server hashes");
    expect(sender.snapshots == 0, "movement: no resync snapshot requested");
    if (params.latencyAfterUs < 0)
    {
        expect(stats.localMispredictions == 0 && stats.rollbacks == 0,
               "movement: local inputs never mispredict or roll back, including calibration");
        // 显示位置允许因输入采样滞后出现极小的方向反转，但绝不能出现肉眼可见的拉回。
        expect(shownAll.maxJump < 8.0f, "movement: displayed local hero is never pulled back, including calibration");
    }
}


// 对端被拉回度量：槽位 0 反复「跑一段、停下」，槽位 1 的客户端看到的槽位 0 的显示位置（与 WorldPresenter 同一套
// PoseTrack）在服务器权威停下之后向回退了多少、退得多快。
struct RemotePullbackStats
{
    // 权威世界里槽位 0 的停下次数（每次停下取其后 kStopWindowUs 内的显示轨迹）。
    int stops = 0;
    // 每次停下后显示位置相对「已达最远点」的最大回退距离：最大值与总和（渲染单位）。
    float maxRetreat = 0.0f;
    float sumRetreat = 0.0f;
    // 100ms 内的最大回退距离（渲染单位）：越大越像瞬移，越小越像平滑滑行。
    float maxBack100 = 0.0f;
    // 观察期内显示位置单个渲染帧跳变超过 kSnapJump 的次数（瞬移 / 吸附 / 过快的滑行）。
    int snaps = 0;
    // 观察期内回滚改写对端英雄位置的次数、最大改写距离（渲染单位）。
    int corrections           = 0;
    float maxCorrection       = 0.0f;
    std::uint32_t maxDelay    = 0;
    // 结束时的输入领先量（稳态：领先量 + D 约等于覆盖 RTT 所需帧数）。
    std::uint32_t finalLead   = 0;
    std::int64_t rttMs        = 0;
    // 槽位 0 自己的客户端：稳态后本地错误预测增量、哈希不一致与快照次数。
    std::uint64_t moverLocalMispredictAfterMark = 0;
    int hashMismatches = 0;
    int snapshots      = 0;
    int resendConflicts = 0;
};

constexpr Micros kStopWindowUs = 1100000;
constexpr float kSnapJump      = 40.0f;

std::optional<RemotePullbackStats> runRemotePullbackScenario(Micros oneWayUs, Micros jitterUs,
                                                            mugen::sim::net::LocalDelayMode mode,
                                                            mugen::CorrectionProfile profile)
{
    RemotePullbackStats result;
    Micros now = 0;
    Wire toClients;
    Wire toServer;
    WireSender sender(toClients, now, oneWayUs, jitterUs);
    std::map<std::uint32_t, Link> upLinks;
    for (std::uint32_t session : {1001u, 1002u})
    {
        Link l;
        l.oneWayMs = oneWayUs;
        l.jitterMs  = jitterUs;
        l.rng       = 9001u + session;
        upLinks.emplace(session, l);
    }

    auto room = battle::BattleRoom::create(sender, makeDuelConfig(600));
    expect(room != nullptr, "room created for remote pullback scenario");
    if (!room)
        return std::nullopt;

    std::vector<std::unique_ptr<TestClient>> clients;
    clients.push_back(std::make_unique<TestClient>(1001, 0, mode, profile));
    clients.push_back(std::make_unique<TestClient>(1002, 55555, mode, profile));
    room->markReady(1001);
    room->markReady(1002);

    constexpr Micros kServerTickUs = 33333;
    constexpr Micros kClientTickUs = 16667;
    constexpr Micros kScriptStart  = 5000000;
    constexpr Micros kEndAt        = 35000000;
    // 脚本周期 4.8s：右 0.9s，停 1.5s，左 0.9s，停 1.5s，净位移为 0。
    constexpr Micros kPeriod = 4800000;

    Micros nextServerTick = 0;
    Micros nextClientTick = 0;
    std::uint64_t moverMisMark = 0;
    bool markTaken             = false;

    // 权威世界槽位 0 的运动状态：连续移动 tick 数、连续静止 tick 数、行进方向。
    float lastServerX = 0.0f;
    bool hasServerX   = false;
    int movingTicks   = 0;
    int stillTicks    = 0;
    float runDir      = 0.0f;
    // 当前停下窗口：起点（-1 无）、行进方向、已达最远点（沿行进方向的投影）。
    Micros windowStart = -1;
    float windowDir    = 0.0f;
    float windowPeak   = 0.0f;
    float windowRetreat = 0.0f;
    std::deque<float> windowProj;
    bool hasShown   = false;
    float lastShownX = 0.0f, lastShownZ = 0.0f;

    auto finishWindow = [&]() {
        if (windowStart < 0)
            return;
        ++result.stops;
        result.maxRetreat = std::max(result.maxRetreat, windowRetreat);
        result.sumRetreat += windowRetreat;
        windowStart = -1;
        windowProj.clear();
    };

    for (now = 0; now <= kEndAt; now += 1000)
    {
        for (auto& message : toClients.popDue(now))
        {
            auto& client = *clients[message.session == 1001 ? 0 : 1];
            if (!client.deliver(message, now))
                return std::nullopt;
        }
        for (auto& message : toServer.popDue(now))
        {
            PB::Battle::BattleInputPush push;
            push.ParseFromString(message.bytes);
            room->submitInput(message.session, push);
        }
        if (now >= nextServerTick)
        {
            room->tick(1.0f / 30.0f);
            nextServerTick += kServerTickUs;
            // 服务器权威：槽位 0 是否在移动。
            const float x = heroTransform(room->authority().world(), 0).position.x.toFloatForRender();
            if (hasServerX)
            {
                const float dx = x - lastServerX;
                if (std::abs(dx) > 0.5f)
                {
                    ++movingTicks;
                    stillTicks = 0;
                    runDir     = dx > 0.0f ? 1.0f : -1.0f;
                }
                else
                {
                    ++stillTicks;
                    // 连续移动 3 tick 以上后连续 2 tick 静止：权威停下，开一个观察窗口。
                    if (stillTicks == 2 && movingTicks >= 3 && now > kScriptStart + 1000000)
                    {
                        finishWindow();
                        windowStart   = now;
                        windowDir     = runDir;
                        windowPeak    = -1.0e9f;
                        windowRetreat = 0.0f;
                    }
                    if (stillTicks >= 2)
                        movingTicks = 0;
                }
            }
            lastServerX = x;
            hasServerX  = true;
        }
        if (now >= nextClientTick)
        {
            for (auto& client : clients)
            {
                std::string bytes;
                if (client->update(now, bytes))
                    toServer.push(upLinks[client->session()].deliverAt(now),
                                  {Message::Kind::Input, client->session(), std::move(bytes)});
            }
            nextClientTick += kClientTickUs;
            if (clients[1]->started())
            {
                clients[1]->presentStep(0.016667f);
                const auto shown = clients[1]->remoteShown;
                if (markTaken && hasShown)
                {
                    const float jump = std::sqrt((shown.first - lastShownX) * (shown.first - lastShownX) +
                                                 (shown.second - lastShownZ) * (shown.second - lastShownZ));
                    if (jump > kSnapJump)
                        ++result.snaps;
                }
                lastShownX = shown.first;
                lastShownZ = shown.second;
                hasShown   = true;
                if (windowStart >= 0)
                {
                    if (now - windowStart > kStopWindowUs)
                        finishWindow();
                    else
                    {
                        const float proj = shown.first * windowDir;
                        windowPeak       = std::max(windowPeak, proj);
                        windowRetreat    = std::max(windowRetreat, windowPeak - proj);
                        windowProj.push_back(proj);
                        if (windowProj.size() > 7)
                            windowProj.pop_front();
                        if (windowProj.size() == 7)
                            result.maxBack100 = std::max(result.maxBack100, windowProj.front() - proj);
                    }
                }
            }
        }

        if (!clients[0]->started() || !clients[1]->started())
            continue;
        const Micros t = now - kScriptStart;
        std::uint32_t mask = 0;
        if (t >= 0)
        {
            const Micros phase = t % kPeriod;
            if (phase < 900000)
                mask = 2;
            else if (phase >= 2400000 && phase < 3300000)
                mask = 1;
        }
        clients[0]->setKey(mugen::sim::DirectionKey::Left, (mask & 1) != 0);
        clients[0]->setKey(mugen::sim::DirectionKey::Right, (mask & 2) != 0);

        if (!markTaken && now >= kScriptStart)
        {
            markTaken    = true;
            moverMisMark = clients[0]->sync().session().stats().localMispredictions;
        }
    }
    finishWindow();
    const bool comparedHashes = !clients[0]->comparedHashFrames.empty() && !clients[1]->comparedHashFrames.empty();
    expect(comparedHashes, "remote pullback: both clients compared server hashes");
    if (!comparedHashes)
        return std::nullopt;
    const auto mispredicts = clients[0]->sync().session().stats().localMispredictions;
    result.moverLocalMispredictAfterMark = mispredicts - moverMisMark;
    result.hashMismatches   = clients[0]->hashMismatches + clients[1]->hashMismatches;
    result.snapshots        = sender.snapshots;
    result.resendConflicts  = clients[0]->resendConflicts + clients[1]->resendConflicts;
    result.corrections      = static_cast<int>(clients[1]->remoteCorrections);
    result.maxCorrection    = clients[1]->remoteCorrectionMax;
    result.maxDelay         = clients[1]->delayMax;
    result.finalLead        = clients[1]->sync().inputLeadFrames();
    result.rttMs            = clients[1]->sync().rttMs();
    return result;
}

// 高延迟下对端被拉回的对比实验：同一条链路分别跑 旧行为 / 仅平滑 / 仅本地输入延迟 / 两者并用，
// 打印对端显示位置的回退距离、回退速度与瞬移次数，并断言改进下限。
void runRemotePullbackSuite()
{
    using mugen::CorrectionProfile;
    using mugen::sim::net::LocalDelayMode;
    struct Variant
    {
        const char* label;
        LocalDelayMode mode;
        CorrectionProfile profile;
    };
    const Variant variants[] = {
        {"before (no D, local smoothing)", LocalDelayMode::Off, CorrectionProfile::Local},
        {"smoothing only (no D)", LocalDelayMode::Off, CorrectionProfile::Remote},
        {"D only (local smoothing)", LocalDelayMode::Auto, CorrectionProfile::Local},
        {"after (D + remote smoothing)", LocalDelayMode::Auto, CorrectionProfile::Remote},
    };
    for (const Micros oneWayMs : {100, 150, 200, 250})
    {
        const Micros oneWayUs = oneWayMs * 1000;
        const Micros jitterUs = oneWayUs / 5;
        std::printf("--- scenario: remote pullback one-way %lld ms (jitter %lld ms), mover stop/go, observer = slot 1\n",
                    static_cast<long long>(oneWayMs), static_cast<long long>(jitterUs / 1000));
        RemotePullbackStats results[4];
        for (int i = 0; i < 4; ++i)
        {
            const auto result = runRemotePullbackScenario(oneWayUs, jitterUs, variants[i].mode, variants[i].profile);
            if (!result)
                return;
            results[i] = *result;
            const auto& r = results[i];
            std::printf("  %-32s rtt=%lldms Dmax=%u lead(end)=%u | stops=%d retreat max=%.1f avg=%.1f | back100ms max=%.1f | "
                        "jumps>40/frame=%d | remote corrections n=%d max=%.1f\n",
                        variants[i].label, static_cast<long long>(r.rttMs), r.maxDelay, r.finalLead, r.stops, r.maxRetreat,
                        r.stops > 0 ? r.sumRetreat / static_cast<float>(r.stops) : 0.0f, r.maxBack100, r.snaps,
                        r.corrections, r.maxCorrection);
            expect(r.hashMismatches == 0, "remote pullback: no hash mismatch");
            expect(r.snapshots == 0, "remote pullback: no resync snapshot requested");
            expect(r.resendConflicts == 0, "remote pullback: every input frame is sent with exactly one content");
            expect(r.moverLocalMispredictAfterMark == 0, "remote pullback: mover local input is never rewritten");
            expect(r.stops >= 5, "remote pullback: observed several authoritative stops");
        }
        const auto& before = results[0];
        const auto& smooth = results[1];
        const auto& delay  = results[2];
        const auto& after  = results[3];
        const float beforeAvg = before.sumRetreat / static_cast<float>(std::max(before.stops, 1));
        const float afterAvg  = after.sumRetreat / static_cast<float>(std::max(after.stops, 1));
        std::printf("  => back100ms before %.1f -> smoothing %.1f -> after %.1f | avg retreat before %.1f -> after %.1f | "
                    "jumps before %d -> after %d\n",
                    before.maxBack100, smooth.maxBack100, after.maxBack100, beforeAvg, afterAvg, before.snaps, after.snaps);
        // 本地输入延迟只在 RTT 超过阈值时介入；低于阈值时 D 恒为 0。
        if (before.rttMs <= 250)
            expect(after.maxDelay == 0, "remote pullback: no local input delay below the RTT threshold");
        // 远端平滑：不增加瞬移；回退速度（100ms 回退距离）明显小于旧行为。
        expect(smooth.snaps <= before.snaps, "remote pullback: remote smoothing never adds snaps");
        expect(after.snaps <= before.snaps, "remote pullback: remote smoothing + D never add snaps");
        if (before.maxBack100 > 120.0f)
        {
            expect(smooth.maxBack100 <= before.maxBack100 * 0.8f, "remote pullback: remote smoothing slows the visible retreat");
            expect(after.maxBack100 <= before.maxBack100 * 0.8f, "remote pullback: D + smoothing slows the visible retreat");
        }
        // 本地输入延迟：RTT 超过阈值后对端回滚窗口缩短，平均回退距离变小。
        if (before.rttMs > 300)
        {
            expect(delay.maxDelay >= 1, "remote pullback: local input delay engages at high RTT");
            expect(delay.maxRetreat <= before.maxRetreat + 1.0f, "remote pullback: D does not increase the retreat distance");
            expect(afterAvg <= beforeAvg * 0.95f, "remote pullback: D + smoothing reduce the average retreat distance");
            expect(after.snaps == 0, "remote pullback: no visible jump remains with D + remote smoothing");
        }
    }
}

// 持续移动回归套件：键盘式与摇杆式移动，覆盖 100~400ms 单向时延 + 抖动、突变与恢复。
void runMovementSuite()
{
    for (const bool joystick : {false, true})
    {
        for (const Micros ms : {100, 150, 250, 400})
        {
            MovementParams p;
            p.label     = joystick ? "joy" : "kbd";
            p.latencyUs = ms * 1000;
            p.jitterUs  = ms * 1000 / 5;
            p.joystick  = joystick;
            runMovementScenario(p);
        }
        MovementParams heavy;
        heavy.label     = joystick ? "joy-heavyjitter-250" : "kbd-heavyjitter-250";
        heavy.latencyUs = 250000;
        heavy.jitterUs  = 100000;
        heavy.joystick  = joystick;
        runMovementScenario(heavy);
        MovementParams spike;
        spike.label          = joystick ? "joy-spike-100to300" : "kbd-spike-100to300";
        spike.latencyUs      = 100000;
        spike.jitterUs       = 20000;
        spike.latencyAfterUs = 300000;
        spike.joystick       = joystick;
        runMovementScenario(spike);
        MovementParams relax;
        relax.label          = joystick ? "joy-relax-300to100" : "kbd-relax-300to100";
        relax.latencyUs      = 300000;
        relax.jitterUs       = 60000;
        relax.latencyAfterUs = 100000;
        relax.joystick       = joystick;
        runMovementScenario(relax);
    }
}

// 出生检查：两名决斗者面对面，且各自使用所属职业的角色。
void testSpawnFacing()
{
    std::printf("--- scenario: spawn positions and facing\n");
    FakeSender sender;
    auto room = battle::BattleRoom::create(sender, makeDuelConfig(101));
    expect(room != nullptr, "room created for spawn test");
    if (!room)
        return;
    const auto& world = room->authority().world();
    const auto a = heroTransform(world, 0);
    const auto b = heroTransform(world, 1);
    std::printf("slot0 x=%.1f toward=%d camp, slot1 x=%.1f toward=%d\n",
                a.position.x.toFloatForRender(),
                a.towardX,
                b.position.x.toFloatForRender(),
                b.towardX);
    expect(a.towardX != b.towardX, "duelists face opposite directions");
    const bool facingEachOther = (a.position.x < b.position.x && a.towardX == 1 && b.towardX == -1) ||
                                 (b.position.x < a.position.x && b.towardX == 1 && a.towardX == -1);
    expect(facingEachOther, "duelists face each other");

    const auto entityA = mugen::sim::view::playerEntity(world, 0);
    const auto entityB = mugen::sim::view::playerEntity(world, 1);
    const auto& idA    = world.ecs().get<mugen::sim::IdentityComponent>(entityA);
    const auto& idB    = world.ecs().get<mugen::sim::IdentityComponent>(entityB);
    expect(idA.configId != idB.configId, "each slot spawns its own class role");
}

}  // namespace

void runNetDuelTests()
{
    testSpawnFacing();
    testShortTapConfirmedTrajectory();
    runDuelScenario("localhost", 1000, 0);
    runDuelScenario("lan-20ms", 20000, 123456);
    runDuelScenario("wan-60ms-negative-domain", 60000, -4000000);
    runDuelScenario("localhost-start-stall-1500ms", 1000, 0, 1500000);
    runDuelScenario("localhost-start-stall-400ms", 1000, 0, 400000);
    runAttackSpamScenario("attack-spam-20ms", 20000, 0, true);
    runAttackSpamScenario("attack-spam-60ms", 60000, 123456, true);
    runAttackSpamScenario("attack-spam-100ms", 100000, -4000000);
    runAttackSpamScenario("attack-spam-80ms", 80000, 0);
    runAttackSpamScenario("attack-spam-120ms", 120000, 0);
    runAdaptiveLeadScenario("adaptive-lead-20ms", 20000, 6000);
    runAdaptiveLeadScenario("adaptive-lead-60ms", 60000, 15000);
    runAdaptiveLeadScenario("adaptive-lead-120ms", 120000, 30000);
    runAdaptiveLeadScenario("adaptive-lead-200ms", 200000, 40000);
    runAdaptiveLeadScenario("adaptive-lead-spike-20ms-to-150ms", 20000, 6000, 150000);
    runAdaptiveLeadScenario("adaptive-lead-relax-200ms-to-20ms", 200000, 20000, 20000);
    runMovementSuite();
    runRemotePullbackSuite();
    runReconnectScenario("reconnect-localhost", 1000, 0);
    runReconnectScenario("reconnect-wan-60ms-offset-domain", 60000, 123456);
}
