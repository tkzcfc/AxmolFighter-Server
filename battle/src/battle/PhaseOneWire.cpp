#include "battle/PhaseOneWire.h"

#include "framework/Protocol.h"
#include <google/protobuf/io/coded_stream.h>
#include <google/protobuf/wire_format_lite.h>

#include <cstring>
#include <set>
#include <utility>

namespace battle::phase_one
{
namespace
{
namespace pb = PB::BattleInternal;

// 仅用生成的消息读取字段会合并重复标量和 oneof；保留 Create 内嵌 spec 的实际字节作独立比对。
enum class Record { Opening, Run, Prior, Create };

bool uniqueFields(std::string_view bytes, Record record, std::string_view spec)
{
    using Wire = google::protobuf::internal::WireFormatLite;
    google::protobuf::io::CodedInputStream stream(reinterpret_cast<const std::uint8_t*>(bytes.data()),
                                                  static_cast<int>(bytes.size()));
    std::set<int> seen;
    for (auto tag = stream.ReadTag(); tag != 0; tag = stream.ReadTag())
    {
        const int field = Wire::GetTagFieldNumber(tag);
        const bool prior = record == Record::Run && field == pb::PhaseOneFrozenRun::kPriorReleaseFieldNumber;
        if (!seen.insert(prior ? pb::PhaseOneFrozenRun::kFirstAdmissionRecordFieldNumber : field).second)
            return false;
        std::optional<Record> nested;
        if (record == Record::Opening && field == pb::PhaseOneOpening::kRunFieldNumber)
            nested = Record::Run;
        else if (record == Record::Opening && field == pb::PhaseOneOpening::kCreateFieldNumber)
            nested = Record::Create;
        else if (prior)
            nested = Record::Prior;
        const bool player = record == Record::Create && field == pb::BattleCreateReq::kPlayersFieldNumber;
        if (nested || player)
        {
            std::string body;
            if (Wire::GetTagWireType(tag) != Wire::WIRETYPE_LENGTH_DELIMITED || !Wire::ReadBytes(&stream, &body) ||
                (player ? body != spec : !uniqueFields(body, *nested, spec)))
                return false;
        }
        else if (!Wire::SkipField(&stream, tag))
            return false;
    }
    return stream.ConsumedEntireMessage();
}

std::optional<Digest> digest(const std::string& value)
{
    Digest result{};
    if (value.size() != result.size())
        return std::nullopt;
    std::memcpy(result.data(), value.data(), result.size());
    if (result == Digest{})
        return std::nullopt;
    return result;
}

std::optional<FrozenRun> decodeRun(const pb::PhaseOneFrozenRun& src)
{
    if (!src.has_battle_id() || !src.has_party_dungeon_id() || !src.has_battle_service() ||
        !src.has_battle_instance() || !src.has_copy_id() || !src.has_difficulty() ||
        src.difficulty() != pb::PHASE_ONE_DIFFICULTY_NORMAL || !src.has_release_fingerprint() ||
        !src.has_release_version() || !src.has_run_generation() || !src.has_player_id() ||
        !src.has_character_id() || !src.has_slot() || !src.has_occupancy_generation() ||
        !src.has_first_room() || !src.has_seed() || !src.has_inputs_digest() ||
        !src.has_admission_record() || !src.has_player_spec() || src.player_spec().empty())
        return std::nullopt;
    const auto fingerprint = digest(src.release_fingerprint());
    const auto inputs = digest(src.inputs_digest());
    if (!fingerprint || !inputs)
        return std::nullopt;
    const Binding binding{{src.battle_id(), src.party_dungeon_id()}, src.battle_service(), src.battle_instance(),
                          src.copy_id(), Difficulty::Normal, {*fingerprint, src.release_version()}, src.run_generation()};
    const Seat seat{src.player_id(), src.character_id(), src.slot(), src.occupancy_generation()};
    if (src.has_first_admission_record())
        return FrozenRun{binding, seat, src.first_room(), src.seed(), *inputs, src.admission_record(),
                         FirstAdmission{src.first_admission_record()}, src.player_spec()};
    if (!src.has_prior_release())
        return std::nullopt;
    const auto& prior = src.prior_release();
    if (!prior.has_battle_id() || !prior.has_party_dungeon_id() || !prior.has_character_id() ||
        !prior.has_release_fingerprint() || prior.release_fingerprint() != src.release_fingerprint() ||
        !prior.has_release_version() || !prior.has_occupancy_generation() || !prior.has_close_record() ||
        !prior.has_release_record())
        return std::nullopt;
    const PriorRelease history{{prior.battle_id(), prior.party_dungeon_id()}, prior.character_id(),
                               {*fingerprint, prior.release_version()}, prior.occupancy_generation(),
                               prior.close_record(), prior.release_record()};
    return FrozenRun{binding, seat, src.first_room(), src.seed(), *inputs, src.admission_record(), history,
                     src.player_spec()};
}

void encodeRun(const FrozenRun& run, pb::PhaseOneFrozenRun& dst)
{
    const auto& binding = run.binding;
    dst.set_battle_id(binding.key.battleId);
    dst.set_party_dungeon_id(binding.key.partyDungeonId);
    dst.set_battle_service(binding.battleService);
    dst.set_battle_instance(binding.battleInstance);
    dst.set_copy_id(binding.copyId);
    dst.set_difficulty(pb::PHASE_ONE_DIFFICULTY_NORMAL);
    dst.set_release_fingerprint(binding.release.fingerprint.data(), binding.release.fingerprint.size());
    dst.set_release_version(binding.release.version);
    dst.set_run_generation(binding.runGeneration);
    dst.set_player_id(run.seat.playerId);
    dst.set_character_id(run.seat.characterId);
    dst.set_slot(run.seat.slot);
    dst.set_occupancy_generation(run.seat.occupancyGeneration);
    dst.set_first_room(run.firstRoom);
    dst.set_seed(run.seed);
    dst.set_inputs_digest(run.inputsDigest.data(), run.inputsDigest.size());
    dst.set_admission_record(run.admissionRecord);
    dst.set_player_spec(run.playerSpec);
    if (const auto* first = std::get_if<FirstAdmission>(&run.history))
        dst.set_first_admission_record(first->record);
    else
    {
        const auto& prior = std::get<PriorRelease>(run.history);
        auto& out = *dst.mutable_prior_release();
        out.set_battle_id(prior.run.battleId);
        out.set_party_dungeon_id(prior.run.partyDungeonId);
        out.set_character_id(prior.characterId);
        out.set_release_fingerprint(prior.release.fingerprint.data(), prior.release.fingerprint.size());
        out.set_release_version(prior.release.version);
        out.set_occupancy_generation(prior.occupancyGeneration);
        out.set_close_record(prior.closeRecord);
        out.set_release_record(prior.releaseRecord);
    }
}

bool encodeTerminal(const Terminal& terminal, pb::PhaseOneTerminal& dst)
{
    dst.set_decision_frame(terminal.decisionFrame);
    if (std::holds_alternative<Aborted>(terminal.outcome))
    {
        dst.mutable_aborted();
        return true;
    }
    if (!terminal.decisionFrame)
        return false;
    if (std::holds_alternative<Failure>(terminal.outcome))
    {
        dst.mutable_failure();
        return true;
    }
    const auto& victory = std::get<PartyVictoryEvidence>(terminal.outcome);
    if (victory.lockFrame != terminal.decisionFrame || victory.seats.size() != 1)
        return false;
    const auto& seat = victory.seats.front();
    const auto& expected = terminal.run.seat;
    if (seat.slot != expected.slot || seat.characterId != expected.characterId || seat.playerId != expected.playerId)
        return false;
    auto& out = *dst.mutable_victory();
    out.set_lock_frame(victory.lockFrame);
    auto* player = out.add_seats();
    player->set_player_id(seat.playerId);
    player->set_character_id(seat.characterId);
    player->set_slot(seat.slot);
    player->set_present_at_lock(seat.presentAtLock);
    return true;
}
}  // namespace

std::optional<Opening> decodeOpening(std::string_view bytes, const Runtime& runtime)
{
    pb::PhaseOneOpening src;
    if (bytes.empty() || bytes.size() > kMaxBackendPayloadSize ||
        !src.ParseFromArray(bytes.data(), static_cast<int>(bytes.size())) || src.ByteSizeLong() != bytes.size() ||
        !src.has_run() || !src.has_create() || !src.has_pvp() || src.pvp() || src.create().pvp() != src.pvp())
        return std::nullopt;
    auto run = decodeRun(src.run());
    if (!run || !Originals::matches(src.create(), *run, runtime))
        return std::nullopt;
    if (!uniqueFields(bytes, Record::Opening, run->playerSpec))
        return std::nullopt;
    return Opening{std::move(*run), std::move(*src.mutable_create())};
}

std::optional<pb::PhaseOneOriginals> encodeOriginals(const Originals& originals)
{
    const auto& run = originals.opening();
    const auto& terminal = originals.terminal();
    const auto& zero = originals.zeroProof();
    const auto& seal = originals.seal();
    const auto& wrap = originals.wrapUp();
    pb::PhaseOneOriginals dst;
    encodeRun(run, *dst.mutable_run());
    if (terminal && (terminal->run != run || !encodeTerminal(*terminal, *dst.mutable_terminal())))
        return std::nullopt;
    if (zero)
    {
        if (!terminal || !validZero(*zero, *terminal))
            return std::nullopt;
        auto& out = *dst.mutable_zero();
        out.set_frame(zero->reviewed.frame);
        for (const auto id : zero->reviewed.rooms)
            out.add_rooms(id);
        for (const auto id : zero->reviewed.goods)
            out.add_goods(id);
        out.set_generation_audit_record(zero->generationAuditRecord);
        out.set_pickup_audit_record(zero->pickupAuditRecord);
        out.set_authority_record(zero->authorityRecord);
        out.set_economic_generated(*zero->economicGenerated);
        out.set_economic_in_flight(*zero->economicInFlight);
        out.set_final_entry(*zero->finalEntry);
        for (const auto id : zero->verifiedLocalGoods)
            out.add_verified_local_goods(id);
    }
    if (seal)
    {
        if (!zero || seal->binding != run.binding || seal->seat != run.seat || seal->frame != zero->reviewed.frame ||
            seal->finalEntry != zero->finalEntry || seal->authorityRecord != zero->authorityRecord)
            return std::nullopt;
        auto* out = dst.mutable_seal();
        out->set_frame(seal->frame);
        out->set_final_entry(seal->finalEntry);
        out->set_authority_record(seal->authorityRecord);
    }
    if (wrap)
    {
        if (!terminal || !seal || wrap->terminal != *terminal || wrap->seal != *seal || wrap->frame < seal->frame ||
            !wrap->authorityRecord)
            return std::nullopt;
        dst.mutable_wrap_up()->set_frame(wrap->frame);
        dst.mutable_wrap_up()->set_authority_record(wrap->authorityRecord);
    }
    return dst;
}
}  // namespace battle::phase_one
