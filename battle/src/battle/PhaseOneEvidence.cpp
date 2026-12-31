#include "battle/PhaseOneEvidence.h"
#include "battle/PhaseOneGoodsAudit.h"

#include "framework/Protocol.h"
#include "mugen/conf/ReflectedConfig.h"
#include "mugen/sim/World.h"

#include <utility>

namespace battle::phase_one
{
bool Originals::matches(const PB::BattleInternal::BattleCreateReq& request, const FrozenRun& opening,
                        const Runtime& runtime)
{
    const auto& binding = opening.binding;
    const auto& seat = opening.seat;
    if (request.mode() != PB::BattleInternal::BATTLE_MODE_PARTY_DUNGEON || request.pvp() ||
        request.players_size() != 1 || !request.battle_id() || !request.party_dungeon_id() ||
        binding.key != RunKey{request.battle_id(), request.party_dungeon_id()} ||
        binding.battleService != kServiceIdBattle || binding.battleInstance < 0 ||
        binding.battleInstance != runtime.battleInstance || !binding.runGeneration ||
        binding.release != runtime.release || !binding.release.version || binding.release.fingerprint == Digest{} ||
        opening.inputsDigest == Digest{} || opening.inputsDigest != runtime.inputsDigest ||
        !opening.admissionRecord || !opening.seed || opening.seed != request.random_seed() ||
        opening.firstRoom <= 0 || opening.firstRoom != request.room_id() ||
        binding.difficulty != Difficulty::Normal || binding.difficulty != runtime.difficulty ||
        binding.copyId <= 0 || binding.copyId != runtime.configuredCopy || binding.copyId != request.copy_id())
        return false;

    const auto* copy = mugen::conf::Config::instance().find<mugen::conf::CopyConfig>(binding.copyId);
    const auto* stage = mugen::conf::Config::instance().find<mugen::conf::StageConfig>(runtime.configuredStage);
    if (!copy || runtime.configuredStage <= 0 || copy->stageId != runtime.configuredStage || !stage ||
        stage->roomId != opening.firstRoom)
        return false;
    const auto& player = request.players(0);
    if (seat.slot != 0 || player.slot() != seat.slot || !player.session_id() || !seat.occupancyGeneration ||
        seat.playerId <= 0 || player.player_id() != seat.playerId || seat.characterId <= 0 ||
        player.character_id() != seat.characterId || player.camp() != static_cast<int>(mugen::EntityCamp::Our) ||
        !player.has_current_weapon_id() || !player.has_profession_skill_authorization() ||
        !player.has_appearance() || !player.appearance().has_current_weapon_id() ||
        player.SerializeAsString() != opening.playerSpec)
        return false;

    if (const auto* first = std::get_if<FirstAdmission>(&opening.history))
        return first->record != 0;
    const auto& prior = std::get<PriorRelease>(opening.history);
    return prior.run.battleId && prior.run.partyDungeonId && prior.run != binding.key &&
           prior.characterId == seat.characterId && prior.release == binding.release &&
           prior.occupancyGeneration && prior.occupancyGeneration != seat.occupancyGeneration &&
           prior.closeRecord && prior.releaseRecord;
}

Originals::~Originals() = default;

Originals::Originals(const FrozenRun& opening) : m_opening(opening), m_auditor(std::make_unique<GoodsAuditor>(opening))
{
    using namespace mugen::conf;
    const auto& config = Config::instance();
    // 查全部可达房间，包括分路与重访；怪物、波次、额外掉药共用这两种随机生成源。
    m_goods.insert(config.goodsDropId(GoodsDropRole::HpPotion));
    m_goods.insert(config.goodsDropId(GoodsDropRole::EpPotion));
    std::vector<std::int32_t> pending{opening.firstRoom};
    for (std::size_t index = 0; index < pending.size(); ++index)
    {
        const auto id = pending[index];
        if (!m_rooms.insert(id).second)
            continue;
        const auto* room = config.find<RoomConfig>(id);
        if (!room)
        {
            m_complete = false;
            return;
        }
        for (const auto goods : room->goodIds)
            if (goods > 0)
                m_goods.insert(goods);
        for (std::size_t i = 0; i < room->portalDestType.size(); ++i)
        {
            if (room->portalDestType[i] != mugen::PortalTransferType::Room)
                continue;
            if (i >= room->portalDestRoomIds.size() || room->portalDestRoomIds[i].empty())
            {
                m_complete = false;
                return;
            }
            for (const auto destination : room->portalDestRoomIds[i])
                if (destination > 0)
                    pending.push_back(destination);
        }
    }
}

void Originals::observe(const mugen::sim::World& world)
{
    m_auditor->observe(world, world.goodsAudit());
    using namespace mugen::sim;
    const auto& ecs = world.ecs();
    const auto& room = ecs.singleton<RoomState>();
    const auto* configured = mugen::conf::Config::instance().find<mugen::conf::RoomConfig>(room.roomId);
    if (!room.enabled || !m_rooms.contains(room.roomId) || !configured || configured->roomType != room.roomType ||
        world.setup().prologuePresetId != 0 || world.setup().roomId != m_opening.firstRoom ||
        world.setup().copyId != m_opening.binding.copyId || world.setup().seed != m_opening.seed)
        m_complete = false;
    // 逐帧补核固定掉落、场上地物、生成请求。不能以帧末队列空推断全程没有经济事件。
    ecs.each<DropTableComponent>([&](mugen::Entity, const DropTableComponent& drops) {
        m_goods.insert(drops.goods.begin(), drops.goods.end());
    });
    ecs.each<GoodsStateComponent>([&](mugen::Entity, const GoodsStateComponent& goods) {
        m_goods.insert(goods.configId);
    });
    for (const auto& request : ecs.singleton<mugen::EventQueue<SpawnRequest>>().items)
        if (request.kind == SpawnKind::Goods)
            m_goods.insert(request.configId);
}

bool validZero(const ZeroReadback& proof, const Terminal& terminal)
{
    const auto& review = proof.reviewed;
    return review.terminal == terminal && review.frame == terminal.decisionFrame &&
           review.rooms.contains(terminal.run.firstRoom) && *review.rooms.begin() > 0 &&
           !review.goods.empty() && *review.goods.begin() > 0 && proof.verifiedLocalGoods == review.goods &&
           proof.generationAuditRecord && proof.pickupAuditRecord && proof.authorityRecord &&
           proof.generationAuditRecord != proof.pickupAuditRecord &&
           proof.economicGenerated == 0 && proof.economicInFlight == 0 && proof.finalEntry == 0;
}

void Originals::decide(Authority& authority, const mugen::sim::World& world, PveResult result,
                       const std::optional<PartyVictoryEvidence>& victory)
{
    if (m_terminal)
        return;
    const auto frame = world.frame();
    const auto& seat = m_opening.seat;
    switch (result)
    {
    case PveResult::None:
        return;
    case PveResult::Victory:
        if (!victory || !frame || victory->lockFrame != frame || victory->seats.size() != 1 ||
            victory->seats.front().playerId != seat.playerId || victory->seats.front().characterId != seat.characterId ||
            victory->seats.front().slot != seat.slot)
            return;
        m_terminal.emplace(Terminal{m_opening, frame, *victory});
        break;
    case PveResult::Failure:
        if (!frame || victory)
            return;
        m_terminal.emplace(Terminal{m_opening, frame, Failure{}});
        break;
    case PveResult::Aborted:
        if (victory)
            return;
        m_terminal.emplace(Terminal{m_opening, frame, Aborted{}});
        break;
    }

    // 判胜与封账独立：缺路径、在途或末笔证据时只留终局，不因收尾、离线或重试补零。
    if (!m_complete || !world.ecs().singleton<mugen::EventQueue<mugen::sim::SpawnRequest>>().empty())
        return;
    const auto& config = mugen::conf::Config::instance();
    for (const auto id : m_goods)
        if (id <= 0 || !config.find<mugen::conf::GoodsConfig>(id))
            return;
    const ZeroReview review{*m_terminal, frame, m_rooms, m_goods};
    const auto* findings = m_auditor->findings(review);
    if (!findings)
        return;
    auto proof = authority.verifyZero(review, *findings);
    if (!proof || proof->reviewed != review || !validZero(*proof, *m_terminal))
        return;
    m_zero = std::move(proof);
    m_seal.emplace(SeatSeal{m_opening.binding, seat, frame, *m_zero->finalEntry, m_zero->authorityRecord});
}

void Originals::stop(Authority& authority, std::uint64_t frame)
{
    if (m_wrapUp || !m_seal || frame < m_seal->frame)
        return;
    auto record = authority.wrapUp(*m_terminal, *m_seal, frame);
    if (record && record->terminal == *m_terminal && record->seal == *m_seal &&
        record->frame == frame && record->authorityRecord)
        m_wrapUp = std::move(record);
}
}  // namespace battle::phase_one
