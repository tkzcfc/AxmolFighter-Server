//! Isolated pre-Create boundary; the ordinary party route does not call it.
#![allow(dead_code)]

use std::num::NonZeroU64;

use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::battle_internal::{BattleCreateReq, BattleMode};

use crate::account::SelectionRef;
use crate::app::battle_spec::battle_player_spec;
use crate::domain::party::{PartyDungeonRecord, PartyPresence, PartySnapshot};
use crate::domain::phase_one_evidence::{
    AdmissionHistory, AdmissionSeat, EvidenceError, FrozenOpening, FrozenRun, IsolatedRun,
    OriginalPort, OriginalRunKey, ReconcileError, ReleaseVersion, RunBinding, SeatIdentity,
};
use crate::game_shared::GameShared;
use crate::player::mainline::CharacterId;
use crate::tables::{CopyTarget, Difficulty, GameTables, PhaseOnePve, RoomId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuntimeInputs {
    pub release: ReleaseVersion,
    /// Identity of the confirmed global runtime inputs, including encounters.
    pub digest: [u8; 32],
}

/// Capture the original ready selection when validating the actual spec. Hold
/// the existing transition guard across reservation, admission and Create.
pub(crate) struct PreCreate<'a> {
    pub party: &'a PartySnapshot,
    pub presence: &'a PartyPresence,
    pub selection: SelectionRef,
    pub run: &'a PartyDungeonRecord,
    pub target: CopyTarget,
    pub observed_inputs: RuntimeInputs,
    /// Build once with the existing seed allocator and actual BattlePlayerSpec.
    pub create: BattleCreateReq,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OpeningRequest {
    pub create: BattleCreateReq,
    pub source: ServerSource,
    pub target: CopyTarget,
    pub observed_inputs: RuntimeInputs,
    pub seat: SeatIdentity,
    pub required_clear: Option<CopyTarget>,
}

impl OpeningRequest {
    pub(crate) fn key(&self) -> OriginalRunKey {
        OriginalRunKey { battle_id: self.create.battle_id, party_dungeon_id: self.create.party_dungeon_id }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommittedClearReadback {
    pub character: CharacterId,
    pub target: CopyTarget,
    pub release: ReleaseVersion,
    pub original: OriginalRunKey,
    pub commit_record: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OccupancyReadback {
    pub original: OriginalRunKey,
    pub character: CharacterId,
    pub generation: NonZeroU64,
}

/// Constructed only by the independent adapter from authenticated reads, not
/// deserialized from client/Battle notices. References alone prove nothing.
#[derive(Debug)]
pub(crate) struct AdmissionReadback {
    pub opening: OpeningRequest,
    pub confirmed_inputs: RuntimeInputs,
    pub admission_record: NonZeroU64,
    pub run_generation: NonZeroU64,
    pub occupancy: Option<OccupancyReadback>,
    pub history: Option<AdmissionHistory>,
    pub clear: Option<CommittedClearReadback>,
}

/// The isolated adapter is a trust boundary, explicitly injected by its caller.
/// In one serial transaction it must verify the approved running inputs/source,
/// any required durable personal clear and predecessor, compare/set occupancy,
/// and freeze the opening. Success requires the current durability gate on that
/// transaction and its dependencies, plus authenticated same-key readback.
/// Unknown outcome must be resolved by original key, never by inventing a new
/// key or regenerating the opening seed. A matching readback shape is not
/// authentication; the injection site must never use a generic data provider.
#[async_trait::async_trait]
pub(crate) trait IsolatedAdmissionAuthority: Send + Sync {
    async fn authorize_and_read_back(
        &self,
        opening: &OpeningRequest,
    ) -> Result<AdmissionReadback, AuthorityDenial>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthorityDenial {
    NotProven,
    Occupied,
    MissingClear,
    Conflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionDenial {
    InvalidTarget,
    InvalidOpening,
    WrongSeat,
    LocalOwnershipChanged,
    NoIsolatedAuthority,
    Authority(AuthorityDenial),
    WrongReadback,
    WrongInputs,
    MissingOccupancy,
    MissingPredecessor,
    MissingClear,
    WrongClear,
    Evidence(EvidenceError),
}

#[derive(Debug)]
pub(crate) enum AdmissionDecision {
    LegacyUnconfigured,
    Denied(AdmissionDenial),
    Isolated(IsolatedOpening),
}

/// Successful adaptation of the readback, not a reusable Create authorization.
/// The caller still owns the current route/selection checks and must present
/// the immutable admission reference at the authorized Battle consumption edge.
#[derive(Debug)]
pub(crate) struct IsolatedOpening {
    frozen: FrozenRun,
    create: BattleCreateReq,
}

impl IsolatedOpening {
    #[cfg(test)]
    pub(crate) fn encode_exchange(&self) -> Result<Vec<u8>, crate::domain::phase_one_evidence::wire::WireError> {
        crate::domain::phase_one_evidence::wire::encode_opening(&self.frozen, &self.create)
    }

    /// Consumes the pre-Create result, not a client-provided battle identifier.
    /// The same immutable Create is kept for the isolated Battle adapter.
    pub(crate) async fn into_run(
        self,
        originals: &dyn OriginalPort,
    ) -> Result<(IsolatedRun, BattleCreateReq), ReconcileError> {
        let run = IsolatedRun::resume(&self.frozen, &self.create, originals).await?;
        Ok((run, self.create))
    }

    /// Persist the original proposal; these parts do not authorize Battle to start.
    pub(crate) fn into_parts(self) -> (FrozenRun, BattleCreateReq) {
        (self.frozen, self.create)
    }
}

/// Insert after concrete Battle preselection/enrollment, before any Create.
/// A denied configured target must not fall back to the ordinary route. If the
/// serial transaction may have committed, reconcile it by original key; local
/// reservation cleanup is not a durable release or proof of non-commit. A
/// successful readback does not replace same-Town revalidation after waits or
/// the send path's enqueue-time checks.
pub(crate) async fn admit_pre_create(
    shared: &GameShared,
    pending: &PreCreate<'_>,
    authority: Option<&dyn IsolatedAdmissionAuthority>,
) -> AdmissionDecision {
    let opening = match prepare(&shared.tables, pending) {
        Ok(Some(opening)) => opening,
        Ok(None) => return AdmissionDecision::LegacyUnconfigured,
        Err(reason) => return AdmissionDecision::Denied(reason),
    };
    let still_owned = || {
        let selection = pending.selection;
        shared.account.session_for_player(selection.player_id) == Some(selection.session_id)
            && shared.domain.town.town_instance_for_session(selection.session_id)
                == Some(pending.presence.town_instance_id)
            && shared.domain.party.inspect_party(pending.party.party_id).as_ref() == Some(pending.party)
            && shared.party_entry_active(pending.run)
            && shared.account.selections.lock().unwrap().ready(selection.session_id)
                .is_some_and(|(current, selected)| {
                    current == selection && battle_player_spec(
                        &shared.tables, selection.session_id, selection.player_id, selected, 0, 2,
                    ).is_ok_and(|spec| pending.create.players.as_slice() == [spec])
                })
    };
    request_isolated(shared.tables.phase_one_pve(), opening, authority, still_owned).await
}

async fn request_isolated(
    rules: &PhaseOnePve,
    opening: OpeningRequest,
    authority: Option<&dyn IsolatedAdmissionAuthority>,
    still_owned: impl Fn() -> bool,
) -> AdmissionDecision {
    let Some(authority) = authority else {
        return AdmissionDecision::Denied(AdmissionDenial::NoIsolatedAuthority);
    };
    if !still_owned() {
        return AdmissionDecision::Denied(AdmissionDenial::LocalOwnershipChanged);
    }
    let readback = match authority.authorize_and_read_back(&opening).await {
        Ok(readback) => readback,
        Err(reason) => return AdmissionDecision::Denied(AdmissionDenial::Authority(reason)),
    };
    if !still_owned() {
        return AdmissionDecision::Denied(AdmissionDenial::LocalOwnershipChanged);
    }
    match verify_readback(rules, opening, readback) {
        Ok(opening) => AdmissionDecision::Isolated(opening),
        Err(reason) => AdmissionDecision::Denied(reason),
    }
}

fn prepare(tables: &GameTables, pending: &PreCreate<'_>) -> Result<Option<OpeningRequest>, AdmissionDenial> {
    let PreCreate { party, presence, selection, run, target, observed_inputs, create } = pending;
    if target.copy.0 <= 0 || target.copy.0 != create.copy_id || create.copy_id != run.copy_id {
        return Err(AdmissionDenial::InvalidTarget);
    }
    // A wrong mode on either configured copy is not an unconfigured old route.
    let rules = tables.phase_one_pve();
    if !rules.contains(CopyTarget { difficulty: Difficulty::Normal, ..*target }) {
        return Ok(None);
    }
    if target.difficulty != Difficulty::Normal {
        return Err(AdmissionDenial::InvalidTarget);
    }
    let character = CharacterId(selection.character_id);
    // Phase-one config is loaded against this same initial-room catalog.
    if !tables.allows_party_dungeon(target.copy, RoomId(create.room_id)) || create.room_id != run.room_id {
        return Err(AdmissionDenial::InvalidTarget);
    }
    let mut required_clear = None;
    // Discover the rule's query, not its verdict. Only the independent authority
    // can satisfy this dependency in the serial admission transaction.
    let _ = rules.access(character.0, *target, |_, required| {
        required_clear = Some(required);
        false
    });
    let ([member], [original], [player]) = (party.members.as_slice(), run.members.as_slice(), create.players.as_slice()) else {
        return Err(AdmissionDenial::WrongSeat);
    };
    if party.reservation_id != Some(run.reservation_id) || party.dungeon_started
        || create.battle_id == 0 || create.battle_id != run.battle_id
        || create.party_dungeon_id == 0 || create.party_dungeon_id != run.party_dungeon_id
        || create.random_seed == 0 || create.pvp || create.mode != BattleMode::PartyDungeon as i32
        || observed_inputs.digest == [0; 32] || observed_inputs.release.fingerprint == [0; 32]
    {
        return Err(AdmissionDenial::InvalidOpening);
    }
    if !member.online || member.player_id != party.leader_player_id
        || member.player_id <= 0 || member.player_id != selection.player_id
        || member.player_id != original.player_id || member.player_id != player.player_id
        || character.0 <= 0 || member.character_id != character.0 || player.character_id != character.0
        || member.class_id != player.class_id || member.profession_id != player.profession_id
        || player.slot != 0 || player.camp != 2 || player.session_id == 0
        || player.session_id != selection.session_id || player.session_id != original.session_id
        || presence.participants.as_slice() != &[(player.player_id, player.session_id)]
        || original.town_instance_id != presence.town_instance_id
    {
        return Err(AdmissionDenial::WrongSeat);
    }
    let instance = i32::try_from(run.battle_instance_id).map_err(|_| AdmissionDenial::InvalidOpening)?;
    Ok(Some(OpeningRequest {
        create: create.clone(),
        source: ServerSource::new(SERVICE_ID_BATTLE, instance),
        target: *target,
        observed_inputs: *observed_inputs,
        seat: SeatIdentity { player_id: player.player_id, character, slot: player.slot },
        required_clear,
    }))
}

pub(crate) fn verify_readback(
    rules: &PhaseOnePve,
    opening: OpeningRequest,
    readback: AdmissionReadback,
) -> Result<IsolatedOpening, AdmissionDenial> {
    if readback.opening != opening {
        return Err(AdmissionDenial::WrongReadback);
    }
    if readback.confirmed_inputs != opening.observed_inputs {
        return Err(AdmissionDenial::WrongInputs);
    }
    let key = opening.key();
    let occupancy = readback.occupancy.ok_or(AdmissionDenial::MissingOccupancy)?;
    if occupancy.original != key || occupancy.character != opening.seat.character {
        return Err(AdmissionDenial::WrongReadback);
    }
    let history = readback.history.ok_or(AdmissionDenial::MissingPredecessor)?;
    if let Some(required) = opening.required_clear {
        let clear = readback.clear.ok_or(AdmissionDenial::MissingClear)?;
        if clear.target != required || clear.character != opening.seat.character
            || clear.release != readback.confirmed_inputs.release
            || clear.original == key || clear.original.battle_id == 0 || clear.original.party_dungeon_id == 0
        {
            return Err(AdmissionDenial::WrongClear);
        }
        // A prior clear from this scope and positive no-history finding are inconsistent.
        if matches!(history, AdmissionHistory::FirstAdmission { .. }) {
            return Err(AdmissionDenial::MissingPredecessor);
        }
    }
    let binding = RunBinding {
        key, battle_source: opening.source, target: opening.target,
        release: readback.confirmed_inputs.release, run_generation: readback.run_generation,
    };
    let seat = AdmissionSeat { identity: opening.seat, occupancy_generation: occupancy.generation };
    let [player] = opening.create.players.as_slice() else {
        return Err(AdmissionDenial::WrongSeat);
    };
    let initial = FrozenOpening::new(
        RoomId(opening.create.room_id),
        NonZeroU64::new(opening.create.random_seed).ok_or(AdmissionDenial::InvalidOpening)?,
        readback.confirmed_inputs.digest,
        readback.admission_record,
        history,
        player,
    );
    let frozen = FrozenRun::freeze_opening(binding, seat, initial, rules).map_err(AdmissionDenial::Evidence)?;
    Ok(IsolatedOpening { frozen, create: opening.create })
}

#[cfg(test)]
mod tests;
