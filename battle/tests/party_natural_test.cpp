// 普通样本与显式跨端夹具共用逐帧输入；不签发解锁、前驱或隔离审核凭证。
#include "test_support.h"
#include "battle/PhaseOneWire.h"
#include "battle/PhaseOneGoodsAudit.h"
#include "framework/Protocol.h"

#include "mugen/sim/net/NetCodec.h"
#include "mugen/sim/skill/LoadoutRules.h"
#include "mugen/sim/view/HudView.h"
#include "mugen/sim/view/WorldView.h"
#include "ui/battle/LocalAutoFightController.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <utility>
#include <vector>

namespace
{
using namespace battle_test;
namespace sim = mugen::sim;

// 与客户端自然通关样本使用同一固定种子；不重试、不按胜负选种。
constexpr std::uint64_t kSeed = 31;
constexpr std::uint32_t kFrameLimit = 18'000;

bool matchesStart(const PB::Battle::BattleStartPush& start, const battle::BattleRoomConfig& config)
{
    const auto& seat = config.players.front();
    sim::WorldSetup setup;
    if (start.battle_id() != config.battleId || start.resume() || start.local_slot() != 0 ||
        start.slot_count() != 1 || start.players_size() != 1 || start.players(0).player_id() != seat.playerId ||
        start.players(0).class_id() != seat.classId || start.frame_ms() != battle::kBattleFrameMs ||
        !sim::net::decodeWorldSetup(start.setup(), setup) || setup.players.size() != 1)
        return false;

    const auto& hero = setup.players.front();
    if (hero.roleId != mugen::character_class::defaultRoleId(mugen::CharacterClass::kSwordman))
        return false;
    const auto defaults = mugen::loadout::defaultSetup(hero.roleId);
    return setup.mode == sim::WorldMode::Battle && !setup.pvp && setup.aiEnabled && !setup.useScenarioHooks &&
           setup.seed == config.randomSeed && setup.copyId == config.copyId && setup.roomId == config.roomId &&
           hero.slot == start.local_slot() && !hero.isAi && hero.level == 1 && hero.camp == seat.camp &&
           hero.professionId == defaults.professionId && hero.currentWeaponId == defaults.currentWeaponId &&
           static_cast<std::int32_t>(hero.professionId) == seat.professionId &&
           hero.currentWeaponId == mugen::conf::WeaponId::None && hero.confirmedProfessionSkillRuleIds.empty() &&
           hero.hotbarLeafIds.size() == mugen::conf::Config::instance().table<mugen::conf::HotbarSlotConfig>().size() &&
           hero.hotbarLeafIds == defaults.hotbarLeafIds &&
           std::any_of(hero.hotbarLeafIds.begin(), hero.hotbarLeafIds.end(),
                       [](auto leaf) { return leaf != mugen::conf::SkillLeafId::None; });
}

// 每次只提交下一帧。回读确认输入和到达样本，避免把丢包后的沿用电平误认成成功提交。
bool submitAndConfirm(battle::BattleRoom& room, FakeSender& sender, std::uint32_t session,
                      const sim::PlayerInput& input)
{
    const auto frame = static_cast<std::uint32_t>(room.authority().currentFrame() + 1);
    PB::Battle::BattleInputPush push;
    push.set_battle_id(room.battleId());
    auto* sample = push.add_inputs();
    sample->set_frame(frame);
    sample->set_input(sim::net::encodePlayerInput(input));
    PB::Battle::BattleInputPush decoded;
    if (!decoded.ParseFromString(push.SerializeAsString()))
        return false;

    room.submitInput(session, decoded);
    // 33 ms 转 float 秒可能向下舍入；向上取相邻值，在护栏内始终一拍一帧。
    room.tick(std::nextafter(battle::kBattleFrameMs / 1000.0f, 1.0f));
    if (room.authority().currentFrame() != frame || room.authority().world().frame() != frame ||
        sender.frames.size() != frame || sender.framesTo.back() != session)
        return false;

    const auto& ack = sender.frames.back();
    sim::FrameInput confirmed;
    return ack.battle_id() == room.battleId() && ack.server_frame() == frame && ack.frames_size() == 1 &&
           ack.input_slack_samples() == 1 && ack.input_slack_frame() == frame && ack.frames(0).frame() == frame &&
           sim::net::decodeFrameInput(ack.frames(0).input(), confirmed) && confirmed.frame == frame &&
           confirmed.systemCommands.empty() && confirmed.puppetUpdates.empty() && confirmed.players.size() == 1 &&
           sim::net::encodePlayerInput(confirmed.players.front()) == sample->input();
}

void logState(const sim::World& world, const char* event)
{
    const auto hero = sim::view::playerEntity(world, 0);
    const auto state = sim::view::readBattleRoom(world, hero);
    const auto hud = sim::view::readPlayerHud(world, hero);
    std::printf("[party-natural] copy=%d seed=%llu room=%d frame=%llu hp=%.2f/%.2f hudValid=%d state=%d wave=%d/%d "
                "seconds=%.2f victory=%d locked=%d failure=%d waitingForRevive=%d revives=%d event=%s\n",
                state.copyId, static_cast<unsigned long long>(world.setup().seed), state.roomId,
                static_cast<unsigned long long>(world.frame()), hud.hp.toFloatForRender(), hud.maxHp.toFloatForRender(),
                hud.valid, static_cast<int>(state.state), state.wave, state.totalWaves, state.gameSeconds.toFloatForRender(),
                state.victory, state.finalVictoryLocked, state.failure, state.reviving, state.usedRevives, event);
}

battle::BattleRoomConfig sampleConfig(std::uint32_t battleId, std::uint64_t runId, std::int32_t copyId)
{
    const auto& tables = mugen::conf::Config::instance();
    const auto& copy = tables.get<mugen::conf::CopyConfig>(copyId);
    battle::BattleRoomConfig config;
    config.battleId = battleId;
    config.partyDungeonId = runId;
    config.mode = battle::BattleMode::PartyDungeon;
    config.copyId = copyId;
    config.roomId = tables.get<mugen::conf::StageConfig>(copy.stageId).roomId;
    config.randomSeed = kSeed;
    auto& seat = config.players.emplace_back();
    seat.sessionId = 1001;
    seat.playerId = 11;
    seat.characterId = 5100000001LL;
    seat.name = "Swordman";
    seat.classId = static_cast<std::int32_t>(mugen::CharacterClass::kSwordman);
    seat.slot = 0;
    seat.camp = static_cast<std::int32_t>(mugen::EntityCamp::Our);
    seat.level = 1;
    setDefaultLoadout(seat);
    return config;
}

bool playToLock(battle::BattleRoom& room, FakeSender& sender, const battle::BattleRoomConfig& config,
                const std::vector<std::int32_t>& expectedRooms)
{
    const auto& seat = config.players.front();
    const auto copyId = config.copyId;
    std::printf("[party-natural] copy=%d seed=%llu initialRoom=%d battle=%u\n", copyId,
                static_cast<unsigned long long>(config.randomSeed), config.roomId, config.battleId);
    if (!room.markReady(seat.sessionId))
    {
        expect(false, "solo PartyDungeon accepts Ready");
        return false;
    }
    room.tick(0.0f);
    const bool started = sender.starts.size() == 1 && sender.startTo.front() == seat.sessionId &&
                         matchesStart(sender.starts.front(), config) && room.authority().currentFrame() == 0;
    expect(started, "StartPush confirms a level-one human Swordman with the default nonempty skill loadout, "
                    "weapon 0 and no grants");
    if (!started)
        return false;

    const auto& world = room.authority().world();
    sim::InputSampler sampler;
    gameui::LocalAutoFightController controller;
    controller.reset();
    std::vector<std::int32_t> visited;
    std::uint64_t enteredFrame = 0;
    for (std::uint32_t step = 0; step <= kFrameLimit; ++step)
    {
        const auto hero = sim::view::playerEntity(world, sender.starts.front().local_slot());
        const auto state = sim::view::readBattleRoom(world, hero);
        const auto map = sim::view::readMapPresentation(world);
        if (visited.empty() || visited.back() != state.roomId || enteredFrame != map.enteredFrame)
        {
            enteredFrame = map.enteredFrame;
            visited.push_back(state.roomId);
            logState(world, "entered room");
        }
        if (state.finalVictoryLocked)
            break;

        const char* reason = nullptr;
        if (state.failure)
            reason = "authoritative room failure";
        else if (state.usedRevives != 0)
            reason = "unexpected revive consumed";
        else if (state.reviving)
            reason = "party wiped; no revive requested";
        else if (room.finished() || state.returnToTown)
            reason = "ended before final victory";
        else if (room.partyVictoryEvidence() || (!sender.frames.empty() && sender.frames.back().has_victory_window()))
            reason = "premature victory evidence or window";
        else if (step == kFrameLimit)
            reason = "frame limit reached without final victory";
        else
        {
            const auto input = controller.sample(world, hero, sampler);
            if (!input)
                reason = "controller returned no input";
            else if (!submitAndConfirm(room, sender, seat.sessionId, *input))
                reason = "input or confirmed frame mismatch";
        }
        if (reason)
        {
            logState(world, reason);
            expect(false, "natural run reaches final victory without a revive");
            return false;
        }
    }

    logState(world, "final victory lock");
    expect(visited == expectedRooms, "confirmed room entries follow the exact expected copy route");
    const auto final = sim::view::readBattleRoom(world, sim::view::playerEntity(world, 0));
    const auto lock = world.frame();
    const battle::PartyVictoryEvidence expected{lock, {{seat.playerId, seat.characterId, seat.slot, true}}};
    const bool locked = lock > 0 && final.finalVictoryLocked && final.victory && !final.failure && !final.reviving &&
                        final.usedRevives == 0 && !room.finished() && sender.results.empty() && sender.ends.empty() &&
                        !sender.frames.empty();
    expect(locked, "first confirmed victory precedes settlement");
    if (const auto& evidence = room.partyVictoryEvidence())
        for (const auto& original : evidence->seats)
            std::printf("[party-natural] copy=%d lockFrame=%llu player=%lld character=%lld slot=%d presentAtLock=%d\n",
                        copyId, static_cast<unsigned long long>(evidence->lockFrame),
                        static_cast<long long>(original.playerId), static_cast<long long>(original.characterId),
                        original.slot, original.presentAtLock);
    expect(room.partyVictoryEvidence() == expected,
           "lock evidence independently qualifies the original player, character and slot");
    return locked && visited == expectedRooms && room.partyVictoryEvidence() == expected;
}

void runSample(std::uint32_t battleId, std::uint64_t runId, std::int32_t copyId,
               const std::vector<std::int32_t>& expectedRooms)
{
    const auto config = sampleConfig(battleId, runId, copyId);
    const auto& seat = config.players.front();
    FakeSender sender;
    std::uint64_t nowMs = 0;
    auto room = battle::BattleRoom::create(sender, config, {}, [&] { return nowMs; });
    expect(room != nullptr, "ordinary solo PartyDungeon creates");
    if (!room || !playToLock(*room, sender, config, expectedRooms))
        return;
    const auto lock = room->authority().currentFrame();
    const auto expected = room->partyVictoryEvidence();
    expect(sender.frames.back().has_victory_window() && sender.frames.back().victory_window().lock_frame() == lock &&
               sender.frames.back().victory_window().remaining_ms() == game::VictoryDeadline::kDurationMs,
           "first confirmed final victory opens the real victory window before settlement");

    // 只推进已锁胜后的外层留场时钟，结算仍由普通房间触发。
    nowMs += game::VictoryDeadline::kDurationMs;
    room->tick(0.0f);
    const bool ended = room->finished() && sender.ends.size() == 1 && sender.results.size() == 1 &&
                       sender.endsAfterFrames.front() == lock && sender.ends.front().end_frame() == lock &&
                       room->partyVictoryEvidence() == expected;
    expect(ended, "window expiry settles once after confirmation and preserves original seat evidence");
    if (!ended)
        return;
    const auto& result = sender.results.front();
    expect(result.battle_id() == battleId && result.party_dungeon_id() == runId && result.copy_id() == copyId &&
               result.mode() == PB::BattleInternal::BATTLE_MODE_PARTY_DUNGEON && result.end_frame() == lock &&
               result.pve_result() == PB::BattleInternal::PVE_RESULT_VICTORY && result.withdrawn_player_ids_size() == 0 &&
               result.players_size() == 1 && result.players(0).player_id() == seat.playerId &&
               result.players(0).slot() == seat.slot && result.players(0).win(),
           "BattleResultReq reports team victory for this run and its original roster");
}
namespace phase = battle::phase_one;
namespace fs = std::filesystem;

// 进程内一次性测试夹具。文件只提供准入原件，不提供 Z 审核、关权或耐久性证明。
class ExchangeAuthority final : public phase::Authority
{
public:
    ExchangeAuthority(phase::FrozenRun opening, bool audit) : m_opening(std::move(opening)), m_audit(audit) {}

    std::optional<phase::FrozenRun> consume(const phase::FrozenRun& requested) override
    {
        if (m_used || m_opening != requested)
            return std::nullopt;
        m_used = true;
        return m_opening;
    }

    std::optional<phase::ZeroReadback> verifyZero(const phase::ZeroReview& review,
                                                  const phase::GoodsFindings& facts) override
    {
        if (!m_audit || !m_used || m_zero || facts.run != m_opening || review.terminal.run != m_opening ||
            facts.frame != review.frame || review.frame != review.terminal.decisionFrame || !facts.frame ||
            facts.rooms != review.rooms || facts.localGoods != review.goods ||
            facts.births.size() != facts.removals.size() + facts.remainingLocal || facts.pickups.size() > facts.births.size())
            return std::nullopt;
        // 按完整句柄从出生原件独立扣除已退场及已核实的局内实例，不用末帧场上数量代替累计生成。
        std::set<std::uint32_t> generatedIds, outstanding, credited;
        for (const auto& birth : facts.births)
        {
            if (!generatedIds.insert(birth.entity.value).second)
                return std::nullopt;
            outstanding.insert(birth.entity.value);
        }
        for (const auto& removal : facts.removals)
            if (!outstanding.erase(removal.entity.value))
                return std::nullopt;
        if (outstanding.size() != facts.remainingLocal)
            return std::nullopt;
        for (const auto& pickup : facts.pickups)
            if (!generatedIds.contains(pickup.entity.value) || !credited.insert(pickup.entity.value).second)
                return std::nullopt;
        for (const auto& birth : facts.births)
        {
            if (!facts.localGoods.contains(birth.configId))
                return std::nullopt;
            generatedIds.erase(birth.entity.value);
            outstanding.erase(birth.entity.value);
            credited.erase(birth.entity.value);
        }
        if (!generatedIds.empty() || !outstanding.empty() || !credited.empty())
            return std::nullopt;
        // 引用仅在本局夹具日志内有效。先留两份独立检查记录，再记零读回；不是外部账本 ACK。
        const auto generated = record(Generation{facts.run, facts.frame, facts.rooms, facts.waveTemplates, facts.births});
        const auto picked = record(Pickup{facts.run, facts.frame, facts.localGoods, facts.order, facts.pickups, facts.removals,
                                          facts.remainingLocal});
        m_zero.emplace(phase::ZeroReadback{review, generated, picked, nextRecord(), generatedIds.size(),
                                          outstanding.size(), 0, facts.localGoods});
        record(*m_zero);
        std::printf("[party-natural] audited frames=0..%llu rooms=%zu births=%zu pickups=%zu removals=%zu local=%zu\n",
                    static_cast<unsigned long long>(facts.frame), facts.rooms.size(), facts.births.size(),
                    facts.pickups.size(), facts.removals.size(), facts.remainingLocal);
        return m_zero;
    }
    std::optional<phase::GroupWrapUp> wrapUp(const phase::Terminal& terminal, const phase::SeatSeal& seal,
                                            std::uint64_t frame) override
    {
        if (!m_zero || m_wrapped || terminal != m_zero->reviewed.terminal || seal.binding != m_opening.binding ||
            seal.seat != m_opening.seat || seal.frame != m_zero->reviewed.frame || frame != seal.frame ||
            seal.finalEntry != m_zero->finalEntry || seal.authorityRecord != m_zero->authorityRecord)
            return std::nullopt;
        phase::GroupWrapUp group{terminal, seal, frame, nextRecord()};
        record(group);
        m_wrapped = true;
        return group;
    }

private:
    struct Generation
    {
        phase::FrozenRun run;
        std::uint64_t frame;
        std::set<std::int32_t> rooms, waves;
        std::vector<sim::GoodsAuditEvent> births;
    };
    struct Pickup
    {
        phase::FrozenRun run;
        std::uint64_t frame;
        std::set<std::int32_t> goods;
        std::vector<sim::GoodsAuditKind> order;
        std::vector<sim::GoodsAuditEvent> pickups, removals;
        std::size_t remainingLocal;
    };
    using Record = std::variant<Generation, Pickup, phase::ZeroReadback, phase::GroupWrapUp>;
    std::uint64_t nextRecord() const { return m_records.size() + 1; }
    std::uint64_t record(Record value)
    {
        m_records.push_back(std::move(value));
        return m_records.size();
    }
    const phase::FrozenRun m_opening;
    const bool m_audit;
    bool m_used = false;
    bool m_wrapped = false;
    std::vector<Record> m_records;
    std::optional<phase::ZeroReadback> m_zero;
};

std::optional<std::string> readInput(const fs::path& path, std::size_t limit)
{
    std::error_code error;
    if (!fs::is_regular_file(fs::symlink_status(path, error)))
        return std::nullopt;
    const auto size = fs::file_size(path, error);
    if (error || !size || size > limit)
        return std::nullopt;
    std::string bytes(static_cast<std::size_t>(size), '\0');
    std::ifstream input(path, std::ios::binary);
    if (!input.read(bytes.data(), static_cast<std::streamsize>(size)) || input.peek() != EOF || input.bad())
        return std::nullopt;
    return bytes;
}

std::optional<phase::Digest> readDigest(const fs::path& path)
{
    constexpr std::string_view alphabet = "0123456789abcdef";
    phase::Digest result{};
    const auto text = readInput(path, 2 * result.size() + 1);
    if (!text || text->size() != 2 * result.size() + 1 || text->back() != '\n')
        return std::nullopt;
    for (std::size_t i = 0; i < result.size(); ++i)
    {
        const auto hi = alphabet.find((*text)[2 * i]);
        const auto lo = alphabet.find((*text)[2 * i + 1]);
        if (hi == std::string_view::npos || lo == std::string_view::npos)
            return std::nullopt;
        result[i] = static_cast<std::uint8_t>(16 * hi + lo);
    }
    if (result == phase::Digest{})
        return std::nullopt;
    return result;
}

bool writeNew(const fs::path& path, const std::string& bytes)
{
    // 独占创建，不用 exists + 覆盖写；失败保留现场，不重开同名文件。
#ifdef _WIN32
    auto* file = _wfopen(path.c_str(), L"wbx");
#else
    auto* file = std::fopen(path.c_str(), "wbx");
#endif
    if (!file)
        return false;
    const auto written = std::fwrite(bytes.data(), 1, bytes.size(), file);
    return std::fclose(file) == 0 && written == bytes.size();
}

std::optional<PB::BattleInternal::PhaseOneOriginals> playIsolated(const phase::Opening& opening,
    const phase::Runtime& runtime, const battle::BattleRoomConfig& expected, bool audit)
{
    FakeSender sender;
    const auto authority = std::make_shared<ExchangeAuthority>(opening.run, audit);
    auto room = battle::BattleRoom::createIsolated(sender, opening.create, opening.run, runtime, authority);
    const std::vector<std::int32_t> route = expected.copyId == 101 ? std::vector<std::int32_t>{2010101, 2010102}
                                                                 : std::vector<std::int32_t>{2010201, 2010203, 2010204};
    if (!room || !playToLock(*room, sender, expected, route) || sender.frames.back().has_victory_window())
        return std::nullopt;
    const auto originals = room->phaseOneOriginals();
    if (!originals || originals->opening() != opening.run || !originals->terminal() || originals->wrapUp() ||
        originals->zeroProof().has_value() != audit || originals->seal().has_value() != audit)
        return std::nullopt;
    if (audit)
    {
        const auto& seat = expected.players.front();
        const auto& proof = *originals->zeroProof();
        if (!phase::validZero(proof, *originals->terminal()) || proof.generationAuditRecord == proof.pickupAuditRecord ||
            proof.reviewed.rooms != std::set<std::int32_t>(route.begin(), route.end()) ||
            room->removePartyMember(expected.partyDungeonId, seat.playerId, seat.sessionId,
                                    PB::Types::PARTY_DEPARTURE_INTENT_RETURN_AFTER_VICTORY) != battle::PartyMemberRemovalCode::Accepted ||
            !room->finished() || !originals->wrapUp() || originals->wrapUp()->seal != *originals->seal())
            return std::nullopt;
    }
    const auto encoded = phase::encodeOriginals(*originals);
    if (!encoded || !encoded->has_terminal() || !encoded->terminal().has_victory() || encoded->has_zero() != audit ||
        encoded->has_seal() != audit || encoded->has_wrap_up() != audit ||
        encoded->terminal().decision_frame() != room->authority().currentFrame() ||
        encoded->terminal().victory().seats_size() != 1 || !encoded->terminal().victory().seats(0).present_at_lock())
        return std::nullopt;
    return encoded;
}

struct ExchangeCase
{
    phase::RunKey key;
    std::int32_t copyId;
    std::optional<phase::RunKey> predecessor;
    bool auditOnly;
};

constexpr phase::RunKey kFirst101{301, 9100000001ULL};
constexpr ExchangeCase kExchangeCases[] = {
    {kFirst101, 101, std::nullopt, false},
    {{302, 9100000002ULL}, 102, kFirst101, false},
    {{303, 9100000003ULL}, 101, kFirst101, true},
};

bool runExchange(const fs::path& root, bool audit)
{
    std::error_code error;
    if (!root.is_absolute() || !fs::is_directory(fs::symlink_status(root, error)))
        return false;
    if (fs::symlink_status(root / "originals.pb", error).type() != fs::file_type::not_found)
        return false;
    const auto bytes = readInput(root / "opening.pb", battle::kMaxBackendPayloadSize);
    const auto inputs = readDigest(root / "inputs.hex");
    const auto release = readDigest(root / "release.hex");
    if (!bytes || !inputs || !release)
        return false;

    // 只用测试清单选择预期目标，不从原件反推本机版本、输入摘要或配置关卡。
    PB::BattleInternal::PhaseOneOpening envelope;
    if (!envelope.ParseFromString(*bytes) || !envelope.has_create())
        return false;
    const auto& create = envelope.create();
    const phase::RunKey key{create.battle_id(), create.party_dungeon_id()};
    const auto selected = std::ranges::find_if(kExchangeCases, [&](const ExchangeCase& sample) {
        return sample.key == key && sample.copyId == create.copy_id() && (audit || !sample.auditOnly);
    });
    if (selected == std::end(kExchangeCases))
        return false;
    const auto copyId = selected->copyId;
    const auto expected = sampleConfig(selected->key.battleId, selected->key.partyDungeonId, copyId);
    const auto& copy = mugen::conf::Config::instance().get<mugen::conf::CopyConfig>(copyId);
    const phase::Runtime runtime{1, {*release, 1}, *inputs, copyId, copy.stageId, phase::Difficulty::Normal};
    const auto opening = phase::decodeOpening(*bytes, runtime);
    if (!opening || opening->run.binding.key != selected->key || opening->create.random_seed() != kSeed ||
        opening->create.players(0).session_id() != expected.players.front().sessionId ||
        opening->run.seat.playerId != expected.players.front().playerId ||
        opening->run.seat.characterId != expected.players.front().characterId)
        return false;
    const auto* prior = std::get_if<phase::PriorRelease>(&opening->run.history);
    if (selected->predecessor ? (!prior || prior->run != *selected->predecessor)
                              : !std::holds_alternative<phase::FirstAdmission>(opening->run.history))
        return false;

    const auto encoded = playIsolated(*opening, runtime, expected, audit);
    std::string output;
    return encoded && encoded->SerializeToString(&output) && writeNew(root / "originals.pb", output);
}

// 与跨进程样本使用同一真实建房、控制器、审核和显式返城流程；各局独立准入，不推导下一关资格。
void runAuditedSample(const battle::BattleRoomConfig& config)
{
    const auto request = createRequest(config);
    const auto& player = config.players.front();
    const auto& copy = mugen::conf::Config::instance().get<mugen::conf::CopyConfig>(config.copyId);
    const phase::Runtime runtime{1, {{9}, 1}, {8}, config.copyId, copy.stageId, phase::Difficulty::Normal};
    const phase::FrozenRun run{{{config.battleId, config.partyDungeonId}, battle::kServiceIdBattle, runtime.battleInstance,
                                config.copyId, runtime.difficulty, runtime.release, 1},
                               {player.playerId, player.characterId, player.slot, 1}, config.roomId, config.randomSeed,
                               runtime.inputsDigest, 11, phase::FirstAdmission{12}, request.players(0).SerializeAsString()};
    const auto encoded = playIsolated({run, request}, runtime, config, true);
    expect(encoded && encoded->zero().has_economic_generated() && encoded->zero().economic_generated() == 0 &&
               encoded->zero().has_economic_in_flight() && encoded->zero().economic_in_flight() == 0 &&
               encoded->seal().has_final_entry() && encoded->seal().final_entry() == 0 &&
               encoded->wrap_up().frame() == encoded->terminal().decision_frame(),
           "natural solo run audits the full goods stream before seat seal and explicit group wrap-up");
}
}  // namespace

void runPartyNaturalTests()
{
    runSample(301, 9100000001ULL, 101, {2010101, 2010102});
    runSample(302, 9100000002ULL, 102, {2010201, 2010203, 2010204});
    runAuditedSample(sampleConfig(301, 9100000001ULL, 101));
    runAuditedSample(sampleConfig(302, 9100000002ULL, 102));
}

// 显式选择此套件才允许文件交换；默认全量测试仍只运行上面的普通样本。
void runPartyNaturalSelectedTests()
{
    const auto* root = std::getenv("AXMOL_PHASE_ONE_EXCHANGE");
    if (!root)
        return runPartyNaturalTests();
    const auto* audit = std::getenv("AXMOL_PHASE_ONE_AUDIT");
    battle_test::expect((!audit || std::string_view(audit) == "1") && runExchange(root, audit != nullptr),
                        "isolated opening produces new originals.pb with exactly the requested evidence");
}
