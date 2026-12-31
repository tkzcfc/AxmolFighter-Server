use super::*;
use crate::tables::CopyId;

fn nz(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

fn binding() -> RunBinding {
    RunBinding {
        key: OriginalRunKey { battle_id: 9, party_dungeon_id: 99 },
        battle_source: ServerSource::new(SERVICE_ID_BATTLE, 7),
        target: CopyTarget { copy: CopyId(101), difficulty: Difficulty::Normal },
        release: ReleaseVersion { fingerprint: [42; 32], version: nz(1) },
        run_generation: nz(3),
    }
}

fn seat(slot: i32) -> AdmissionSeat {
    AdmissionSeat {
        identity: SeatIdentity {
            player_id: 21 + i64::from(slot),
            character: CharacterId(71 + i64::from(slot)),
            slot,
        },
        occupancy_generation: nz(8 + slot as u64),
    }
}

fn frozen(binding: RunBinding, count: i32) -> FrozenRun {
    FrozenRun::freeze_configured(binding, (0..count).map(seat).collect(), true).unwrap()
}

// Ensure a narrowing conversion from Battle's uint64_t would be observable.
const LOCK: u64 = u32::MAX as u64 + 3;

fn victory(frozen: &FrozenRun, seats: &[bool]) -> Original<Terminal> {
    assert_eq!(frozen.seats().len(), seats.len());
    Original {
        binding: frozen.binding(),
        fact: Terminal {
            decision_frame: LOCK,
            outcome: Outcome::Victory(VictoryEvidence {
                lock_frame: LOCK,
                seats: frozen.seats().iter().zip(seats).map(|(seat, &present_at_lock)| {
                    VictorySeat { identity: seat.identity, present_at_lock }
                }).collect(),
            }),
        },
    }
}

fn seal_for(binding: RunBinding, slot: i32) -> Original<SeatSeal> {
    Original {
        binding,
        fact: SeatSeal {
            seat: seat(slot).identity,
            frame: LOCK + 1,
            final_entry: FinalLedgerEntry::AuthorizedZero { authority_record: nz(100 + slot as u64) },
        },
    }
}

fn wrap_up(binding: RunBinding, frame: u64) -> Original<GroupWrapUp> {
    Original { binding, fact: GroupWrapUp { frame, authority_record: nz(200) } }
}

#[test]
fn freeze_checks_phase_one_normal_concrete_source_and_unique_original_seats() {
    let mut original = binding();
    assert_eq!(FrozenRun::freeze_configured(original, vec![seat(0)], false),
        Err(EvidenceError::WrongTarget));
    original.target.difficulty = Difficulty::Hard;
    assert_eq!(FrozenRun::freeze_configured(original, vec![seat(0)], true),
        Err(EvidenceError::WrongTarget));
    original = binding();
    original.battle_source = ServerSource::any_instance(SERVICE_ID_BATTLE);
    assert_eq!(FrozenRun::freeze_configured(original, vec![seat(0)], true),
        Err(EvidenceError::WrongSource));
    let mut duplicate_character = seat(1);
    duplicate_character.identity.character = seat(0).identity.character;
    let mut duplicate_player = seat(1);
    duplicate_player.identity.player_id = seat(0).identity.player_id;
    for seats in [vec![], vec![seat(1)], vec![seat(0), seat(0)],
        vec![seat(0), duplicate_character], vec![seat(0), duplicate_player]]
    {
        assert_eq!(FrozenRun::freeze_configured(binding(), seats, true),
            Err(EvidenceError::WrongOriginalSeats));
    }
}

#[test]
fn one_seat_original_is_for_its_own_character_and_explicit_target_only() {
    for copy in [101, 102] {
        let mut binding = binding();
        binding.target.copy = CopyId(copy);
        let frozen = frozen(binding, 1);
        let receipt = verify_terminal(&frozen, victory(&frozen, &[true])).unwrap();
        // Dead but still seated has the same fact as alive and seated: the
        // actual Battle type contains presence, not health or online status.
        assert_eq!(receipt.clear_candidate(CharacterId(71)), Some(ClearCandidate {
            binding, seat: seat(0).identity, lock_frame: LOCK,
        }));
        assert_eq!(receipt.clear_candidate(CharacterId(72)), None);
        assert_eq!(frozen.release_match(CharacterId(71)), Some(ReleaseMatch { binding, seat: seat(0) }));
        assert_eq!(frozen.release_match(CharacterId(72)), None);
    }
}

#[test]
fn rejects_wrong_original_source_run_target_release_and_generation() {
    let expected = binding();
    let frozen = frozen(expected, 1);
    for (binding, error) in [
        (RunBinding { battle_source: ServerSource::new(0, 7), ..expected }, EvidenceError::WrongSource),
        (RunBinding { battle_source: ServerSource::new(SERVICE_ID_BATTLE, 8), ..expected }, EvidenceError::WrongSource),
        (RunBinding { key: OriginalRunKey { battle_id: 9, party_dungeon_id: 100 }, ..expected }, EvidenceError::WrongRun),
        (RunBinding { target: CopyTarget { copy: CopyId(102), ..expected.target }, ..expected }, EvidenceError::WrongTarget),
        (RunBinding { release: ReleaseVersion { version: nz(2), ..expected.release }, ..expected }, EvidenceError::WrongRelease),
        (RunBinding { release: ReleaseVersion { fingerprint: [41; 32], ..expected.release }, ..expected }, EvidenceError::WrongRelease),
        (RunBinding { run_generation: nz(4), ..expected }, EvidenceError::WrongGeneration),
    ] {
        let original = Original { binding, ..victory(&frozen, &[true]) };
        assert_eq!(verify_terminal(&frozen, original), Err(error));
    }
}

#[test]
fn requires_every_original_seat_exactly_once_in_battle_create_order() {
    let frozen = frozen(binding(), 2);
    let original = victory(&frozen, &[true, true]);
    let Outcome::Victory(evidence) = &original.fact.outcome else { unreachable!() };
    let a = evidence.seats[0];
    let b = evidence.seats[1];
    for seats in [
        vec![a], vec![a, a], vec![a, b, b], vec![b, a],
        vec![a, VictorySeat { identity: SeatIdentity { player_id: 23, ..b.identity }, ..b }],
        vec![a, VictorySeat { identity: SeatIdentity { character: CharacterId(73), ..b.identity }, ..b }],
        vec![a, VictorySeat { identity: SeatIdentity { slot: 2, ..b.identity }, ..b }],
    ] {
        let mut original = original.clone();
        original.fact.outcome = Outcome::Victory(VictoryEvidence { seats, ..evidence.clone() });
        assert_eq!(verify_terminal(&frozen, original), Err(EvidenceError::WrongOriginalSeats));
    }
}

#[test]
fn distinguishes_duplicate_original_content_conflict_and_other_run() {
    let frozen = frozen(binding(), 1);
    let original = victory(&frozen, &[true]);
    let receipt = verify_terminal(&frozen, original.clone()).unwrap();
    let duplicate = verify_terminal(&frozen, original).unwrap();
    let conflict = verify_terminal(&frozen, victory(&frozen, &[false])).unwrap();
    assert_eq!(receipt.compare(&duplicate), ReceiptComparison::SameContent);
    assert_eq!(receipt.compare(&conflict), ReceiptComparison::Conflict);
    let mut different = frozen.clone();
    different.binding.key.battle_id += 1;
    let different = verify_terminal(&different, victory(&different, &[true])).unwrap();
    assert_eq!(receipt.compare(&different), ReceiptComparison::DifferentKey);
}

#[test]
fn last_seat_removed_on_lock_frame_preserves_group_victory_without_personal_eligibility() {
    let frozen = frozen(binding(), 1);
    let receipt = verify_terminal(&frozen, victory(&frozen, &[false])).unwrap();
    assert!(matches!(&receipt.terminal().outcome, Outcome::Victory(_)));
    assert_eq!(receipt.clear_candidate(CharacterId(71)), None);
    assert_eq!(receipt.fixed_share_review(CharacterId(71), None), Ok(FixedShareReview::NotEligible));
    assert_eq!(prepare_close(&receipt, &[], wrap_up(binding(), LOCK)), Err(EvidenceError::MissingSeal));
    let mut seal = seal_for(binding(), 0);
    seal.fact.frame = LOCK;
    let seal = verify_seal(&receipt, seal).unwrap();
    assert!(prepare_close(&receipt, &[seal], wrap_up(binding(), LOCK)).is_ok());
}

#[test]
fn non_victory_never_grants_clear_or_fixed_share() {
    let frozen = frozen(binding(), 1);
    for (outcome, decision_frame) in [(Outcome::Failure, LOCK), (Outcome::Aborted, 0)] {
        let terminal = Terminal { outcome, decision_frame };
        let receipt = verify_terminal(&frozen, Original { binding: binding(), fact: terminal }).unwrap();
        let seal = verify_seal(&receipt, seal_for(binding(), 0)).unwrap();
        assert_eq!(receipt.clear_candidate(CharacterId(71)), None);
        assert_eq!(receipt.fixed_share_review(CharacterId(71), Some(&seal)), Ok(FixedShareReview::NotEligible));
    }
}

#[test]
fn missing_personal_seal_does_not_revoke_clear_or_prevent_victory_receipt() {
    let frozen = frozen(binding(), 2);
    let receipt = verify_terminal(&frozen, victory(&frozen, &[true, true])).unwrap();
    let first = CharacterId(71);
    let second = CharacterId(72);
    let first_seal = verify_seal(&receipt, seal_for(binding(), 0)).unwrap();
    assert!(receipt.clear_candidate(first).is_some());
    assert!(receipt.clear_candidate(second).is_some());
    assert_eq!(receipt.fixed_share_review(first, Some(&first_seal)), Ok(FixedShareReview::PendingAssetChecks));
    assert_eq!(receipt.fixed_share_review(second, None), Ok(FixedShareReview::PendingPersonalSeal));
    assert_eq!(receipt.fixed_share_review(second, Some(&first_seal)), Err(EvidenceError::WrongOriginalSeats));
    let wrap = wrap_up(binding(), LOCK + 1);
    assert_eq!(prepare_close(&receipt, &[first_seal.clone()], wrap.clone()), Err(EvidenceError::MissingSeal));
    assert_eq!(prepare_close(&receipt, &[first_seal.clone(), first_seal.clone()], wrap.clone()), Err(EvidenceError::DuplicateSeal));
    let second_seal = verify_seal(&receipt, seal_for(binding(), 1)).unwrap();
    let close = prepare_close(&receipt, &[second_seal.clone(), first_seal.clone()], wrap.clone()).unwrap();
    assert_eq!(close.parts(), (&receipt, &[first_seal, second_seal][..], &wrap));
}

#[test]
fn separates_decision_frame_from_seal_and_group_wrap_up_order() {
    let frozen = frozen(binding(), 1);
    let mut original = victory(&frozen, &[true]);
    original.fact.decision_frame += 1;
    assert_eq!(verify_terminal(&frozen, original), Err(EvidenceError::WrongFrameOrder));
    let receipt = verify_terminal(&frozen, victory(&frozen, &[true])).unwrap();
    let mut seal = seal_for(binding(), 0);
    seal.fact.frame = LOCK - 1;
    assert_eq!(verify_seal(&receipt, seal), Err(EvidenceError::WrongFrameOrder));
    let seal = verify_seal(&receipt, seal_for(binding(), 0)).unwrap();
    assert_eq!(prepare_close(&receipt, &[seal], wrap_up(binding(), LOCK)), Err(EvidenceError::WrongFrameOrder));
}

#[test]
fn close_rechecks_original_binding_for_each_seal_and_wrap_up() {
    let frozen = frozen(binding(), 1);
    let receipt = verify_terminal(&frozen, victory(&frozen, &[true])).unwrap();
    let mut other = frozen.clone();
    other.binding.run_generation = nz(4);
    let other_receipt = verify_terminal(&other, victory(&other, &[true])).unwrap();
    let other_seal = verify_seal(&other_receipt, seal_for(other.binding(), 0)).unwrap();
    let seal = verify_seal(&receipt, seal_for(binding(), 0)).unwrap();
    assert_eq!(prepare_close(&receipt, &[other_seal], wrap_up(binding(), LOCK + 1)),
        Err(EvidenceError::WrongGeneration));
    assert_eq!(prepare_close(&receipt, &[seal], wrap_up(other.binding(), LOCK + 1)),
        Err(EvidenceError::WrongGeneration));
}
