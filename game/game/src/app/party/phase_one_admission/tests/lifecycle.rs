//! Scripted test-only port responses. No persistence, credentials or live ACKs.
use std::sync::Mutex;

use super::*;
use crate::domain::phase_one_evidence::{
    AdmissionRef, AuditedSeal, BattleDecision, BattleSeal, BattleWrapUp, ClosePayload,
    FinalLedgerEntry, GroupWrapUp, HandoffPort, LimitedClosure, Observation, Outcome,
    Received, ReleaseAction, ReleaseMatch, ReleasePort, Retained, Terminal, TestEvidenceAdapter,
    VictoryEvidence, VictorySeat, ZeroReadback,
};

const LOCK: u64 = u32::MAX as u64 + 1;

struct Script {
    frozen: FrozenRun,
    terminal: Retained<BattleDecision>,
    seal: Retained<AuditedSeal>,
    wrap: Retained<BattleWrapUp>,
    current: Mutex<Option<ReleaseMatch>>,
    released: Mutex<Option<PriorRelease>>,
    delivery_error: Option<ReconcileError>,
    close_error: Option<ReconcileError>,
}

impl TestEvidenceAdapter for Script {}

#[async_trait::async_trait]
impl IsolatedAdmissionAuthority for Script {
    async fn authorize_and_read_back(
        &self, request: &OpeningRequest,
    ) -> Result<AdmissionReadback, AuthorityDenial> {
        let frozen = self.frozen.opening().unwrap();
        let binding = self.frozen.binding();
        let seat = self.frozen.seats()[0];
        if self.current.lock().unwrap().as_ref().is_none_or(|owner| {
            owner.binding.key != request.key() || owner.seat.identity != request.seat
        }) {
            return Err(AuthorityDenial::Occupied);
        }
        if request.required_clear.is_some() {
            return Err(AuthorityDenial::MissingClear);
        }
        if request.create.random_seed != frozen.seed.get()
            || request.create.players[0].encode_to_vec() != frozen.player_spec_bytes()
        {
            return Err(AuthorityDenial::Conflict);
        }
        Ok(AdmissionReadback {
            opening: request.clone(),
            confirmed_inputs: RuntimeInputs { release: binding.release, digest: frozen.inputs_digest },
            admission_record: frozen.admission_record,
            run_generation: binding.run_generation,
            occupancy: Some(OccupancyReadback {
                original: binding.key, character: seat.identity.character,
                generation: seat.occupancy_generation,
            }),
            history: Some(frozen.history), clear: None,
        })
    }
}

#[async_trait::async_trait]
impl OriginalPort for Script {
    async fn admission(&self, key: OriginalRunKey) -> Result<FrozenRun, ReconcileError> {
        assert_eq!(key, self.frozen.binding().key);
        Ok(self.frozen.clone())
    }

    async fn terminal(&self, key: OriginalRunKey) -> Result<Retained<BattleDecision>, ReconcileError> {
        assert_eq!(key, self.frozen.binding().key);
        Ok(self.terminal.clone())
    }

    async fn seal(&self, key: OriginalRunKey, character: CharacterId)
        -> Result<Retained<AuditedSeal>, ReconcileError>
    {
        assert_eq!(key, self.frozen.binding().key);
        assert_eq!(character, self.frozen.seats()[0].identity.character);
        Ok(self.seal.clone())
    }

    async fn wrap_up(&self, key: OriginalRunKey) -> Result<Retained<BattleWrapUp>, ReconcileError> {
        assert_eq!(key, self.frozen.binding().key);
        Ok(self.wrap.clone())
    }

    async fn close_or_read(
        &self, originals: &ClosePayload, terminal_record: NonZeroU64,
    ) -> Result<LimitedClosure, ReconcileError> {
        if let Some(reason) = self.close_error {
            return Err(reason);
        }
        let (receipt, seals, wrap) = originals.parts();
        assert_eq!(terminal_record, self.terminal.record);
        assert_eq!(receipt.terminal(), &self.terminal.fact.terminal);
        assert_eq!(seals.len(), 1);
        assert_eq!(seals[0].original().fact.seat, self.seal.fact.seal.seat.identity);
        assert_eq!(wrap.fact, self.wrap.fact.group);
        Ok(LimitedClosure {
            admission: self.terminal.admission,
            seat: self.frozen.seats()[0],
            close_record: nz(500),
        })
    }
}

#[async_trait::async_trait]
impl ReleasePort for Script {
    async fn release_or_read(&self, proof: LimitedClosure) -> Result<PriorRelease, ReconcileError> {
        let mut prior = self.released.lock().unwrap();
        let mut owner = self.current.lock().unwrap();
        match proof.release_action(*prior, *owner)? {
            ReleaseAction::ReadOnly(release) => Ok(release),
            ReleaseAction::CompareAndRemove(expected) => {
                assert_eq!(owner.take(), Some(expected));
                let released = PriorRelease {
                    run: expected.binding.key,
                    character: expected.seat.identity.character,
                    release: expected.binding.release,
                    occupancy_generation: expected.seat.occupancy_generation,
                    close_record: proof.close_record,
                    release_record: nz(501),
                };
                *prior = Some(released);
                Ok(released)
            }
        }
    }
}

#[async_trait::async_trait]
impl HandoffPort for Script {
    async fn received_terminal(&self, key: OriginalRunKey) -> Result<Received<BattleDecision>, ReconcileError> {
        if let Some(reason) = self.delivery_error {
            return Err(reason);
        }
        Ok(Received { original: self.terminal(key).await?, receipt_record: nz(601) })
    }

    async fn received_seal(&self, key: OriginalRunKey, character: CharacterId)
        -> Result<Received<BattleSeal>, ReconcileError>
    {
        if let Some(reason) = self.delivery_error {
            return Err(reason);
        }
        let seal = self.seal(key, character).await?;
        Ok(Received {
            original: Retained { admission: seal.admission, record: seal.record, fact: seal.fact.seal },
            receipt_record: nz(602),
        })
    }
}

fn script(opening: &IsolatedOpening) -> Script {
    let frozen = opening.frozen.clone();
    let initial = frozen.opening().unwrap();
    let admission = AdmissionRef {
        binding: frozen.binding(), admission_record: initial.admission_record,
        inputs_digest: initial.inputs_digest,
    };
    let seat = frozen.seats()[0];
    let terminal = Terminal {
        decision_frame: LOCK,
        outcome: Outcome::Victory(VictoryEvidence {
            lock_frame: LOCK,
            seats: vec![VictorySeat { identity: seat.identity, present_at_lock: true }],
        }),
    };
    let decision = BattleDecision { run: frozen.clone(), terminal };
    let seal = BattleSeal {
        binding: frozen.binding(), seat, frame: LOCK, final_entry: 0, authority_record: nz(402),
    };
    let zero = ZeroReadback {
        decision: decision.clone(), frame: seal.frame, rooms: [initial.room.0].into(),
        goods: [15].into(), verified_local_goods: [15].into(),
        generation_audit_record: nz(801), pickup_audit_record: nz(802),
        authority_record: seal.authority_record, economic_generated: Some(0),
        economic_in_flight: Some(0), final_entry: Some(0),
    };
    Script {
        current: Mutex::new(frozen.release_match(seat.identity.character)),
        released: Mutex::new(None),
        terminal: Retained { admission, record: nz(401), fact: decision },
        seal: Retained { admission, record: nz(402), fact: AuditedSeal { seal, zero } },
        wrap: Retained { admission, record: nz(403), fact: BattleWrapUp {
            seal, group: GroupWrapUp { frame: LOCK + 2, authority_record: nz(403) },
        } },
        frozen, delivery_error: None, close_error: None,
    }
}

fn first(tables: &GameTables) -> IsolatedOpening {
    let fixture = Fixture::new(101, 2010101);
    let request = prepare(tables, &fixture.pending()).unwrap().unwrap();
    let result = readback(&request);
    verify_readback(tables.phase_one_pve(), request, result).unwrap()
}

#[tokio::test]
async fn pre_create_handoff_rechecks_ownership_and_only_resumes_the_frozen_projection() {
    let tables = tables();
    let fixture = Fixture::new(101, 2010101);
    let request = prepare(&tables, &fixture.pending()).unwrap().unwrap();
    let port = script(&first(&tables));
    let ownership = std::cell::Cell::new(true);
    let result = request_isolated(tables.phase_one_pve(), request.clone(), Some(&port), || {
        ownership.replace(false)
    }).await;
    assert!(matches!(result, AdmissionDecision::Denied(AdmissionDenial::LocalOwnershipChanged)));
    let result = request_isolated(tables.phase_one_pve(), request, Some(&port), || true).await;
    let AdmissionDecision::Isolated(opening) = result else { panic!("expected isolated opening") };
    let (mut run, create) = opening.into_run(&port).await.unwrap();
    assert_eq!(create, fixture.create);
    run.read_terminal(&port).await.unwrap();
    assert_eq!(run.personal_progress(), Err(ReconcileError::MissingHandoff));
    run.receive_terminal(&port).await.unwrap();
    assert_eq!(run.personal_progress().unwrap().unwrap().parts().1.character, CharacterId(71));
}

#[tokio::test]
async fn isolated_opening_rechecks_the_actual_create_and_admission_record() {
    let opening = first(&tables());
    let mut port = script(&opening);
    let mut create = opening.create.clone();
    create.random_seed -= 1;
    assert_eq!(IsolatedRun::resume(&opening.frozen, &create, &port).await.unwrap_err(),
        ReconcileError::Evidence(EvidenceError::WrongOpening));
    let (mut run, _) = opening.into_run(&port).await.unwrap();
    port.terminal.admission.inputs_digest = [99; 32];
    assert_eq!(run.read_terminal(&port).await, Err(ReconcileError::Evidence(EvidenceError::WrongOpening)));
    port.terminal.admission = run.admission();
    port.terminal.admission.binding.run_generation = nz(30);
    assert_eq!(run.read_terminal(&port).await, Err(ReconcileError::Evidence(EvidenceError::WrongGeneration)));
    assert_eq!(run.personal_progress(), Err(ReconcileError::MissingHandoff));
}

#[tokio::test]
async fn receipt_before_seal_gives_progress_only_and_retries_never_replace_originals() {
    let opening = first(&tables());
    let mut port = script(&opening);
    let (mut run, _) = opening.into_run(&port).await.unwrap();
    assert_eq!(run.read_seal(&port).await, Err(ReconcileError::MissingTerminal));
    assert_eq!(run.read_terminal(&port).await, Ok(Observation::FirstRead));
    assert_eq!(run.read_terminal(&port).await, Ok(Observation::SameOriginal));
    assert_eq!(run.personal_progress(), Err(ReconcileError::MissingHandoff));
    assert_eq!(run.receive_terminal(&port).await, Ok(Observation::FirstRead));
    let progress = run.personal_progress().unwrap().unwrap();
    assert_eq!(progress.parts(), (port.frozen.binding(), port.frozen.seats()[0].identity, LOCK));
    assert_eq!(progress.terminal_record(), nz(401));
    assert_eq!(progress.receipt_record(), nz(601));
    assert_eq!(run.pending_settlement(), Err(ReconcileError::Evidence(EvidenceError::MissingSeal)));
    assert_eq!(run.close(&port).await, Err(ReconcileError::Evidence(EvidenceError::MissingSeal)));
    assert_eq!(run.release(&port).await, Err(ReconcileError::MissingClosure));
    assert_eq!(run.read_seal(&port).await, Ok(Observation::FirstRead));
    assert_eq!(run.read_seal(&port).await, Ok(Observation::SameOriginal));
    assert_eq!(run.close(&port).await, Err(ReconcileError::MissingWrapUp));
    assert_eq!(run.pending_settlement(), Err(ReconcileError::Evidence(EvidenceError::MissingSeal)));
    run.receive_seal(&port).await.unwrap();
    let pending = run.pending_settlement().unwrap().unwrap();
    assert_eq!(pending.progress(), &progress);
    assert_eq!(pending.seal_receipt(), nz(602));
    assert_eq!(pending.seal().original().fact.final_entry,
        FinalLedgerEntry::AuthorizedZero { authority_record: nz(402) });
    port.seal.fact.zero.pickup_audit_record = nz(803);
    assert_eq!(run.read_seal(&port).await, Err(ReconcileError::Conflict));
    assert_eq!(run.pending_settlement(), Err(ReconcileError::Conflict));
    assert_eq!(run.close(&port).await, Err(ReconcileError::Conflict));
}

#[tokio::test]
async fn changed_delivery_is_quarantined_and_cannot_replace_terminal() {
    let opening = first(&tables());
    let mut port = script(&opening);
    let (mut run, _) = opening.into_run(&port).await.unwrap();
    run.read_terminal(&port).await.unwrap();
    port.terminal.fact.terminal.outcome = Outcome::Failure;
    assert_eq!(run.receive_terminal(&port).await, Err(ReconcileError::Conflict));
    assert_eq!(run.read_terminal(&port).await, Err(ReconcileError::Conflict));
}

#[tokio::test]
async fn closure_before_handoff_cannot_unlock_second_or_release_a_newer_occupant() {
    let tables = tables();
    let opening = first(&tables);
    let mut port = script(&opening);
    let (mut run, _) = opening.into_run(&port).await.unwrap();
    port.delivery_error = Some(ReconcileError::Unknown);
    run.read_terminal(&port).await.unwrap();
    run.read_seal(&port).await.unwrap();
    run.read_wrap_up(&port).await.unwrap();
    port.close_error = Some(ReconcileError::DependencyUnproven);
    assert_eq!(run.close(&port).await, Err(ReconcileError::DependencyUnproven));
    assert_eq!(run.release(&port).await, Err(ReconcileError::MissingClosure));
    port.close_error = None;
    assert_eq!(run.close(&port).await, Ok(Observation::FirstRead));
    assert_eq!(run.close(&port).await, Ok(Observation::SameOriginal));
    assert_eq!(run.receive_terminal(&port).await, Err(ReconcileError::Unknown));
    assert_eq!(run.personal_progress(), Err(ReconcileError::MissingHandoff));
    let original = port.current.lock().unwrap().unwrap();
    let mut newer = original;
    newer.binding.key.battle_id += 1;
    newer.binding.key.party_dungeon_id += 1;
    newer.seat.occupancy_generation = nz(89);
    *port.current.lock().unwrap() = Some(newer);
    assert_eq!(run.release(&port).await, Err(ReconcileError::WrongOccupancy));
    assert_eq!(*port.current.lock().unwrap(), Some(newer));
    *port.current.lock().unwrap() = Some(original);
    assert_eq!(run.release(&port).await, Ok(Observation::FirstRead));
    let mut fixture = Fixture::new(102, 2010201);
    fixture.create.battle_id = newer.binding.key.battle_id;
    fixture.run.battle_id = fixture.create.battle_id;
    fixture.create.party_dungeon_id = newer.binding.key.party_dungeon_id;
    fixture.run.party_dungeon_id = fixture.create.party_dungeon_id;
    let request = prepare(&tables, &fixture.pending()).unwrap().unwrap();
    let mut reply = readback(&request);
    reply.history = run.prior_release().map(AdmissionHistory::AfterRelease);
    reply.occupancy.as_mut().unwrap().generation = newer.seat.occupancy_generation;
    reply.clear = None;
    assert_eq!(verify_readback(tables.phase_one_pve(), request.clone(), reply).unwrap_err(),
        AdmissionDenial::MissingClear);
    port.delivery_error = None;
    run.receive_seal(&port).await.unwrap();
    assert_eq!(run.pending_settlement(), Err(ReconcileError::MissingHandoff));
    run.receive_terminal(&port).await.unwrap();
    let (binding, seat, _) = run.personal_progress().unwrap().unwrap().parts();
    // Independent hypothetical player commit readback, not minted by the cursor.
    let mut reply = readback(&request);
    reply.history = run.prior_release().map(AdmissionHistory::AfterRelease);
    reply.occupancy.as_mut().unwrap().generation = newer.seat.occupancy_generation;
    reply.clear = Some(CommittedClearReadback {
        character: seat.character, target: binding.target, release: binding.release,
        original: binding.key, commit_record: nz(700),
    });
    let next = verify_readback(tables.phase_one_pve(), request, reply).unwrap();
    let next_owner = next.frozen.release_match(seat.character).unwrap();
    *port.current.lock().unwrap() = Some(next_owner);
    assert_eq!(run.release(&port).await, Ok(Observation::SameOriginal));
    assert_eq!(*port.current.lock().unwrap(), Some(next_owner));
    assert_eq!(run.receive_terminal(&port).await, Ok(Observation::SameOriginal));
    assert_eq!(*port.current.lock().unwrap(), Some(next_owner));
}

#[tokio::test]
async fn zero_eligible_seats_still_requires_explicit_zero_and_group_wrap_in_order() {
    let opening = first(&tables());
    let mut port = script(&opening);
    let Outcome::Victory(victory) = &mut port.terminal.fact.terminal.outcome else { unreachable!() };
    victory.seats[0].present_at_lock = false;
    port.seal.fact.zero.decision = port.terminal.fact.clone();
    let (mut run, _) = opening.into_run(&port).await.unwrap();
    run.read_terminal(&port).await.unwrap();
    run.receive_terminal(&port).await.unwrap();
    assert_eq!(run.personal_progress(), Ok(None));
    assert_eq!(run.pending_settlement(), Ok(None));
    assert_eq!(run.read_wrap_up(&port).await, Err(ReconcileError::Evidence(EvidenceError::MissingSeal)));
    run.read_seal(&port).await.unwrap();
    port.wrap.fact.group.frame = LOCK - 1;
    assert_eq!(run.read_wrap_up(&port).await, Err(ReconcileError::Evidence(EvidenceError::WrongFrameOrder)));
    assert_eq!(run.close(&port).await, Err(ReconcileError::MissingWrapUp));
}

#[tokio::test]
async fn z_requires_positive_evidence_not_absence_or_unchecked_pickups() {
    let opening = first(&tables());
    let mut port = script(&opening);
    let (mut run, _) = opening.into_run(&port).await.unwrap();
    run.read_terminal(&port).await.unwrap();
    let original = port.seal.clone();
    for change in 0..5 {
        port.seal = original.clone();
        let zero = &mut port.seal.fact.zero;
        match change {
            0 => zero.final_entry = None,
            1 => zero.economic_generated = None,
            2 => zero.economic_in_flight = Some(1),
            3 => zero.verified_local_goods.clear(),
            4 => port.seal.fact.seal.final_entry = 1,
            _ => unreachable!(),
        }
        assert_eq!(run.read_seal(&port).await, Err(ReconcileError::MissingZeroProof));
    }
    port.seal = original;
    run.read_seal(&port).await.unwrap();
    port.wrap.fact.seal.seat.occupancy_generation = nz(1);
    assert_eq!(run.read_wrap_up(&port).await, Err(ReconcileError::Conflict));
}
