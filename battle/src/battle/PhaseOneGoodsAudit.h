#pragma once

#include "battle/PhaseOneEvidence.h"
#include "mugen/sim/view/GoodsAudit.h"

#include <map>

namespace mugen::conf { struct GoodsConfig; }

namespace battle::phase_one
{
// 只接纳能逐条证明为局内操作的地物；不根据名称、品质或编号分类。
bool localGoodsEffect(const mugen::conf::GoodsConfig& goods);

// 两条流水均保留完整世代及发生房间；未捡取或仍在播放收集动作不等于经济在途。
struct GoodsFindings
{
    FrozenRun run;
    std::uint64_t frame = 0;
    std::set<std::int32_t> rooms;
    std::set<std::int32_t> waveTemplates;
    std::set<std::int32_t> localGoods;
    // 每帧只保存一次事件次序；各流水按原顺序读出，可还原同帧跨房的先后关系。
    std::vector<mugen::sim::GoodsAuditKind> order;
    std::vector<mugen::sim::GoodsAuditEvent> births;
    std::vector<mugen::sim::GoodsAuditEvent> pickups;
    std::vector<mugen::sim::GoodsAuditEvent> removals;
    std::size_t remainingLocal = 0;
};

// 与判胜、准入和收尾分离。任何缺帧、身份冲突或不能解释的路径都会永久关闭本次审核。
class GoodsAuditor final
{
public:
    explicit GoodsAuditor(const FrozenRun& run);
    void observe(const mugen::sim::World& world, const mugen::sim::GoodsAuditFrame& batch);
    const GoodsFindings* findings(const ZeroReview& review) const;

private:
    using Placement = std::pair<std::int32_t, std::uint32_t>;
    struct Instance
    {
        std::size_t birth;
        mugen::Entity collector;
    };
    bool inspectPaths();
    bool readFrame(const mugen::sim::World& world, const mugen::sim::GoodsAuditFrame& batch);
    bool apply(const mugen::sim::GoodsAuditEvent& event, bool leaving);
    bool reconcile(const mugen::sim::World& world) const;

    GoodsFindings m_records;
    std::map<std::int32_t, std::set<std::int32_t>> m_exits;
    std::map<Placement, std::int32_t> m_presets;
    std::set<Placement> m_released;
    std::set<Placement> m_spawned;
    std::set<std::int32_t> m_drops;
    std::shared_ptr<const mugen::sim::GoodsAuditStream> m_stream;
    std::map<std::uint32_t, Instance> m_live;
    std::set<std::uint32_t> m_seen;
    mugen::Entity m_player{};
    std::int32_t m_room = 0;
    std::uint64_t m_entered = 0;
    bool m_complete = false;
};
}  // namespace battle::phase_one
