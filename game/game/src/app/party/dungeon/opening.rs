use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

use protocol::battle_internal::{BattleCreateReq, BattleMode};
use protocol::game::PartyEnterDungeonReq;
use protocol::types::BattlePlayerSpec;

use crate::account::{SelectedCharacter, SelectionRef};
use crate::app::battle_spec::battle_player_spec;
pub(super) use crate::app::battle_spec::prologue_pending as pending;
use crate::app::party::phase_one_admission::{
    AdmissionDecision, AdmissionDenial, IsolatedAdmissionAuthority, IsolatedOpening, PreCreate,
    RuntimeInputs, admit_pre_create,
};
use crate::domain::party::{PartyDungeonMemberStatus, PartyDungeonRecord, PartyPresence, PartySnapshot};
use crate::domain::phase_one_evidence::OriginalRunKey;
use crate::domain::town::TownSessionState;
use crate::game_shared::GameShared;
use crate::player::{PlayerSessionDelegate, SelectionPin};
use crate::tables::{CopyId, CopyTarget, Difficulty, RoomId};

pub(super) const PENDING: &str = "party member must finish the prologue first";
const UNAVAILABLE: &str = "personal dungeon admission unavailable";
const CHANGED: (i32, &str) = (409, "party member selection changed");
const DEPARTURE_CHANGED: (i32, &str) = (409, "mainline departure changed");
type Rejection = (i32, &'static str);

pub(super) fn check_selections(
    delegate: &PlayerSessionDelegate,
    party: &PartySnapshot,
) -> Result<(), Rejection> {
    let account = &delegate.shared.account;
    for member in &party.members {
        let sid = account.session_for_player(member.player_id).ok_or(CHANGED)?;
        let selected = account.character_for_session(sid)
            .ok_or((402, "party member has no selected character"))?;
        if pending(&selected) {
            return Err((409, PENDING));
        }
    }
    Ok(())
}

pub(super) fn capture_roster(
    delegate: &PlayerSessionDelegate, party: &PartySnapshot,
) -> Result<Vec<SelectionPin>, Rejection> {
    let account = &delegate.shared.account;
    let sessions = account.account_sessions.lock().unwrap();
    let selections = account.selections.lock().unwrap();
    party.members.iter().map(|member| {
        let session = *sessions.get(&member.player_id).ok_or(CHANGED)?;
        let (owner, selected) = selections.ready(session).ok_or(CHANGED)?;
        if owner.player_id != member.player_id { return Err(CHANGED); }
        if pending(selected) { return Err((409, PENDING)); }
        Ok(SelectionPin { owner, selected: Arc::clone(selected) })
    }).collect()
}

pub(super) fn ordinary_entry(
    delegate: &PlayerSessionDelegate,
    party: &PartySnapshot,
    req: &PartyEnterDungeonReq,
) -> Result<(), Rejection> {
    check_selections(delegate, party)?;
    match PersonalOpening::capture(delegate, party, req)? {
        Some(_) => Err((503, UNAVAILABLE)),
        None => Ok(()),
    }
}

/// Only a trusted host may supply this capability, never a client or an exchange
/// file. The adapter must reconcile uncertain admissions by original key and
/// retain durable occupancy independently of local rollback and BattleCancel.
pub(crate) trait TrustedOpening: IsolatedAdmissionAuthority {
    #[cfg(test)]
    fn fixture_battle_id(&self) -> Option<u32> { None }

    fn inputs(&self) -> RuntimeInputs;

    /// Synchronous, nonblocking enqueue under the lifecycle fence; no Game
    /// callbacks. None guarantees no send. Every possible send must return a
    /// receiver, even on transport failure. Only authenticated acceptance of
    /// this immutable opening may complete it successfully.
    fn enqueue(&self, opening: IsolatedOpening) -> Option<oneshot::Receiver<Accepted>>;
}

pub(crate) struct Accepted {
    pub key: OriginalRunKey,
    pub instance: u32,
}

pub(super) enum CreateAttempt {
    Confirmed,
    Unconfirmed,
}

pub(super) struct PersonalRoute<'a> {
    seat: PersonalOpening,
    spec: BattlePlayerSpec,
    trusted: &'a dyn TrustedOpening,
    inputs: RuntimeInputs,
    town: TownSessionState,
    town_epoch: u128,
}

pub(super) async fn route<'a>(
    delegate: &'a PlayerSessionDelegate,
    party: &PartySnapshot,
    req: &PartyEnterDungeonReq,
) -> Result<Option<PersonalRoute<'a>>, Rejection> {
    check_selections(delegate, party)?;
    let Some(mut seat) = PersonalOpening::capture(delegate, party, req)? else { return Ok(None) };
    let trusted = delegate.shared.personal_opening().ok_or((503, UNAVAILABLE))?;
    let inputs = trusted.inputs();
    if inputs.digest == [0; 32] || inputs.release.fingerprint == [0; 32] {
        return Err((503, UNAVAILABLE));
    }
    let state = &delegate.shared.domain.town;
    let town_epoch = state.town_service_epoch();
    let town = *state.town_sessions.lock().unwrap().get(&seat.selection.session_id).ok_or(CHANGED)?;
    let id = seat.selection;
    delegate.shared.mainline_authority().ok_or((503, UNAVAILABLE))?;
    let mut pin = SelectionPin { owner: id, selected: Arc::clone(&seat.selected) };
    let spec = delegate.refresh_growth(&mut pin, |latest| {
        battle_player_spec(&delegate.shared.tables, id.session_id, id.player_id, latest, 0, 2).ok()
    }).await.ok_or((503, UNAVAILABLE))?;
    seat.selected = pin.selected;
    let route = PersonalRoute { seat, spec, trusted, inputs, town, town_epoch };
    route.before_reservation(delegate, party)?;
    Ok(Some(route))
}

impl PersonalRoute<'_> {
    pub(super) fn before_reservation(
        &self, delegate: &PlayerSessionDelegate, party: &PartySnapshot,
    ) -> Result<(), Rejection> {
        if self.seat.party_id != party.party_id || self.seat.party_revision != party.revision
            || delegate.shared.domain.party.inspect_party(party.party_id).as_ref() != Some(party)
            || !delegate.live_on_this_session(self.seat.selection.player_id)
            || !self.seat.selected_now(delegate)
        {
            return Err(DEPARTURE_CHANGED);
        }
        Ok(())
    }

    pub(super) fn check_prepared(
        &self,
        delegate: &PlayerSessionDelegate,
        party: &PartySnapshot,
        presence: &PartyPresence,
        req: &PartyEnterDungeonReq,
        players: &[BattlePlayerSpec],
    ) -> Result<(), Rejection> {
        let seat = &self.seat;
        if !seat.matches_reservation(party)
            || req.copy_id != seat.target.copy.0 || req.room_id != seat.room.0
            || players != std::slice::from_ref(&self.spec)
            || presence.participants != [(seat.selection.player_id, seat.selection.session_id)]
            || presence.town_instance_id != self.town.instance_id
            || delegate.shared.domain.town.town_service_epoch() != self.town_epoch
            || !seat.selected_now(delegate)
        {
            return Err(CHANGED);
        }
        Ok(())
    }

    // Match the enrollment/entry lock order. Hold the live battle claim through
    // enqueue, not through the async authority read or the delivery receipt.
    fn fenced<T>(
        &self,
        delegate: &PlayerSessionDelegate,
        reservation: &PartySnapshot,
        run: &PartyDungeonRecord,
        epoch: u128,
        apply: impl FnOnce() -> T,
    ) -> Result<T, Rejection> {
        let shared = &delegate.shared;
        let domain = &shared.domain;
        let id = self.seat.selection;
        let battle = domain.battle.battle_service_lifecycle.lock().unwrap();
        let town = domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = shared.account.account_sessions.lock().unwrap();
        let towns = domain.town.town_sessions.lock().unwrap();
        let parties = domain.party.party_authority.lock().unwrap();
        if battle.epoch != epoch || battle.instances.get(&run.battle_instance_id) == Some(&false)
            || town.epoch != self.town_epoch || town.instances.get(&self.town.instance_id) == Some(&false)
            || sessions.get(&id.player_id) != Some(&id.session_id)
            || towns.get(&id.session_id) != Some(&self.town)
            || !self.seat.matches_reservation(reservation)
            || parties.inspect(self.seat.party_id).as_ref() != Some(reservation)
            || reservation.reservation_id != Some(run.reservation_id)
        {
            return Err(CHANGED);
        }
        // Keep both records locked: a result claim can otherwise win between
        // party_entry_active() and enqueue. Return attempts must still be original.
        let active = domain.battle.active_battles.lock().unwrap();
        let runs = domain.party.party_dungeons.lock().unwrap();
        let retained = runs.get(&run.battle_id).ok_or(CHANGED)?;
        let ([original], [member]) = (run.members.as_slice(), retained.members.as_slice()) else {
            return Err(CHANGED);
        };
        if active.get(&run.battle_id).is_none_or(|b| {
            b.battle_instance_id != run.battle_instance_id || b.player_ids != [id.player_id]
        }) || domain.party.party_recovery_pending(run.battle_id)
            || retained.battle_id != run.battle_id
            || retained.battle_instance_id != run.battle_instance_id
            || retained.party_dungeon_id != run.party_dungeon_id
            || retained.reservation_id != run.reservation_id
            || retained.copy_id != run.copy_id || retained.room_id != run.room_id
            || member.player_id != id.player_id || member.session_id != id.session_id
            || member.town_instance_id != self.town.instance_id
            || member.standing_return != original.standing_return
            || member.enter_id != original.enter_id || member.return_enter_id != original.return_enter_id
        {
            return Err(CHANGED);
        }
        let statuses = domain.party.party_dungeon_member_status.lock().unwrap();
        let players = domain.battle.player_battles.lock().unwrap();
        let routes = domain.battle.battle_sessions.lock().unwrap();
        let selections = shared.account.selections.lock().unwrap();
        let attempts = domain.party.lock_route_attempts();
        if statuses.get(&(run.battle_id, id.session_id)) != Some(&PartyDungeonMemberStatus::Active)
            || players.contains_key(&id.player_id) || routes.contains_key(&id.session_id)
            || attempts.instance_for(run.battle_id, id.session_id) != Some(&run.battle_instance_id)
            || !delegate.identity.is_active() || delegate.session_id != id.session_id
            || selections.ready(id.session_id).is_none_or(|(current, value)| {
                current != id || !Arc::ptr_eq(value, &self.seat.selected)
            })
        {
            return Err(CHANGED);
        }
        Ok(apply())
    }

    /// Err means definitely unsent. Once enqueue may have happened, failure
    /// always goes through the existing cancel/recovery branch, never retry.
    pub(super) async fn consume(
        self,
        delegate: &PlayerSessionDelegate,
        reservation: &PartySnapshot,
        presence: &PartyPresence,
        run: &PartyDungeonRecord,
        epoch: u128,
        timeout: Duration,
    ) -> Result<CreateAttempt, Rejection> {
        self.fenced(delegate, reservation, run, epoch, || ())?;
        if self.trusted.inputs() != self.inputs {
            return Err((503, UNAVAILABLE));
        }
        let opening = self.seat.admit(delegate, reservation, presence, run, &self.spec, self.inputs, Some(self.trusted))
            .await.map_err(|_| (503, UNAVAILABLE))?;
        let refreshed = delegate.revalidate_same_town(&[]).await?;
        if refreshed.participants != presence.participants || refreshed.town_instance_id != presence.town_instance_id
            || self.trusted.inputs() != self.inputs
        {
            return Err(CHANGED);
        }
        let receipt = self.fenced(delegate, reservation, run, epoch, || self.trusted.enqueue(opening))?
            .ok_or((503, UNAVAILABLE))?;
        let Ok(Ok(accepted)) = tokio::time::timeout(timeout, receipt).await else {
            return Ok(CreateAttempt::Unconfirmed);
        };
        if accepted.key.battle_id == run.battle_id
            && accepted.key.party_dungeon_id == run.party_dungeon_id
            && accepted.instance == run.battle_instance_id
            && self.trusted.inputs() == self.inputs
            && self.fenced(delegate, reservation, run, epoch, || ()).is_ok()
        {
            Ok(CreateAttempt::Confirmed)
        } else {
            Ok(CreateAttempt::Unconfirmed)
        }
    }
}

pub(super) fn create_request(
    shared: &GameShared,
    record: &PartyDungeonRecord,
    players: Vec<BattlePlayerSpec>,
) -> BattleCreateReq {
    BattleCreateReq {
        battle_id: record.battle_id,
        room_id: record.room_id,
        random_seed: shared.next_random_seed(),
        pvp: false,
        players,
        mode: BattleMode::PartyDungeon as i32,
        copy_id: record.copy_id,
        party_dungeon_id: record.party_dungeon_id,
    }
}

// A personal opening is never an ordinary Create permit. Capture the selection
// revision and snapshot together; even reselecting the same id invalidates it.
struct PersonalOpening {
    party_id: u64,
    party_revision: u64,
    target: CopyTarget,
    room: RoomId,
    selection: SelectionRef,
    selected: Arc<SelectedCharacter>,
}

impl PersonalOpening {
    fn matches_reservation(&self, party: &PartySnapshot) -> bool {
        // Reserving is the sole allowed revision advance since the 1342 intent.
        party.party_id == self.party_id && self.party_revision.checked_add(1) == Some(party.revision)
            && party.reservation_id.is_some() && !party.dungeon_started
            && party.leader_player_id == self.selection.player_id
            && matches!(party.members.as_slice(), [member] if member.online
                && member.player_id == self.selection.player_id
                && member.character_id == self.selection.character_id)
    }

    fn capture(
        delegate: &PlayerSessionDelegate,
        party: &PartySnapshot,
        req: &PartyEnterDungeonReq,
    ) -> Result<Option<Self>, Rejection> {
        // A delayed party update must not turn a personal request into a group Create.
        let ordinary = || if req.mainline_departure.is_some() { Err(DEPARTURE_CHANGED) } else { Ok(None) };
        let [member] = party.members.as_slice() else { return ordinary() };
        if let Some(intent) = &req.mainline_departure
            && (intent.party_id == 0 || intent.party_revision == 0 || intent.character_id <= 0
                || intent.party_id != party.party_id || intent.party_revision != party.revision
                || intent.character_id != member.character_id || party.in_dungeon())
        {
            return Err(DEPARTURE_CHANGED);
        }
        let tables = &delegate.shared.tables;
        let target = CopyTarget { copy: CopyId(req.copy_id), difficulty: Difficulty::Normal };
        let room = RoomId(req.room_id);
        if !tables.allows_party_dungeon(target.copy, room) {
            return Err((400, "invalid dungeon selection"));
        }
        // Only synthetic test catalogs may omit phase-one configuration.
        #[cfg(test)]
        if tables.phase_one_pve_if_loaded().is_none() {
            return ordinary();
        }
        if !tables.phase_one_pve().contains(target) {
            return ordinary();
        }
        if !member.online || member.player_id != party.leader_player_id
            || delegate.account_id() != Some(member.player_id)
            || !delegate.live_on_this_session(member.player_id)
        {
            return Err(CHANGED);
        }
        let (selection, selected) = delegate.shared.account.selections.lock().unwrap()
            .ready(delegate.session_id).map(|(id, value)| (id, Arc::clone(value))).ok_or(CHANGED)?;
        if selection.player_id != member.player_id || selection.character_id != member.character_id
            || selected.character.character_id != member.character_id
            || selected.character.class_id != member.class_id
            || selected.character.profession_id != member.profession_id
        {
            return Err(CHANGED);
        }
        if pending(&selected) {
            return Err((409, PENDING));
        }
        // Only a host without readback must rely on the old loadout here.
        // A verified level threshold can change the derived authorization.
        if req.mainline_departure.is_none() && delegate.shared.mainline_authority().is_none() {
            battle_player_spec(tables, selection.session_id, selection.player_id, &selected, 0, 2)
                .map_err(|_| (400, "invalid personal battle loadout"))?;
        }
        Ok(Some(Self { party_id: party.party_id, party_revision: party.revision, target, room, selection, selected }))
    }

    fn selected_now(&self, delegate: &PlayerSessionDelegate) -> bool {
        delegate.shared.account.selections.lock().unwrap().ready(self.selection.session_id)
            .is_some_and(|(id, value)| id == self.selection && Arc::ptr_eq(value, &self.selected))
    }

    /// Only the consuming route can present this opening to Battle.
    async fn admit(
        &self,
        delegate: &PlayerSessionDelegate,
        reservation: &PartySnapshot,
        presence: &PartyPresence,
        run: &PartyDungeonRecord,
        spec: &BattlePlayerSpec,
        inputs: RuntimeInputs,
        authority: Option<&dyn IsolatedAdmissionAuthority>,
    ) -> Result<IsolatedOpening, AdmissionDenial> {
        let shared = &delegate.shared;
        let current = || {
            delegate.session_id == self.selection.session_id
                && delegate.account_id() == Some(self.selection.player_id)
                && delegate.live_on_this_session(self.selection.player_id)
                && self.matches_reservation(reservation)
                && reservation.reservation_id == Some(run.reservation_id)
                && shared.domain.party.inspect_party(self.party_id).as_ref() == Some(reservation)
                && shared.party_entry_active(run)
                && {
                    let attempts = shared.domain.party.lock_route_attempts();
                    attempts.instance_for(run.battle_id, self.selection.session_id)
                        == Some(&run.battle_instance_id)
                }
                && self.selected_now(delegate)
        };
        if self.room.0 != run.room_id || self.target.copy.0 != run.copy_id {
            return Err(AdmissionDenial::InvalidTarget);
        }
        if !current() {
            return Err(AdmissionDenial::LocalOwnershipChanged);
        }
        let request = PreCreate {
            party: reservation,
            presence,
            selection: self.selection,
            run,
            target: self.target,
            observed_inputs: inputs,
            create: create_request(shared, run, vec![spec.clone()]),
        };
        match admit_pre_create(shared, &request, authority).await {
            AdmissionDecision::Denied(reason) => Err(reason),
            AdmissionDecision::LegacyUnconfigured => Err(AdmissionDenial::InvalidTarget),
            AdmissionDecision::Isolated(opening) if current() => Ok(opening),
            AdmissionDecision::Isolated(_) => Err(AdmissionDenial::LocalOwnershipChanged),
        }
    }
}

#[cfg(test)]
mod tests;
