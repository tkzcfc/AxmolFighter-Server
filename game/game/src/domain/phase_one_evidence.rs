//! Pure checks on phase-one original facts, not on legacy 60002 results.
//!
//! The future isolated handoff adapter must authenticate the original producer
//! and load the immutable admission and original facts, not supply live Game
//! state. These types neither import originals nor prove transactional durability.
#![allow(dead_code)] // Some isolated evidence paths have no runtime adapter yet.

use std::collections::HashSet;
use std::num::NonZeroU64;

use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;
use prost::Message;
use protocol::types::BattlePlayerSpec;

use crate::player::mainline::CharacterId;
use crate::tables::{CopyTarget, Difficulty, PhaseOnePve, RoomId};

mod isolated;
pub(crate) mod wire;
pub(crate) use isolated::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct OriginalRunKey {
    pub battle_id: u32,
    pub party_dungeon_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReleaseVersion {
    /// Opaque fingerprint of the approved build/rules/config combination.
    pub fingerprint: [u8; 32],
    pub version: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunBinding {
    pub key: OriginalRunKey,
    /// Original Battle producer, not the delivery relay's source.
    pub battle_source: ServerSource,
    pub target: CopyTarget,
    pub release: ReleaseVersion,
    /// Equality/authority only; never a cross-run sequence number.
    pub run_generation: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeatIdentity {
    pub player_id: i64,
    pub character: CharacterId,
    pub slot: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdmissionSeat {
    pub identity: SeatIdentity,
    pub occupancy_generation: NonZeroU64,
}

/// A reference to the limited close/release facts, never the prior result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PriorRelease {
    pub run: OriginalRunKey,
    pub character: CharacterId,
    pub release: ReleaseVersion,
    pub occupancy_generation: NonZeroU64,
    pub close_record: NonZeroU64,
    pub release_record: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionHistory {
    /// Positive serial-admission finding, not an absent predecessor lookup.
    FirstAdmission { record: NonZeroU64 },
    AfterRelease(PriorRelease),
}

/// Retains the exact initial wire projection, including optional fields and
/// ordering. This is not a new storage or wire format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrozenOpening {
    pub room: RoomId,
    pub seed: NonZeroU64,
    pub inputs_digest: [u8; 32],
    pub admission_record: NonZeroU64,
    pub history: AdmissionHistory,
    player_spec: Vec<u8>,
}

impl FrozenOpening {
    pub(crate) fn new(
        room: RoomId,
        seed: NonZeroU64,
        inputs_digest: [u8; 32],
        admission_record: NonZeroU64,
        history: AdmissionHistory,
        player: &BattlePlayerSpec,
    ) -> Self {
        Self { room, seed, inputs_digest, admission_record, history, player_spec: player.encode_to_vec() }
    }

    pub(crate) fn player_spec_bytes(&self) -> &[u8] {
        &self.player_spec
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrozenRun {
    binding: RunBinding,
    seats: Vec<AdmissionSeat>,
    opening: Option<FrozenOpening>,
}

impl FrozenRun {
    pub(crate) fn freeze(
        binding: RunBinding,
        seats: Vec<AdmissionSeat>,
        rules: &PhaseOnePve,
    ) -> Result<Self, EvidenceError> {
        Self::freeze_configured(binding, seats, rules.contains(binding.target))
    }

    fn freeze_configured(
        binding: RunBinding,
        seats: Vec<AdmissionSeat>,
        configured: bool,
    ) -> Result<Self, EvidenceError> {
        if !configured || binding.target.difficulty != Difficulty::Normal {
            return Err(EvidenceError::WrongTarget);
        }
        if binding.battle_source.service_id != SERVICE_ID_BATTLE
            || binding.battle_source.instance_id < 0
        {
            return Err(EvidenceError::WrongSource);
        }
        if binding.key.battle_id == 0 || binding.key.party_dungeon_id == 0 {
            return Err(EvidenceError::WrongRun);
        }
        if binding.release.fingerprint == [0; 32] {
            return Err(EvidenceError::WrongRelease);
        }
        // Match Battle's dense slot range, but retain create order in the evidence.
        let mut slots = HashSet::new();
        let mut players = HashSet::new();
        let mut characters = HashSet::new();
        if !(1..=4).contains(&seats.len())
            || seats.iter().any(|seat| {
                let id = seat.identity;
                !(0..seats.len() as i32).contains(&id.slot)
                    || id.player_id <= 0
                    || id.character.0 <= 0
                    || !slots.insert(id.slot)
                    || !players.insert(id.player_id)
                    || !characters.insert(id.character)
            })
        {
            return Err(EvidenceError::WrongOriginalSeats);
        }
        Ok(Self { binding, seats, opening: None })
    }

    pub(crate) fn freeze_opening(
        binding: RunBinding,
        seat: AdmissionSeat,
        opening: FrozenOpening,
        rules: &PhaseOnePve,
    ) -> Result<Self, EvidenceError> {
        let mut frozen = Self::freeze(binding, vec![seat], rules)?;
        let player = BattlePlayerSpec::decode(opening.player_spec_bytes())
            .map_err(|_| EvidenceError::WrongOriginalSeats)?;
        if player.session_id == 0 || player.slot != seat.identity.slot
            || player.player_id != seat.identity.player_id
            || player.character_id != seat.identity.character.0
        {
            return Err(EvidenceError::WrongOriginalSeats);
        }
        if opening.room.0 <= 0 || opening.inputs_digest == [0; 32] {
            return Err(EvidenceError::WrongOpening);
        }
        if let AdmissionHistory::AfterRelease(prior) = opening.history
            && (prior.run == binding.key || prior.run.battle_id == 0
                || prior.run.party_dungeon_id == 0
                || prior.character != seat.identity.character || prior.release != binding.release
                || prior.occupancy_generation == seat.occupancy_generation)
        {
            return Err(EvidenceError::WrongPredecessor);
        }
        frozen.opening = Some(opening);
        Ok(frozen)
    }

    pub(crate) fn opening(&self) -> Option<&FrozenOpening> {
        self.opening.as_ref()
    }

    pub(crate) fn binding(&self) -> RunBinding {
        self.binding
    }

    pub(crate) fn seats(&self) -> &[AdmissionSeat] {
        &self.seats
    }

    fn check_binding(&self, original: RunBinding) -> Result<(), EvidenceError> {
        let expected = self.binding;
        if original.battle_source != expected.battle_source {
            return Err(EvidenceError::WrongSource);
        }
        if original.key != expected.key {
            return Err(EvidenceError::WrongRun);
        }
        if original.target != expected.target {
            return Err(EvidenceError::WrongTarget);
        }
        if original.release != expected.release {
            return Err(EvidenceError::WrongRelease);
        }
        if original.run_generation != expected.run_generation {
            return Err(EvidenceError::WrongGeneration);
        }
        Ok(())
    }

    /// Compare tuple only. The release adapter still needs the independently
    /// authenticated limited closing proof, durable dependencies and its own CAS.
    pub(crate) fn release_match(&self, character: CharacterId) -> Option<ReleaseMatch> {
        self.seats.iter().find(|seat| seat.identity.character == character).map(|seat| {
            ReleaseMatch { binding: self.binding, seat: *seat }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReleaseMatch {
    pub binding: RunBinding,
    pub seat: AdmissionSeat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Original<T> {
    pub binding: RunBinding,
    pub fact: T,
}

/// Mirrors Battle's PartyVictorySeatEvidence. `present_at_lock` is measured
/// after confirmed removals. Dead but still seated counts; health is not input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VictorySeat {
    pub identity: SeatIdentity,
    pub present_at_lock: bool,
}

/// Mirrors Battle's PartyVictoryEvidence (including the full-width frame).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VictoryEvidence {
    pub lock_frame: u64,
    pub seats: Vec<VictorySeat>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Victory(VictoryEvidence),
    Failure,
    Aborted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Terminal {
    /// First authoritative decision frame, not the end-of-window frame.
    pub decision_frame: u64,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvidenceError {
    WrongSource,
    WrongRun,
    WrongTarget,
    WrongRelease,
    WrongGeneration,
    WrongOriginalSeats,
    WrongOpening,
    WrongPredecessor,
    WrongFrameOrder,
    DuplicateSeal,
    MissingSeal,
}

/// Complete checked terminal original. Inside the isolated adapter it can be
/// checked against other Battle originals before formal handoff. On Game receipt
/// its original key and immutable payload must commit together. It is not an ACK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReceiptPayload {
    frozen: FrozenRun,
    terminal: Terminal,
}

pub(crate) fn verify_terminal(
    frozen: &FrozenRun,
    original: Original<Terminal>,
) -> Result<ReceiptPayload, EvidenceError> {
    frozen.check_binding(original.binding)?;
    let terminal = original.fact;
    match &terminal.outcome {
        Outcome::Victory(victory) => {
            if victory.lock_frame == 0 || victory.lock_frame != terminal.decision_frame {
                return Err(EvidenceError::WrongFrameOrder);
            }
            if !victory.seats.iter().map(|seat| seat.identity)
                .eq(frozen.seats.iter().map(|seat| seat.identity))
            {
                return Err(EvidenceError::WrongOriginalSeats);
            }
        }
        Outcome::Failure if terminal.decision_frame == 0 => {
            return Err(EvidenceError::WrongFrameOrder);
        }
        Outcome::Failure | Outcome::Aborted => {}
    }
    Ok(ReceiptPayload { frozen: frozen.clone(), terminal })
}

/// Deliberately not mainline::PersonalClear. Only a committed effective clear
/// made from this original-seat candidate can feed mainline or phase-one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClearCandidate {
    binding: RunBinding,
    seat: SeatIdentity,
    lock_frame: u64,
}

impl ClearCandidate {
    pub(crate) fn parts(&self) -> (RunBinding, SeatIdentity, u64) {
        (self.binding, self.seat, self.lock_frame)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiptComparison {
    DifferentKey,
    SameContent,
    Conflict,
}

impl ReceiptPayload {
    pub(crate) fn key(&self) -> OriginalRunKey {
        self.frozen.binding.key
    }

    pub(crate) fn frozen(&self) -> &FrozenRun {
        &self.frozen
    }

    pub(crate) fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    pub(crate) fn clear_candidate(&self, character: CharacterId) -> Option<ClearCandidate> {
        let Outcome::Victory(evidence) = &self.terminal.outcome else { return None };
        let seat = evidence.seats.iter().find(|s| s.identity.character == character)?;
        seat.present_at_lock.then_some(ClearCandidate {
            binding: self.frozen.binding,
            seat: seat.identity,
            lock_frame: evidence.lock_frame,
        })
    }

    /// Input must be the actual result of the adapter's original-key lookup.
    /// Same content is not proof of commit/durability. Missing or unknown reads
    /// cannot take this branch or mint a new key.
    pub(crate) fn compare(&self, existing: &Self) -> ReceiptComparison {
        if self.key() != existing.key() {
            ReceiptComparison::DifferentKey
        } else if self == existing {
            ReceiptComparison::SameContent
        } else {
            ReceiptComparison::Conflict
        }
    }
}

/// Reference supplied by an adapter after verifying authoritative evidence for
/// this original seat: all reachable economic paths and all in-flight pickups
/// are resolved, leaving explicit final zero. No config flag or silence adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinalLedgerEntry {
    AuthorizedZero { authority_record: NonZeroU64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeatSeal {
    pub seat: SeatIdentity,
    pub frame: u64,
    pub final_entry: FinalLedgerEntry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedSeal(Original<SeatSeal>);

impl VerifiedSeal {
    pub(crate) fn original(&self) -> &Original<SeatSeal> {
        &self.0
    }
}

pub(crate) fn verify_seal(
    receipt: &ReceiptPayload,
    seal: Original<SeatSeal>,
) -> Result<VerifiedSeal, EvidenceError> {
    check_seal(receipt, &seal)?;
    Ok(VerifiedSeal(seal))
}

fn check_seal(receipt: &ReceiptPayload, seal: &Original<SeatSeal>) -> Result<(), EvidenceError> {
    receipt.frozen.check_binding(seal.binding)?;
    if !receipt.frozen.seats.iter().any(|seat| seat.identity == seal.fact.seat) {
        return Err(EvidenceError::WrongOriginalSeats);
    }
    if seal.fact.frame < receipt.terminal.decision_frame {
        return Err(EvidenceError::WrongFrameOrder);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FixedShareReview {
    NotEligible,
    PendingPersonalSeal,
    PendingAssetChecks,
}

impl ReceiptPayload {
    pub(crate) fn fixed_share_review(
        &self,
        character: CharacterId,
        seal: Option<&VerifiedSeal>,
    ) -> Result<FixedShareReview, EvidenceError> {
        if let Some(seal) = seal {
            check_seal(self, &seal.0)?;
            if seal.0.fact.seat.character != character {
                return Err(EvidenceError::WrongOriginalSeats);
            }
        }
        Ok(match (self.clear_candidate(character), seal) {
            (None, _) => FixedShareReview::NotEligible,
            (Some(_), None) => FixedShareReview::PendingPersonalSeal,
            (Some(_), Some(_)) => FixedShareReview::PendingAssetChecks,
        })
    }
}

/// Explicit Battle group wrap-up after all original-seat economy work. The
/// reference is an original fact key, not the durable closing proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupWrapUp {
    pub frame: u64,
    pub authority_record: NonZeroU64,
}

/// Internal payload for the narrow close adapter, never exposed to Game's
/// occupancy identity. The adapter must recheck the committed originals and
/// outbox, then atomically fence the old generation and record a limited proof.
/// The pure layer neither closes that gate nor issues the limited proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClosePayload {
    receipt: ReceiptPayload,
    seals: Vec<VerifiedSeal>,
    wrap_up: Original<GroupWrapUp>,
}

impl ClosePayload {
    pub(crate) fn parts(&self) -> (&ReceiptPayload, &[VerifiedSeal], &Original<GroupWrapUp>) {
        (&self.receipt, &self.seals, &self.wrap_up)
    }
}

pub(crate) fn prepare_close(
    receipt: &ReceiptPayload,
    seals: &[VerifiedSeal],
    wrap_up: Original<GroupWrapUp>,
) -> Result<ClosePayload, EvidenceError> {
    // Terminal, seal and wrap-up may share a frame. These checks do not replace
    // the adapter's transactional ordering check against immutable originals.
    receipt.frozen.check_binding(wrap_up.binding)?;
    if wrap_up.fact.frame < receipt.terminal.decision_frame {
        return Err(EvidenceError::WrongFrameOrder);
    }
    let mut slots = HashSet::new();
    for seal in seals {
        check_seal(receipt, &seal.0)?;
        if !slots.insert(seal.0.fact.seat.slot) {
            return Err(EvidenceError::DuplicateSeal);
        }
        if seal.0.fact.frame > wrap_up.fact.frame {
            return Err(EvidenceError::WrongFrameOrder);
        }
    }
    if seals.len() != receipt.frozen.seats.len() {
        return Err(EvidenceError::MissingSeal);
    }
    let mut seals = seals.to_vec();
    seals.sort_unstable_by_key(|seal| seal.0.fact.seat.slot);
    Ok(ClosePayload { receipt: receipt.clone(), seals, wrap_up })
}

#[cfg(test)]
mod tests;
