#include "battle/PhaseOneGoodsAudit.h"

#include "mugen/conf/ReflectedConfig.h"
#include "mugen/sim/World.h"

#include <algorithm>

namespace battle::phase_one
{
namespace
{
namespace conf = mugen::conf;
namespace sim = mugen::sim;

// 物理拾取执行 Buff；自动拾取仅共用钥匙交易。审核所有钩子而非仅实际触发的分支。
bool localBuff(std::int32_t id, conf::GoodsDropRole role, std::set<std::int32_t>& path, std::set<std::int32_t>& verified)
{
    using namespace mugen::conf::battle;
    if (verified.contains(id))
        return true;
    const auto* row = conf::Config::instance().find<BuffDef>(id);
    if (id <= 0 || !row || row->status != LowerStatus::Lowered || path.size() >= 64 || !path.insert(id).second ||
        !row->watch.empty() || !row->choicePool.empty())
        return false;
    bool effect = false;
    for (const auto* hook : {&row->persistent, &row->onEnter, &row->onTick, &row->onBegin, &row->onEnd, &row->onExit})
    {
        for (const auto& op : *hook)
        {
            if (op.effect != OpEffect::Active || op.when.kind != PredKind::None)
                return false;
            if (op.kind == BuffOpKind::Resource)
            {
                const bool hp = op.res == ResourceId::Hp && op.value.kind == ValueKind::HpAmount;
                const bool ep = op.res == ResourceId::Ep && op.value.kind == ValueKind::MaxRatio;
                if (op.res != op.value.res || (!hp && !ep) || (role == conf::GoodsDropRole::HpPotion && !hp) ||
                    (role == conf::GoodsDropRole::EpPotion && !ep))
                    return false;
            }
            else if (op.kind == BuffOpKind::Kids || (op.kind == BuffOpKind::Apply && op.to == ApplyTo::Self))
            {
                if (op.ids.empty())
                    return false;
                for (const auto child : op.ids)
                    if (!localBuff(child, role, path, verified))
                        return false;
            }
            else
                return false;
            effect = true;
        }
    }
    path.erase(id);
    if (effect)
        verified.insert(id);
    return effect;
}

bool knownMonsters(const conf::RoomConfig& placement)
{
    for (const auto id : placement.monsterIds)
    {
        if (!id)
            continue;
        const auto* role = conf::Config::instance().find<conf::battle::RoleDef>(id);
        if (!role || id < 0)
            return false;
        const auto type = static_cast<mugen::EntityRoleType>(role->roleType);
        if (type != mugen::EntityRoleType::kMonster && type != mugen::EntityRoleType::kElite &&
            type != mugen::EntityRoleType::kBoss && type != mugen::EntityRoleType::kAthena &&
            type != mugen::EntityRoleType::kMachine)
            return false;
    }
    return true;
}
}  // namespace

bool localGoodsEffect(const conf::GoodsConfig& goods)
{
    // 无明确局内用途的空效果不能证明是局内物。能力、召唤及未识别的降级操作均不放行。
    if (goods.id <= 0 || goods.portalKey < 0 || goods.specialabilityId != -1 || goods.summonId != -1 ||
        (goods.dropRole != conf::GoodsDropRole::None && goods.dropRole != conf::GoodsDropRole::HpPotion &&
         goods.dropRole != conf::GoodsDropRole::EpPotion))
        return false;
    if (goods.buffId == -1)
        return goods.portalKey > 0 && goods.dropRole == conf::GoodsDropRole::None;
    std::set<std::int32_t> path, verified;
    return localBuff(goods.buffId, goods.dropRole, path, verified);
}

GoodsAuditor::GoodsAuditor(const FrozenRun& run)
{
    m_records.run = run;
    m_room = run.firstRoom;
    m_complete = inspectPaths();
}

bool GoodsAuditor::inspectPaths()
{
    const auto& config = conf::Config::instance();
    const auto* copy = config.find<conf::CopyConfig>(m_records.run.binding.copyId);
    if (!copy || copy->stageId <= 0)
        return false;
    const auto* stage = config.find<conf::StageConfig>(copy->stageId);
    if (!stage || stage->roomId != m_room || m_room <= 0)
        return false;

    // 初始怪、波次怪和额外掉药都取同一对角色索引。即使本局实际掉率为零也必须审核。
    for (const auto role : {conf::GoodsDropRole::HpPotion, conf::GoodsDropRole::EpPotion})
    {
        const auto id = config.goodsDropId(role);
        const auto* goods = config.find<conf::GoodsConfig>(id);
        if (!goods || goods->dropRole != role || !m_drops.insert(id).second)
            return false;
    }
    m_records.localGoods = m_drops;
    std::vector<std::int32_t> pending{m_room};
    for (std::size_t i = 0; i < pending.size(); ++i)
    {
        const auto id = pending[i];
        if (!m_records.rooms.insert(id).second)
            continue;
        const auto* room = config.find<conf::RoomConfig>(id);
        if (!room || !knownMonsters(*room) || room->monsterDropGoods.size() > 2 ||
            (room->roomType != mugen::EnumRoomType::Normal && room->roomType != mugen::EnumRoomType::StageBoss &&
             room->roomType != mugen::EnumRoomType::FinalBoss))
            return false;
        for (const auto& rates : room->monsterDropGoods)
            if (rates.size() > 3 || std::any_of(rates.begin(), rates.end(), [](auto n) { return n < 0 || n > 100; }))
                return false;
        const auto rule = static_cast<mugen::EnumBattleRule>(room->battleRuleType);
        if (rule == mugen::EnumBattleRule::Defense)
        {
            // 波次只读取模板中的怪物放置；掉率仍属于当前房间，不把模板误记为可进入房间。
            for (const auto waveId : room->battleRuleParam)
            {
                const auto* wave = config.find<conf::RoomConfig>(waveId);
                if (waveId <= 0 || !wave || !knownMonsters(*wave))
                    return false;
                m_records.waveTemplates.insert(waveId);
            }
        }
        else if (rule != mugen::EnumBattleRule::Clear && rule != mugen::EnumBattleRule::Survive)
            return false;
        for (const auto obstacle : room->obstacleIds)
            if (obstacle < 0 || (obstacle && !config.find<conf::ObstacleConfig>(obstacle)))
                return false;
        for (std::size_t n = 0; n < room->goodIds.size(); ++n)
        {
            const auto goods = room->goodIds[n];
            if (goods < 0)
                return false;
            if (goods > 0)
            {
                m_presets.emplace(Placement{id, static_cast<std::uint32_t>(n)}, goods);
                m_records.localGoods.insert(goods);
            }
        }
        if (room->portalIds.size() != room->portalDestType.size() || room->portalIds.size() != room->portalDestRoomIds.size())
            return false;
        for (std::size_t n = 0; n < room->portalIds.size(); ++n)
        {
            const auto portal = room->portalIds[n];
            const auto& destinations = room->portalDestRoomIds[n];
            if (!portal && std::all_of(destinations.begin(), destinations.end(), [](auto dest) { return dest == 0; }))
                continue;
            if (portal <= 0 || !config.find<conf::PortalConfig>(portal) || destinations.empty() ||
                room->portalDestType[n] != mugen::PortalTransferType::Room)
                return false;
            for (const auto dest : destinations)
            {
                if (dest <= 0)
                    return false;
                m_exits[id].insert(dest);
                pending.push_back(dest);
            }
        }
    }
    for (const auto id : m_records.localGoods)
    {
        const auto* goods = config.find<conf::GoodsConfig>(id);
        if (!goods || !localGoodsEffect(*goods))
            return false;
    }
    return true;
}

bool GoodsAuditor::apply(const sim::GoodsAuditEvent& event, bool leaving)
{
    using Kind = sim::GoodsAuditKind;
    using Mode = sim::GoodsAuditCollectMode;
    if (!event.entity.value || event.entity == m_player || event.roomId != m_room || event.enteredFrame != m_entered ||
        !m_records.localGoods.contains(event.configId) ||
        (event.kind != Kind::Collect && (event.collector.value || event.collectorSlot || event.mode || event.portalKeyDelta)))
        return false;
    if (event.kind == Kind::Spawn)
    {
        if (!m_seen.insert(event.entity.value).second)
            return false;
        if (event.placement)
        {
            const Placement key{event.placement->roomId, event.placement->configIndex};
            const auto preset = m_presets.find(key);
            if (key.first != m_room || event.frame != m_entered || preset == m_presets.end() ||
                preset->second != event.configId || m_released.contains(key) || !m_spawned.insert(key).second)
                return false;
        }
        else if (!m_drops.contains(event.configId) || !event.frame)
            return false;
        m_live.emplace(event.entity.value, Instance{m_records.births.size(), {}});
        m_records.births.push_back(event);
        return true;
    }

    const auto found = m_live.find(event.entity.value);
    if (found == m_live.end())
        return false;
    auto& instance = found->second;
    const auto& birth = m_records.births[instance.birth];
    if (birth.configId != event.configId || birth.placement != event.placement || birth.roomId != m_room ||
        birth.enteredFrame != m_entered)
        return false;
    if (event.kind == Kind::Collect)
    {
        const auto& config = conf::Config::instance();
        const auto* goods = config.find<conf::GoodsConfig>(event.configId);
        const auto* room = config.find<conf::RoomConfig>(m_room);
        if (!event.frame || instance.collector.value || event.collector != m_player ||
            event.collectorSlot != static_cast<std::uint32_t>(m_records.run.seat.slot) || !goods || !room ||
            event.portalKeyDelta != goods->portalKey || (event.mode != Mode::Physical && event.mode != Mode::Automatic) ||
            (event.mode == Mode::Automatic && room->roomType != mugen::EnumRoomType::FinalBoss))
            return false;
        if (event.placement && !m_released.emplace(m_room, event.placement->configIndex).second)
            return false;
        instance.collector = event.collector;
        m_records.pickups.push_back(event);
        return true;
    }
    if (!(event.kind == Kind::Despawn && instance.collector.value) && !(event.kind == Kind::RoomCleanup && leaving))
        return false;
    m_records.removals.push_back(event);
    m_live.erase(found);
    return true;
}

bool GoodsAuditor::reconcile(const sim::World& world) const
{
    const auto& ecs = world.ecs();
    std::size_t count = 0;
    bool valid = true;
    ecs.each<sim::GoodsStateComponent>([&](mugen::Entity entity, const sim::GoodsStateComponent& state) {
        ++count;
        const auto found = m_live.find(entity.value);
        if (found == m_live.end())
        {
            valid = false;
            return;
        }
        const auto& birth = m_records.births[found->second.birth];
        const auto* placement = ecs.tryGet<sim::RoomPlacementComponent>(entity);
        if (state.configId != birth.configId || state.collector != found->second.collector ||
            (state.collector.value ? state.phase != sim::GoodsPhase::Collect :
                (state.phase != sim::GoodsPhase::Idle && state.phase != sim::GoodsPhase::Spurt)) ||
            birth.placement.has_value() != (placement != nullptr) ||
            (placement && (placement->placement.kind != sim::RoomPlacementKind::Goods ||
                           placement->placement.roomId != m_room || placement->placement.configIndex != birth.placement->configIndex)))
            valid = false;
    });
    // 当前原型没有固定物表输入。额外固定掉落即使碰巧也是药，也不能冒充已核准的随机来源。
    ecs.each<sim::DropTableComponent>([&](mugen::Entity, const sim::DropTableComponent& drops) {
        if (!drops.goods.empty())
            valid = false;
    });
    for (const auto& request : ecs.singleton<mugen::EventQueue<sim::SpawnRequest>>().items)
        if (request.kind == sim::SpawnKind::Goods)
            return false;
    return valid && count == m_live.size() && count + m_records.removals.size() == m_records.births.size();
}

bool GoodsAuditor::readFrame(const sim::World& world, const sim::GoodsAuditFrame& batch)
{
    const auto& ecs = world.ecs();
    const auto& room = ecs.singleton<sim::RoomState>();
    const auto* source = conf::Config::instance().find<conf::RoomConfig>(room.roomId);
    const auto entered = ecs.singleton<sim::MapRegion>().enteredFrame;
    const auto& setup = world.setup();
    if (!batch.complete || !batch.stream || batch.stream != world.goodsAudit().stream || !world.goodsAudit().complete ||
        batch.frame != world.goodsAudit().frame || batch.frame != world.frame() || batch.frame < entered ||
        !room.enabled || !m_records.rooms.contains(room.roomId) || !source || room.config.id != source->id ||
        room.roomType != source->roomType || room.battleRuleType != static_cast<mugen::EnumBattleRule>(source->battleRuleType) ||
        room.config.battleRuleParam != source->battleRuleParam || room.config.monsterDropGoods != source->monsterDropGoods ||
        room.config.goodIds != source->goodIds || setup.copyId != m_records.run.binding.copyId ||
        setup.roomId != m_records.run.firstRoom || setup.seed != m_records.run.seed || setup.prologuePresetId ||
        setup.pvp || setup.useScenarioHooks || setup.mode != sim::WorldMode::Battle)
        return false;
    const auto& players = ecs.singleton<sim::PlayerSlots>().entities;
    const auto player = players.find(static_cast<std::uint32_t>(m_records.run.seat.slot));
    if (!m_stream)
    {
        if (batch.frame || room.roomId != m_room || players.size() != 1 || player == players.end() || !player->second.value)
            return false;
        m_stream = batch.stream;
        m_player = player->second;
    }
    else if (m_stream != batch.stream || batch.frame != m_records.frame + 1 || players.size() > 1 ||
             (!players.empty() && (player == players.end() || player->second != m_player)))
        return false;

    // P12 顺序为旧房事件、旧房清理、新房放置。同一帧不得重新切回旧房。
    const bool transfer = entered != m_entered;
    if (transfer ? (entered != batch.frame || !m_exits.contains(m_room) || !m_exits.at(m_room).contains(room.roomId))
                 : room.roomId != m_room)
        return false;
    auto event = batch.events.begin();
    if (transfer)
    {
        bool cleaning = false;
        for (; event != batch.events.end() && event->enteredFrame == m_entered; ++event)
        {
            if (event->kind == sim::GoodsAuditKind::RoomCleanup)
                cleaning = true;
            else if (cleaning)
                return false;
            if (event->frame != batch.frame || !apply(*event, true))
                return false;
        }
        if (!m_live.empty())
            return false;
        m_room = room.roomId;
        m_entered = entered;
        m_spawned.clear();
    }
    for (; event != batch.events.end(); ++event)
        if (event->frame != batch.frame || !apply(*event, false))
            return false;
    if (entered == batch.frame)
        for (const auto& [key, id] : m_presets)
            if (key.first == m_room && !m_released.contains(key) && !m_spawned.contains(key))
                return false;
    if (!reconcile(world))
        return false;
    for (const auto& fact : batch.events)
        m_records.order.push_back(fact.kind);
    m_records.frame = batch.frame;
    m_records.remainingLocal = m_live.size();
    return true;
}

void GoodsAuditor::observe(const sim::World& world, const sim::GoodsAuditFrame& batch)
{
    if (m_complete && !readFrame(world, batch))
        m_complete = false;
}

const GoodsFindings* GoodsAuditor::findings(const ZeroReview& review) const
{
    if (!m_complete || !m_stream || review.terminal.run != m_records.run || review.frame != m_records.frame ||
        review.terminal.decisionFrame != review.frame || review.rooms != m_records.rooms || review.goods != m_records.localGoods)
        return nullptr;
    return &m_records;
}
}  // namespace battle::phase_one
