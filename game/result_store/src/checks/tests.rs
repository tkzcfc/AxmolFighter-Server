use super::*;
use protocol::battle_internal::{
    BattleCreateReq, PhaseOneAborted, PhaseOneFailure, PhaseOneGroupWrapUp, PhaseOnePriorRelease,
    PhaseOneSeatSeal, PhaseOneTerminal, PhaseOneVictory, PhaseOneVictorySeat, PhaseOneZeroReadback,
};
use protocol::types::BattlePlayerSpec;

mod exchange;

fn fixture() -> (Run, PhaseOneOpening, PhaseOneOriginals) {
    let key = Run {
        battle_id: 8,
        party_dungeon_id: u64::MAX.try_into().unwrap(),
        generation: 7_u64.try_into().unwrap(),
    };
    let player = BattlePlayerSpec {
        session_id: 8, player_id: 9, character_id: 11, slot: 0, camp: 2,
        current_weapon_id: Some(0), ..Default::default()
    };
    let run = PhaseOneFrozenRun {
        battle_id: Some(8), party_dungeon_id: Some(u64::MAX), battle_service: Some(1),
        battle_instance: Some(0), copy_id: Some(15), difficulty: Some(PhaseOneDifficulty::Normal as i32),
        release_fingerprint: Some(vec![3; 32]), release_version: Some(4), run_generation: Some(7),
        player_id: Some(9), character_id: Some(11), slot: Some(0), occupancy_generation: Some(12),
        first_room: Some(18), seed: Some(19), inputs_digest: Some(vec![5; 32]), admission_record: Some(20),
        history: Some(Predecessor::FirstAdmissionRecord(21)), player_spec: Some(player.encode_to_vec()),
    };
    let value = PhaseOneOpening {
        run: Some(run.clone()), pvp: Some(false),
        create: Some(BattleCreateReq {
            battle_id: 8, party_dungeon_id: u64::MAX, room_id: 18, copy_id: 15,
            mode: BattleMode::PartyDungeon as i32, players: vec![player], random_seed: 19, pvp: false,
        }),
    };
    let body = PhaseOneOriginals {
        run: Some(run),
        terminal: Some(PhaseOneTerminal {
            decision_frame: Some(5), outcome: Some(Outcome::Victory(PhaseOneVictory {
                lock_frame: Some(5), seats: vec![PhaseOneVictorySeat {
                    player_id: Some(9), character_id: Some(11), slot: Some(0), present_at_lock: Some(false),
                }],
            })),
        }),
        zero: Some(PhaseOneZeroReadback {
            frame: Some(5), rooms: vec![18], goods: vec![2, 3], verified_local_goods: vec![2, 3],
            generation_audit_record: Some(10), pickup_audit_record: Some(11), authority_record: Some(12),
            economic_generated: Some(0), economic_in_flight: Some(0), final_entry: Some(0),
        }),
        seal: Some(PhaseOneSeatSeal { frame: Some(5), final_entry: Some(0), authority_record: Some(12) }),
        wrap_up: Some(PhaseOneGroupWrapUp { frame: Some(6), authority_record: Some(13) }),
    };
    (key, value, body)
}

#[test]
fn grants_are_not_interchangeable_or_reusable_across_generations() {
    let (run, _, _) = fixture();
    for (principal, access) in [
        (Principal::Occupancy, Access::CourierRead(Fact::Terminal)),
        (Principal::Occupancy, Access::BattleRead(Fact::Wrap)),
        (Principal::Battle, Access::CourierReceipt(Fact::Terminal)),
        (Principal::Courier, Access::BattleSubmit(Fact::Seal)),
        (Principal::Battle, Access::InternalClose),
    ] {
        assert_eq!(permission(Grant { principal, run, access }, run, access), Err(Error::Denied));
    }
    let access = Access::BattleSubmit(Fact::Terminal);
    let grant = Grant { principal: Principal::Battle, run, access };
    let other = Run { generation: 20_u64.try_into().unwrap(), ..run };
    assert_eq!(permission(grant, other, access), Err(Error::Denied));
}

#[test]
fn opening_binds_original_bytes_and_generation() {
    let (mut key, mut value, _) = fixture();
    assert!(opening(key, &value).is_ok());
    key.generation = 8_u64.try_into().unwrap();
    assert!(opening(key, &value).is_err());
    key.generation = 7_u64.try_into().unwrap();
    value.pvp = None;
    assert!(opening(key, &value).is_err());
    value.pvp = Some(false);
    value.create.as_mut().unwrap().players[0].current_weapon_id = None;
    assert!(opening(key, &value).is_err());
}

#[test]
fn missing_history_and_same_occupancy_are_not_predecessors() {
    let (key, mut value, _) = fixture();
    value.run.as_mut().unwrap().history = None;
    assert!(opening(key, &value).is_err());
    value.run.as_mut().unwrap().history = Some(Predecessor::PriorRelease(PhaseOnePriorRelease {
        battle_id: Some(1), party_dungeon_id: Some(2), character_id: Some(11),
        release_fingerprint: Some(vec![3; 32]), release_version: Some(4), occupancy_generation: Some(12),
        close_record: Some(44), release_record: Some(45),
    }));
    assert!(opening(key, &value).is_err());
}

#[test]
fn false_is_not_absence_and_terminal_does_not_wait_for_seal() {
    let (key, value, body) = fixture();
    let run = opening(key, &value).unwrap();
    let mut terminal: PhaseOneOriginals = decode(&projection(Fact::Terminal, &body)).unwrap();
    assert!(fact(run, Fact::Terminal, &terminal).is_ok());
    let Some(Outcome::Victory(v)) = &mut terminal.terminal.as_mut().unwrap().outcome else { panic!() };
    v.seats[0].present_at_lock = None;
    assert!(fact(run, Fact::Terminal, &terminal).is_err());
    terminal.terminal = Some(PhaseOneTerminal {
        decision_frame: Some(0), outcome: Some(Outcome::Aborted(PhaseOneAborted {})),
    });
    assert!(fact(run, Fact::Terminal, &terminal).is_ok());
    terminal.terminal.as_mut().unwrap().outcome = Some(Outcome::Failure(PhaseOneFailure {}));
    assert!(fact(run, Fact::Terminal, &terminal).is_err());
}

#[test]
fn reject_incomplete_zero_swapped_seal_and_early_wrap() {
    let (key, value, body) = fixture();
    let run = opening(key, &value).unwrap();
    assert!(fact(run, Fact::Wrap, &body).is_ok());
    let mutations: &[fn(&mut PhaseOneOriginals)] = &[
        |b| b.zero = None,
        |b| b.zero.as_mut().unwrap().economic_generated = None,
        |b| b.zero.as_mut().unwrap().pickup_audit_record = Some(10),
        |b| b.zero.as_mut().unwrap().economic_in_flight = Some(1),
        |b| b.zero.as_mut().unwrap().final_entry = None,
        |b| b.zero.as_mut().unwrap().verified_local_goods = vec![2],
        |b| b.seal.as_mut().unwrap().authority_record = Some(13),
        |b| b.seal.as_mut().unwrap().frame = Some(6),
        |b| b.run.as_mut().unwrap().occupancy_generation = Some(7),
        |b| b.wrap_up.as_mut().unwrap().frame = Some(4),
    ];
    for mutate in mutations {
        let mut changed = body.clone();
        mutate(&mut changed);
        assert!(fact(run, Fact::Wrap, &changed).is_err());
    }
}

#[test]
fn no_implicit_terminal_delivery_or_prefix_substitution() {
    let (_, _, body) = fixture();
    for kind in [Fact::Seal, Fact::Wrap] {
        let item: PhaseOneOriginals = decode(&projection(kind, &body)).unwrap();
        assert!(item.terminal.is_none() && item.zero.is_none());
        assert_eq!(item.seal.is_some(), kind == Fact::Seal);
        assert_eq!(item.wrap_up.is_some(), kind == Fact::Wrap);
    }
    let mut seal = body.clone();
    seal.wrap_up = None;
    assert!(extends(&seal, &body));
    seal.terminal.as_mut().unwrap().outcome = Some(Outcome::Failure(PhaseOneFailure {}));
    assert!(!extends(&seal, &body));
    seal.terminal.clone_from(&body.terminal);
    seal.zero.as_mut().unwrap().pickup_audit_record = Some(88);
    assert!(!extends(&seal, &body));
}

#[test]
fn proof_cannot_cross_transactions_or_omit_the_receipt() {
    let make_chain = || {
        let (run, opening, _) = fixture();
        History { run, opening, opening_xid: 33, originals: vec![], fence: None }
    };
    let chain = make_chain();
    let mut proof = ProvenTransactions { history: make_chain(), receipt: None };
    assert_eq!(limited(&chain), Err(Error::NotReady));
    let receipt = Receipt { original_row_id: 9, game_receipt: 2_u64.try_into().unwrap(), xid: 37 };
    assert_eq!(proof_matches(&chain, Some(&receipt), &proof), Err(Error::Unproven));
    proof.history.opening_xid = 34;
    assert_eq!(proof_matches(&chain, None, &proof), Err(Error::Unproven));
    proof.history.opening_xid = 33;
    proof.history.run.generation = 15_u64.try_into().unwrap();
    assert_eq!(proof_matches(&chain, None, &proof), Err(Error::Unproven));
}
