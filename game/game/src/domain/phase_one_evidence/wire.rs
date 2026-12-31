//! Isolated data codec only. File/transport bytes do not create a trusted
//! OriginalPort, Game receipt, clear, authorization or durable record number.

use std::collections::BTreeSet;

use prost::encoding::{DecodeContext, decode_key, skip_field};
use protocol::battle_internal as pb;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireError {
    Malformed,
    Missing(&'static str),
    Invalid(&'static str),
    Mismatch,
    Evidence(EvidenceError),
    Reconcile(ReconcileError),
}

impl From<EvidenceError> for WireError {
    fn from(error: EvidenceError) -> Self { Self::Evidence(error) }
}

impl From<ReconcileError> for WireError {
    fn from(error: ReconcileError) -> Self { Self::Reconcile(error) }
}

fn required<T>(value: Option<T>, field: &'static str) -> Result<T, WireError> {
    value.ok_or(WireError::Missing(field))
}

fn record(value: Option<u64>, field: &'static str) -> Result<NonZeroU64, WireError> {
    NonZeroU64::new(required(value, field)?).ok_or(WireError::Invalid(field))
}

fn frozen_message(run: &FrozenRun) -> Result<pb::PhaseOneFrozenRun, WireError> {
    use pb::phase_one_frozen_run::History;
    let opening = run.opening().ok_or(EvidenceError::WrongOpening)?;
    let [seat] = run.seats() else { return Err(EvidenceError::WrongOriginalSeats.into()) };
    let binding = run.binding();
    if binding.target.difficulty != Difficulty::Normal {
        return Err(EvidenceError::WrongTarget.into());
    }
    let history = match opening.history {
        AdmissionHistory::FirstAdmission { record } => History::FirstAdmissionRecord(record.get()),
        AdmissionHistory::AfterRelease(prior) => History::PriorRelease(pb::PhaseOnePriorRelease {
            battle_id: Some(prior.run.battle_id),
            party_dungeon_id: Some(prior.run.party_dungeon_id),
            character_id: Some(prior.character.0),
            release_fingerprint: Some(prior.release.fingerprint.to_vec()),
            release_version: Some(prior.release.version.get()),
            occupancy_generation: Some(prior.occupancy_generation.get()),
            close_record: Some(prior.close_record.get()),
            release_record: Some(prior.release_record.get()),
        }),
    };
    Ok(pb::PhaseOneFrozenRun {
        battle_id: Some(binding.key.battle_id),
        party_dungeon_id: Some(binding.key.party_dungeon_id),
        battle_service: Some(binding.battle_source.service_id),
        battle_instance: Some(binding.battle_source.instance_id),
        copy_id: Some(binding.target.copy.0),
        difficulty: Some(pb::PhaseOneDifficulty::Normal as i32),
        release_fingerprint: Some(binding.release.fingerprint.to_vec()),
        release_version: Some(binding.release.version.get()),
        run_generation: Some(binding.run_generation.get()),
        player_id: Some(seat.identity.player_id),
        character_id: Some(seat.identity.character.0),
        slot: Some(seat.identity.slot),
        occupancy_generation: Some(seat.occupancy_generation.get()),
        first_room: Some(opening.room.0),
        seed: Some(opening.seed.get()),
        inputs_digest: Some(opening.inputs_digest.to_vec()),
        admission_record: Some(opening.admission_record.get()),
        player_spec: Some(opening.player_spec_bytes().to_vec()),
        history: Some(history),
    })
}

pub(crate) fn encode_opening(run: &FrozenRun, create: &pb::BattleCreateReq) -> Result<Vec<u8>, WireError> {
    run.check_create(create)?;
    Ok(pb::PhaseOneOpening {
        run: Some(frozen_message(run)?), create: Some(create.clone()), pvp: Some(create.pvp),
    }.encode_to_vec())
}

#[derive(Clone, Copy)]
enum MessageKind<'a> {
    Opening(&'a [u8]), Create(&'a [u8]), Originals, Run, Terminal, Victory, Zero, Singular,
}

/// Check singular fields before prost merges messages or overwrites oneofs.
/// Only Z coverage permits multiple wire segments; opening and victory each
/// require exactly one seat. Field order is not significant outside raw spec.
fn unique_fields(mut bytes: &[u8], message: MessageKind<'_>) -> Result<(), WireError> {
    use MessageKind::*;
    let mut seen = BTreeSet::new();
    while !bytes.is_empty() {
        let (tag, kind) = decode_key(&mut bytes).map_err(|_| WireError::Malformed)?;
        let key = match (message, tag) {
            (Run, 18 | 19) | (Terminal, 2..=4) => 0,
            _ => tag,
        };
        if !matches!((message, tag), (Zero, 2 | 3 | 10)) && !seen.insert(key) {
            return Err(WireError::Malformed);
        }
        let nested = match (message, tag) {
            (Opening(_) | Originals, 1) => Run,
            (Opening(spec), 2) => Create(spec),
            (Originals, 2) => Terminal,
            (Originals, 3) => Zero,
            (Terminal, 2) => Victory,
            (Originals, 4 | 5) | (Run, 19) | (Victory, 2) | (Create(_), 5) => Singular,
            _ => {
                skip_field(kind, tag, &mut bytes, DecodeContext::default()).map_err(|_| WireError::Malformed)?;
                continue;
            }
        };
        let len = prost::decode_length_delimiter(&mut bytes).map_err(|_| WireError::Malformed)?;
        let (body, rest) = bytes.split_at_checked(len).ok_or(WireError::Malformed)?;
        if let Create(spec) = message {
            if spec != body { return Err(WireError::Mismatch); }
        } else {
            unique_fields(body, nested)?;
        }
        bytes = rest;
    }
    Ok(())
}

pub(crate) fn verify_opening(
    expected: &FrozenRun,
    create: &pb::BattleCreateReq,
    bytes: &[u8],
) -> Result<(), WireError> {
    let (initial, _) = expected.check_create(create)?;
    unique_fields(bytes, MessageKind::Opening(initial.player_spec_bytes()))?;
    let wire = pb::PhaseOneOpening::decode(bytes).map_err(|_| WireError::Malformed)?;
    if wire.pvp != Some(false) || wire.create.as_ref() != Some(create)
        || wire.run != Some(frozen_message(expected)?)
    {
        return Err(WireError::Mismatch);
    }
    Ok(())
}

fn terminal(run: &FrozenRun, raw: pb::PhaseOneTerminal) -> Result<BattleDecision, WireError> {
    use pb::phase_one_terminal::Outcome as WireOutcome;
    let decision_frame = required(raw.decision_frame, "decision_frame")?;
    let outcome = match required(raw.outcome, "outcome")? {
        WireOutcome::Failure(_) => Outcome::Failure,
        WireOutcome::Aborted(_) => Outcome::Aborted,
        WireOutcome::Victory(victory) => {
            let [seat] = victory.seats.as_slice() else { return Err(EvidenceError::WrongOriginalSeats.into()) };
            let identity = SeatIdentity {
                player_id: required(seat.player_id, "player_id")?,
                character: CharacterId(required(seat.character_id, "character_id")?),
                slot: required(seat.slot, "slot")?,
            };
            Outcome::Victory(VictoryEvidence {
                lock_frame: required(victory.lock_frame, "lock_frame")?,
                seats: vec![VictorySeat {
                    identity, present_at_lock: required(seat.present_at_lock, "present_at_lock")?,
                }],
            })
        }
    };
    let decision = BattleDecision { run: run.clone(), terminal: Terminal { decision_frame, outcome } };
    decision.verify(run)?;
    Ok(decision)
}

fn positive_ordered(ids: &[i32]) -> bool {
    ids.first().is_some_and(|first| *first > 0) && ids.windows(2).all(|pair| pair[0] < pair[1])
}

/// Each optional component is preserved separately. No unavailable component
/// can be borrowed from a second delivery, even one claiming the same key.
pub(crate) struct DecodedOriginals {
    decision: Option<BattleDecision>,
    zero: Option<pb::PhaseOneZeroReadback>,
    seal: Option<BattleSeal>,
    wrap: Option<GroupWrapUp>,
}

impl DecodedOriginals {
    /// Negative replay of the exact same delivery with only the audit withheld.
    #[cfg(test)]
    pub(crate) fn without_zero(&self) -> Self {
        Self { decision: self.decision.clone(), zero: None, seal: self.seal, wrap: self.wrap }
    }

    pub(crate) fn decision(&self) -> Option<&BattleDecision> { self.decision.as_ref() }
    pub(crate) fn zero(&self) -> Option<&pb::PhaseOneZeroReadback> { self.zero.as_ref() }
    pub(crate) fn seal(&self) -> Option<BattleSeal> { self.seal }
    pub(crate) fn wrap_up(&self) -> Option<GroupWrapUp> { self.wrap }

    pub(crate) fn audited_seal(&self) -> Result<AuditedSeal, WireError> {
        let decision = required(self.decision.clone(), "terminal")?;
        let seal = required(self.seal, "seal")?;
        let z = required(self.zero.as_ref(), "zero")?;
        let zero = ZeroReadback {
            decision, frame: required(z.frame, "zero.frame")?,
            rooms: z.rooms.iter().copied().collect(),
            goods: z.goods.iter().copied().collect(),
            verified_local_goods: z.verified_local_goods.iter().copied().collect(),
            generation_audit_record: record(z.generation_audit_record, "generation_audit_record")?,
            pickup_audit_record: record(z.pickup_audit_record, "pickup_audit_record")?,
            authority_record: record(z.authority_record, "zero.authority_record")?,
            economic_generated: z.economic_generated, economic_in_flight: z.economic_in_flight,
            final_entry: z.final_entry,
        };
        let audited = AuditedSeal { seal, zero };
        let original = &audited.zero.decision;
        audited.verify(&original.verify(&original.run)?)?;
        Ok(audited)
    }

    pub(crate) fn close_payload(&self) -> Result<ClosePayload, WireError> {
        let audited = self.audited_seal()?;
        let decision = &audited.zero.decision;
        let receipt = decision.verify(&decision.run)?;
        let seal = audited.verify(&receipt)?;
        let group = Original { binding: decision.run.binding(), fact: required(self.wrap, "wrap_up")? };
        Ok(prepare_close(&receipt, &[seal], group)?)
    }
}

pub(crate) fn decode_originals(expected: &FrozenRun, bytes: &[u8]) -> Result<DecodedOriginals, WireError> {
    unique_fields(bytes, MessageKind::Originals)?;
    let raw = pb::PhaseOneOriginals::decode(bytes).map_err(|_| WireError::Malformed)?;
    // Equality against an independently constructed complete projection checks
    // option presence, raw enum integer, entire history, digests and spec bytes.
    if raw.run != Some(frozen_message(expected)?) {
        return Err(WireError::Mismatch);
    }
    let decision = raw.terminal.map(|value| terminal(expected, value)).transpose()?;
    let decision_frame = decision.as_ref().map(|d| d.terminal.decision_frame);
    let [seat] = expected.seats() else { return Err(EvidenceError::WrongOriginalSeats.into()) };
    if let Some(zero) = &raw.zero {
        let frame = required(zero.frame, "zero.frame")?;
        let generation = record(zero.generation_audit_record, "generation_audit_record")?;
        let pickup = record(zero.pickup_audit_record, "pickup_audit_record")?;
        if generation == pickup {
            return Err(ReconcileError::MissingZeroProof.into());
        }
        record(zero.authority_record, "zero.authority_record")?;
        let room = expected.opening().ok_or(EvidenceError::WrongOpening)?.room;
        if !positive_ordered(&zero.rooms) || !zero.rooms.contains(&room.0)
            || !positive_ordered(&zero.goods) || zero.verified_local_goods != zero.goods
        {
            return Err(WireError::Invalid("zero.coverage"));
        }
        if decision_frame.is_some_and(|f| frame != f) {
            return Err(EvidenceError::WrongFrameOrder.into());
        }
    }
    let seal = if let Some(seal) = raw.seal {
        let frame = required(seal.frame, "seal.frame")?;
        let final_entry = required(seal.final_entry, "seal.final_entry")?;
        let authority_record = record(seal.authority_record, "seal.authority_record")?;
        if decision_frame.is_some_and(|f| frame != f) {
            return Err(EvidenceError::WrongFrameOrder.into());
        }
        if final_entry != 0 || raw.zero.as_ref().is_some_and(|z| {
            z.frame != Some(frame) || z.authority_record != Some(authority_record.get())
                || z.final_entry != Some(0) || z.economic_generated != Some(0) || z.economic_in_flight != Some(0)
        }) {
            return Err(ReconcileError::MissingZeroProof.into());
        }
        Some(BattleSeal { binding: expected.binding(), seat: *seat, frame, final_entry, authority_record })
    } else { None };
    let wrap = if let Some(group) = raw.wrap_up {
        let frame = required(group.frame, "wrap_up.frame")?;
        let authority_record = record(group.authority_record, "wrap_up.authority_record")?;
        if [decision_frame, seal.map(|s| s.frame), raw.zero.as_ref().and_then(|z| z.frame)]
            .into_iter().flatten().any(|earlier| earlier > frame)
        {
            return Err(EvidenceError::WrongFrameOrder.into());
        }
        Some(GroupWrapUp { frame, authority_record })
    } else { None };
    Ok(DecodedOriginals { decision, zero: raw.zero, seal, wrap })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_nested_protobuf_merge_before_prost_discards_the_first_value() {
        // Partial messages isolate wire structure from required-field validation.
        for bytes in [
            &[0x12, 4, 0x1a, 0, 0x22, 0][..], // failure and aborted
            &[0x0a, 6, 0x90, 1, 1, 0x9a, 1, 0], // first and prior release
            &[0x12, 8, 0x12, 6, 0x12, 4, 0x20, 0, 0x20, 1], // contradictory eligibility
            &[0x1a, 4, 0x38, 1, 0x38, 0], // economic generation overwritten
            &[0x22, 4, 0x10, 1, 0x10, 0], // final entry overwritten
        ] {
            assert_eq!(unique_fields(bytes, MessageKind::Originals), Err(WireError::Malformed));
        }
        unique_fields(&[0x1a, 4, 0x18, 1, 0x18, 2], MessageKind::Originals).unwrap();
    }
}
