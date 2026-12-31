//! Pure structural fixtures. None implements a persistence or authority port.
use std::path::Path;

use backend_framework::{server_source::ServerSource, service_id::SERVICE_ID_BATTLE};
use prost::Message;
use protocol::{battle_internal as pb, types::BattlePlayerSpec};
use pb::phase_one_terminal::Outcome;

use super::*;
use crate::app::party::phase_one_admission::{
    AdmissionReadback, CommittedClearReadback, OccupancyReadback, OpeningRequest, RuntimeInputs,
};
use crate::domain::phase_one_evidence::{
    EvidenceError, LimitedClosure, PendingSettlement, PriorRelease, ReconcileError, ReleaseAction,
    ReleaseVersion, SeatIdentity, VerifiedPersonalProgress,
};
use crate::tables::{CopyId, CopyTarget, Difficulty, GameTables};

fn id(n: u64) -> NonZeroU64 { NonZeroU64::new(n).unwrap() }

fn tables() -> GameTables {
    GameTables::load(&Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../AxmolFighter-Config/table")).unwrap()
}

fn target(copy: i32) -> CopyTarget {
    CopyTarget { copy: CopyId(copy), difficulty: Difficulty::Normal }
}

fn request(second: bool) -> OpeningRequest {
    let seat = SeatIdentity { character: CharacterId(71), player_id: 7, slot: 0 };
    let (copy_id, room_id) = if second { (102, 2010201) } else { (101, 2010101) };
    OpeningRequest {
        create: BattleCreateReq {
            battle_id: if second { 8 } else { 9 }, party_dungeon_id: if second { 18 } else { 19 },
            mode: pb::BattleMode::PartyDungeon as i32, copy_id, room_id, random_seed: u64::MAX,
            players: vec![BattlePlayerSpec {
                player_id: seat.player_id, character_id: seat.character.0, slot: 0, camp: 2,
                session_id: 11, current_weapon_id: Some(0), ..Default::default()
            }], ..Default::default()
        },
        target: target(copy_id), source: ServerSource::new(SERVICE_ID_BATTLE, 3), seat,
        required_clear: second.then(|| target(101)),
        observed_inputs: RuntimeInputs {
            release: ReleaseVersion { version: id(17), fingerprint: [7; 32] }, digest: [6; 32],
        },
    }
}

fn proposal(request: &OpeningRequest) -> AdmissionReadback {
    let character = request.seat.character;
    let release = request.observed_inputs.release;
    let original = OriginalRunKey { battle_id: 9, party_dungeon_id: 19 };
    let history = if request.required_clear.is_some() {
        AdmissionHistory::AfterRelease(PriorRelease {
            run: original, character, release, occupancy_generation: id(9),
            close_record: id(91), release_record: id(92),
        })
    } else {
        AdmissionHistory::FirstAdmission { record: id(41) }
    };
    let n = u64::from(request.key().battle_id);
    AdmissionReadback {
        opening: request.clone(), confirmed_inputs: request.observed_inputs,
        admission_record: id(n + 100), run_generation: id(n + 200), history: Some(history),
        occupancy: Some(OccupancyReadback { original: request.key(), character, generation: id(n) }),
        clear: request.required_clear.map(|target| CommittedClearReadback {
            character, target, release, original, commit_record: id(72),
        }),
    }
}

#[test]
fn sql_visibility_cannot_resolve_uncertain_or_conflicting_records() {
    assert_eq!(reconcile(Finding::ConfirmedAbsent, None).unwrap(), Staging::Written);
    assert!(reconcile(Finding::ConfirmedAbsent, Some(9)).is_err());
    let original = Finding::DurableOriginal(id(9));
    assert!(reconcile(original, None).is_err());
    assert!(reconcile(original, Some(10)).is_err());
    assert_eq!(reconcile(original, Some(9)).unwrap(), Staging::Unchanged);
    assert!(sql_id(id(u64::MAX)).is_err());
    assert!(sql_key(OriginalRunKey { battle_id: 0, party_dungeon_id: 19 }).is_err());
}

#[test]
fn admission_cannot_omit_the_rule_dependency_or_borrow_another_character() {
    let tables = tables();
    let rules = tables.phase_one_pve();
    let mut second = request(true);
    assert!(admission::checked_opening(rules, &second, proposal(&second)).is_ok());
    let mut foreign = proposal(&second);
    foreign.clear.as_mut().unwrap().character = CharacterId(72);
    assert!(admission::checked_opening(rules, &second, foreign).is_err());
    let mut wrong = proposal(&second);
    wrong.clear.as_mut().unwrap().target.difficulty = Difficulty::Hard;
    assert!(admission::checked_opening(rules, &second, wrong).is_err());
    let mut no_prior = proposal(&second);
    no_prior.history = Some(AdmissionHistory::FirstAdmission { record: id(1) });
    assert!(admission::checked_opening(rules, &second, no_prior).is_err());
    second.required_clear = None;
    assert!(admission::checked_opening(rules, &second, proposal(&second)).is_err());
    let mut first = request(false);
    first.create.room_id = 2010201;
    assert!(admission::checked_opening(rules, &first, proposal(&first)).is_err());
}

#[test]
fn restart_recovers_only_the_exact_occupied_opening_and_current_publication() {
    let tables = tables();
    let rules = tables.phase_one_pve();
    for second in [false, true] {
        let original = request(second);
        let release = original.observed_inputs.release;
        let owner = original.seat;
        let readback = proposal(&original);
        let clear = readback.clear;
        let (first_record, previous_release) = history_ids(readback.history.unwrap()).unwrap();
        let opening = admission::checked_opening(rules, &original, readback).unwrap();
        let (reference, seat) = opening.parts().unwrap();
        let mut row = StoredOpening {
            admission_record: sql_id(reference.admission_record).unwrap(),
            player_id: owner.player_id, character_id: owner.character.0,
            occupancy_generation: sql_id(seat.occupancy_generation).unwrap(),
            release_version: sql_id(release.version).unwrap(), release_fingerprint: release.fingerprint.to_vec(),
            opening: wire::encode_opening(&opening.frozen, &opening.create).unwrap(),
            first_record, previous_release,
            clear_battle_id: clear.map(|c| i64::from(c.original.battle_id)),
            clear_party_dungeon_id: clear.map(|c| i64::try_from(c.original.party_dungeon_id).unwrap()),
            clear_commit_record: clear.map(|c| sql_id(c.commit_record).unwrap()),
        };
        // No in-memory request, current route, seed allocator or party lookup
        // enters reconstruction. This fixture tests structure, not authority.
        let recover = |stored: &StoredOpening| admission::recovery_candidate(
            stored, owner.player_id, owner.character, release, rules);
        let recovered = recover(&row).unwrap();
        assert_eq!(recovered, original);
        let compare = |stored: &StoredOpening, proof: AdmissionReadback| -> Result<()> {
            let clear = proof.clear;
            let verified = admission::checked_opening(rules, &recover(stored)?, proof)?;
            admission::verify_original(stored, &verified, clear)
        };
        compare(&row, proposal(&original)).unwrap();
        for current in [ReleaseVersion { version: id(18), ..release },
                        ReleaseVersion { fingerprint: [8; 32], ..release }] {
            assert!(admission::recovery_candidate(&row, owner.player_id, owner.character, current, rules).is_err());
        }
        assert!(admission::recovery_candidate(&row, 8, owner.character, release, rules).is_err());
        assert!(admission::recovery_candidate(&row, owner.player_id, CharacterId(72), release, rules).is_err());
        let mut changed = proposal(&original);
        changed.opening.source = ServerSource::new(SERVICE_ID_BATTLE, 4);
        assert!(compare(&row, changed).is_err());
        let mut changed = proposal(&original);
        changed.opening.create.players[0].session_id += 1;
        assert!(compare(&row, changed).is_err());
        let mut changed = proposal(&original);
        changed.opening.create.random_seed -= 1;
        assert!(compare(&row, changed).is_err());
        let mut changed = proposal(&original);
        changed.occupancy.as_mut().unwrap().generation = id(99);
        assert!(compare(&row, changed).is_err());
        let mut changed = proposal(&original);
        changed.run_generation = id(300);
        assert!(compare(&row, changed).is_err());
        if second {
            let mut changed = proposal(&original);
            changed.clear.as_mut().unwrap().commit_record = id(73);
            assert!(compare(&row, changed).is_err());
        }
        row.occupancy_generation += 1;
        assert!(recover(&row).is_err());
        row.occupancy_generation -= 1;
        let mut raw = pb::PhaseOneOpening::decode(row.opening.as_slice()).unwrap();
        raw.run.as_mut().unwrap().seed = Some(23);
        row.opening = raw.encode_to_vec();
        assert!(recover(&row).is_err());
        raw.create.as_mut().unwrap().random_seed = 23;
        row.opening = raw.encode_to_vec();
        assert!(compare(&row, proposal(&original)).is_err());
        row.opening.extend([0x78, 0x01]);
        assert!(recover(&row).is_err());
    }
}

#[test]
fn delayed_release_is_read_only_even_after_next_occupancy() {
    let tables = tables();
    let open = |r: OpeningRequest| admission::checked_opening(tables.phase_one_pve(), &r, proposal(&r)).unwrap();
    let first = open(request(false));
    let second = open(request(true));
    let (admission, seat) = first.parts().unwrap();
    let proof = LimitedClosure { admission, seat, close_record: id(91) };
    let current = second.frozen.release_match(seat.identity.character);
    let AdmissionHistory::AfterRelease(prior) = second.frozen.opening().unwrap().history else { panic!() };
    assert!(proof.release_action(None, current).is_err());
    assert_eq!(proof.release_action(Some(prior), current), Ok(ReleaseAction::ReadOnly(prior)));
    assert!(proof.release_action(Some(PriorRelease { close_record: id(90), ..prior }), None).is_err());
}

#[test]
fn terminal_delivery_is_complete_without_seal_and_never_promotes_an_ineligible_seat() {
    let tables = tables();
    let request = request(false);
    let opening = admission::checked_opening(tables.phase_one_pve(), &request, proposal(&request)).unwrap();
    let bytes = wire::encode_opening(&opening.frozen, &opening.create).unwrap();
    let run = pb::PhaseOneOpening::decode(bytes.as_slice()).unwrap().run;
    let key = ItemKey { run: request.key(), generation: opening.frozen.binding().run_generation,
        fact: Fact::Terminal, original_record: id(501) };
    let mut delivery = Delivery { opening, key, payload: vec![] };
    let mut envelope = pb::PhaseOneOriginals { run, ..Default::default() };
    delivery.payload = envelope.encode_to_vec();
    assert!(delivery.checked(key).is_err());
    let victory = |present_at_lock| Outcome::Victory(pb::PhaseOneVictory {
        lock_frame: Some(3), seats: vec![pb::PhaseOneVictorySeat {
            player_id: Some(7), character_id: Some(71), slot: Some(0), present_at_lock,
        }],
    });
    for (outcome, eligible) in [
        (Outcome::Failure(Default::default()), false), (Outcome::Aborted(Default::default()), false),
        (victory(Some(false)), false), (victory(Some(true)), true),
    ] {
        envelope.terminal = Some(pb::PhaseOneTerminal { decision_frame: Some(3), outcome: Some(outcome) });
        delivery.payload = envelope.encode_to_vec();
        let inbox::Checked::Terminal(decision) = delivery.checked(key).unwrap() else { panic!() };
        let receipt = decision.fact.verify(&delivery.opening.frozen).unwrap();
        assert_eq!(receipt.clear_candidate(request.seat.character).is_some(), eligible);
        assert!(receipt.clear_candidate(CharacterId(72)).is_none());
    }
    assert!(delivery.checked(ItemKey { run: OriginalRunKey { battle_id: 8, party_dungeon_id: 18 }, ..key }).is_err());
    envelope.terminal.as_mut().unwrap().outcome = Some(victory(None));
    delivery.payload = envelope.encode_to_vec();
    assert!(delivery.checked(key).is_err());
    envelope.terminal.as_mut().unwrap().outcome = Some(victory(Some(true)));
    envelope.run.as_mut().unwrap().occupancy_generation = Some(10);
    delivery.payload = envelope.encode_to_vec();
    assert!(delivery.checked(key).is_err());
}

#[test]
fn independent_projections_reject_mixed_private_or_misbound_content() {
    let tables = tables();
    let r = request(false);
    let opening = admission::checked_opening(tables.phase_one_pve(), &r, proposal(&r)).unwrap();
    let bytes = wire::encode_opening(&opening.frozen, &opening.create).unwrap();
    let run = pb::PhaseOneOpening::decode(bytes.as_slice()).unwrap().run;
    let mut body = pb::PhaseOneOriginals { run, ..Default::default() };
    let key = ItemKey { run: r.key(), generation: opening.frozen.binding().run_generation,
        fact: Fact::Seal, original_record: id(u64::MAX) };
    let mut delivery = Delivery { key, opening, payload: vec![] };
    body.seal = Some(pb::PhaseOneSeatSeal {
        frame: Some(3), final_entry: Some(0), authority_record: Some(u64::MAX),
    });
    delivery.payload = body.encode_to_vec();
    // Structural validation only: the transaction still requires prove_zero.
    assert!(matches!(delivery.checked(key), Ok(inbox::Checked::Seal(_))));
    delivery.key.original_record = id(10);
    assert!(delivery.checked(delivery.key).is_err());
    delivery.key = key;
    delivery.payload.extend([0x78, 0x01]); // unknown field, not the original projection
    assert!(delivery.checked(key).is_err());
    body.terminal = Some(pb::PhaseOneTerminal {
        decision_frame: Some(3), outcome: Some(Outcome::Failure(Default::default())),
    });
    delivery.payload = body.encode_to_vec();
    assert!(delivery.checked(key).is_err());
    delivery.key.fact = Fact::Terminal;
    assert!(delivery.checked(delivery.key).is_err());
    body.terminal = None;
    body.wrap_up = Some(pb::PhaseOneGroupWrapUp { frame: Some(4), authority_record: Some(63) });
    delivery.key.fact = Fact::Wrap;
    delivery.key.original_record = id(63);
    delivery.payload = body.encode_to_vec();
    assert!(delivery.checked(delivery.key).is_err());
    body.seal = None;
    delivery.payload = body.encode_to_vec();
    assert!(matches!(delivery.checked(delivery.key), Ok(inbox::Checked::Wrap(_))));
    body.zero = Some(pb::PhaseOneZeroReadback {
        frame: Some(3), authority_record: Some(63), generation_audit_record: Some(1),
        pickup_audit_record: Some(2), rooms: vec![2010101], goods: vec![3],
        verified_local_goods: vec![3], economic_generated: Some(0), economic_in_flight: Some(0),
        final_entry: Some(0),
    });
    delivery.payload = body.encode_to_vec();
    assert!(delivery.checked(delivery.key).is_err());
}

// Offline structural inputs only. No database, authority implementation, real
// Z proof, publication finding or transaction outcome is simulated here.
fn piece(tables: &GameTables, request: &OpeningRequest, fact: Fact, frame: u64, present: bool) -> Delivery {
    let opening = admission::checked_opening(tables.phase_one_pve(), request, proposal(request)).unwrap();
    let bytes = wire::encode_opening(&opening.frozen, &opening.create).unwrap();
    let mut raw = pb::PhaseOneOriginals {
        run: pb::PhaseOneOpening::decode(bytes.as_slice()).unwrap().run, ..Default::default()
    };
    let record = match fact {
        Fact::Terminal => {
            let seat = request.seat;
            raw.terminal = Some(pb::PhaseOneTerminal {
                decision_frame: Some(frame),
                outcome: Some(Outcome::Victory(pb::PhaseOneVictory {
                    lock_frame: Some(frame), seats: vec![pb::PhaseOneVictorySeat {
                        player_id: Some(seat.player_id), character_id: Some(seat.character.0),
                        slot: Some(seat.slot), present_at_lock: Some(present),
                    }],
                })),
            });
            id(71)
        }
        Fact::Seal => {
            raw.seal = Some(pb::PhaseOneSeatSeal {
                frame: Some(frame), authority_record: Some(72), final_entry: Some(0),
            });
            id(72)
        }
        Fact::Wrap => {
            raw.wrap_up = Some(pb::PhaseOneGroupWrapUp { frame: Some(frame), authority_record: Some(73) });
            id(73)
        }
    };
    let key = ItemKey { run: request.key(), generation: opening.frozen.binding().run_generation,
        fact, original_record: record };
    Delivery { key, opening, payload: raw.encode_to_vec() }
}

#[test]
fn published_terminal_and_seal_are_independent_and_order_free() {
    let tables = tables();
    let request = request(false);
    let frame = u64::from(u32::MAX) + 12;
    let fixture = |fact, present, receipt| {
        PublishedItem::fixture(piece(&tables, &request, fact, frame, present), id(receipt)).unwrap()
    };
    let seal = fixture(Fact::Seal, false, 81);
    assert_eq!(VerifiedPersonalProgress::from_published(&seal), Err(ReconcileError::MissingTerminal));
    let terminal = fixture(Fact::Terminal, true, 82);
    inbox::InboxRow::assert_readback_pinned(&terminal);
    let progress = VerifiedPersonalProgress::from_published(&terminal).unwrap().unwrap();
    assert_eq!(progress.parts(), (terminal.opening().frozen.binding(), request.seat, frame));
    assert_eq!((progress.terminal_record(), progress.receipt_record()), (id(71), id(82)));
    let pending = PendingSettlement::from_published(&terminal, &seal).unwrap().unwrap();
    assert_eq!(pending.progress(), &progress);
    assert_eq!(pending.seal_receipt(), id(81));
    assert_eq!(pending.seal().original().fact.frame, frame);
    let wrap = fixture(Fact::Wrap, false, 83);
    assert_eq!(PendingSettlement::from_published(&terminal, &wrap),
        Err(ReconcileError::Evidence(EvidenceError::MissingSeal)));
    let left = fixture(Fact::Terminal, false, 84);
    assert_eq!(VerifiedPersonalProgress::from_published(&left), Ok(None));
    assert_eq!(PendingSettlement::from_published(&left, &seal), Ok(None));
}

#[test]
fn published_parts_cannot_be_spliced_across_openings_frames_or_receipt_keys() {
    let tables = tables();
    let first = request(false);
    let terminal = PublishedItem::fixture(piece(&tables, &first, Fact::Terminal, 7, true), id(80)).unwrap();
    let seal = |request: &OpeningRequest, frame, receipt| {
        PublishedItem::fixture(piece(&tables, request, Fact::Seal, frame, false), id(receipt)).unwrap()
    };
    for frame in [6, 8] {
        assert_eq!(PendingSettlement::from_published(&terminal, &seal(&first, frame, 81)),
            Err(ReconcileError::Evidence(EvidenceError::WrongFrameOrder)));
    }
    let mut changed = request(false);
    changed.create.random_seed -= 1;
    for wrong in [seal(&first, 7, 80), seal(&changed, 7, 81), seal(&request(true), 7, 81)] {
        assert_eq!(PendingSettlement::from_published(&terminal, &wrong), Err(ReconcileError::Conflict));
    }
    let mut malformed = piece(&tables, &first, Fact::Seal, 7, false);
    malformed.opening.create.random_seed -= 1;
    assert!(malformed.checked(malformed.key).is_err());
    let mut wrong_generation = terminal.key();
    wrong_generation.generation = id(1);
    assert!(piece(&tables, &first, Fact::Terminal, 7, true).checked(wrong_generation).is_err());
}
