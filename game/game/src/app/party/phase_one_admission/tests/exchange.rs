//! Explicit cross-process fixtures. Test-only ports replay files in memory;
//! neither their labels nor their state constitute durable credentials.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use protocol::battle_internal as pb;
use pb::phase_one_terminal::Outcome as WireOutcome;
use protocol::types::DefaultSkin;

use super::*;
use crate::domain::phase_one_evidence::{FixedShareReview, Outcome, wire};
use crate::tables::{CharacterClassId, ResFashionId};

mod audited;
mod reversal;

const PLAYER: i64 = 11;
const CHARACTER: i64 = 5_100_000_001;
const SESSION: u32 = 1001;

fn directory() -> PathBuf {
    let path = PathBuf::from(std::env::var_os("AXMOL_PHASE_ONE_EXCHANGE").expect("missing exchange directory"));
    assert!(path.is_absolute() && path.is_dir(), "expected an absolute exchange directory");
    path
}

fn digest(dir: &Path, filename: &str) -> [u8; 32] {
    let bytes = fs::read(dir.join(filename)).unwrap();
    assert_eq!(bytes.len(), 65, "invalid digest length: {filename}");
    assert_eq!(bytes[64], b'\n', "missing final newline: {filename}");
    let digit = |value| match value {
        b'0'..=b'9' => value - b'0',
        b'a'..=b'f' => value - b'a' + 10,
        _ => panic!("expected lowercase hex: {filename}"),
    };
    let result = std::array::from_fn(|i| digit(bytes[2 * i]) << 4 | digit(bytes[2 * i + 1]));
    assert_ne!(result, [0; 32], "zero digest: {filename}");
    result
}

fn runtime_inputs(dir: &Path) -> RuntimeInputs {
    RuntimeInputs {
        digest: digest(dir, "inputs.hex"),
        release: ReleaseVersion { fingerprint: digest(dir, "release.hex"), version: nz(1) },
    }
}

fn swordman(tables: &GameTables) -> SelectedCharacter {
    let class = CharacterClassId(1);
    let profession = tables.base_profession(class).unwrap();
    let hair = ResFashionId(101004);
    let clothes = ResFashionId(101002);
    let skin = tables.creation_skin(class, hair, clothes).unwrap();
    let skill_slots = tables.default_hotbar_full(profession).unwrap();
    assert_eq!(skill_slots.len(), 16);
    SelectedCharacter::for_test(CharacterInfo {
        character_id: CHARACTER, name: "Swordman".into(), class_id: class.0,
        profession_id: profession.0, level: 1, current_weapon_id: Some(0), active_pet_id: Some(0),
        default_skins: [(4, hair), (2, clothes), (7, skin)].into_iter()
            .map(|(position, id)| DefaultSkin { position, res_fashion_id: id.0 }).collect(),
        skill_slots, ..Default::default()
    })
}

fn request(tables: &GameTables, runtime: RuntimeInputs, create: BattleCreateReq) -> OpeningRequest {
    let selected = swordman(tables);
    let spec = battle_player_spec(tables, SESSION, PLAYER, &selected, 0, 2).unwrap();
    assert!(spec.profession_skill_authorization.as_ref().unwrap().confirmed_rule_ids.is_empty());
    assert_eq!(spec.current_weapon_id, Some(0));
    assert_eq!(spec.hotbar, selected.character.skill_slots.iter().filter(|s| s.leaf_id != 0)
        .cloned().collect::<Vec<_>>());
    let appearance = spec.appearance.as_ref().unwrap();
    assert_eq!(appearance.base_skins, selected.character.default_skins);
    assert_eq!(appearance.name, selected.character.name);
    assert_eq!((appearance.class_id, appearance.level), (1, 1));
    let accounts = AccountRuntime::new();
    accounts.seed_selection_for_test(PLAYER, SESSION, selected);
    let selection = accounts.ready_selection_ref_for_session(SESSION).unwrap();
    let mut parties = PartyAuthority::default();
    let party = parties.create("Exchange".into(), PartyMember {
        player_id: PLAYER, character_id: CHARACTER, name: spec.name.clone(),
        class_id: spec.class_id, profession_id: spec.profession_id, level: spec.level, online: true,
    }).unwrap();
    let party = parties.set_in_dungeon(party.party_id, PLAYER, true).unwrap();
    let presence = PartyPresence { participants: vec![(PLAYER, SESSION)], town_instance_id: 1 };
    let run = PartyDungeonRecord {
        reservation_id: party.reservation_id.unwrap(), battle_instance_id: 1,
        battle_id: create.battle_id, party_dungeon_id: create.party_dungeon_id,
        copy_id: create.copy_id, room_id: create.room_id,
        members: vec![PartyDungeonMemberReturn {
            player_id: PLAYER, session_id: SESSION, town_instance_id: presence.town_instance_id,
            enter_id: 1, return_enter_id: 2, standing_return: None,
            scene: Default::default(), movement: Default::default(),
        }],
    };
    assert!(create.players.is_empty());
    prepare(tables, &PreCreate {
        party: &party, presence: &presence, selection, run: &run,
        target: normal(create.copy_id), observed_inputs: runtime,
        create: BattleCreateReq { players: vec![spec], ..create },
    }).unwrap().expect("expected configured phase-one target")
}

struct AdmissionLabels {
    record: NonZeroU64,
    run: NonZeroU64,
    occupancy: NonZeroU64,
}

/// Test-local record labels for format interop only. For a later run, the
/// caller must supply independent history AND the actual committed-clear read;
/// no fallback to tests::readback (which deliberately synthesizes fixtures).
fn project(
    tables: &GameTables,
    runtime: RuntimeInputs,
    opening: OpeningRequest,
    labels: AdmissionLabels,
    history: AdmissionHistory,
    clear: Option<CommittedClearReadback>,
) -> Result<IsolatedOpening, AdmissionDenial> {
    let readback = AdmissionReadback {
        opening: opening.clone(), confirmed_inputs: runtime,
        admission_record: labels.record, run_generation: labels.run,
        occupancy: Some(OccupancyReadback {
            original: opening.key(), character: CharacterId(CHARACTER), generation: labels.occupancy,
        }),
        history: Some(history), clear,
    };
    verify_readback(tables.phase_one_pve(), opening, readback)
}

fn expected_101(runtime: RuntimeInputs) -> IsolatedOpening {
    let tables = tables();
    let opening = request(&tables, runtime, BattleCreateReq {
        battle_id: 301, party_dungeon_id: 9_100_000_001, room_id: 2010101, copy_id: 101,
        random_seed: 31, mode: BattleMode::PartyDungeon as i32, pvp: false, players: vec![],
    });
    assert_eq!(opening.required_clear, None);
    let labels = AdmissionLabels { record: nz(103), run: nz(16), occupancy: nz(88) };
    project(&tables, runtime, opening, labels, AdmissionHistory::FirstAdmission { record: nz(100) }, None).unwrap()
}

fn request_102(tables: &GameTables, runtime: RuntimeInputs) -> OpeningRequest {
    let opening = request(tables, runtime, BattleCreateReq {
        battle_id: 302, party_dungeon_id: 9_100_000_002, room_id: 2010201, copy_id: 102,
        random_seed: 31, mode: BattleMode::PartyDungeon as i32, pvp: false, players: vec![],
    });
    assert_eq!(opening.required_clear, Some(normal(101)));
    opening
}

#[test]
fn same_character_release_is_not_a_clear_for_102() {
    let tables = tables();
    let runtime = inputs();
    let opening = request_102(&tables, runtime);
    let labels = AdmissionLabels { record: nz(106), run: nz(17), occupancy: nz(89) };
    let history = AdmissionHistory::AfterRelease(PriorRelease {
        run: OriginalRunKey { battle_id: 301, party_dungeon_id: 9_100_000_001 },
        character: CharacterId(CHARACTER), release: runtime.release, occupancy_generation: nz(88),
        close_record: nz(104), release_record: nz(105),
    });
    assert!(matches!(project(&tables, runtime, opening, labels, history, None),
        Err(AdmissionDenial::MissingClear)));
}

fn write_new(path: PathBuf, bytes: &[u8]) {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.flush().unwrap();
}

fn write_opening(dir: &Path, expected: &IsolatedOpening) {
    let bytes = expected.encode_exchange().unwrap();
    wire::verify_opening(&expected.frozen, &expected.create, &bytes).unwrap();
    assert!(!dir.join("originals.pb").try_exists().unwrap(), "stale Battle originals");
    write_new(dir.join("opening.pb"), &bytes);
}

fn read_originals(dir: &Path, expected: &IsolatedOpening) -> wire::DecodedOriginals {
    let opening = fs::read(dir.join("opening.pb")).unwrap();
    wire::verify_opening(&expected.frozen, &expected.create, &opening).unwrap();
    assert_eq!(opening, expected.encode_exchange().unwrap());
    let bytes = fs::read(dir.join("originals.pb")).unwrap();
    wire::decode_originals(&expected.frozen, &bytes).unwrap()
}

#[test]
#[ignore = "explicit isolated Rust -> Battle exchange directory required"]
fn write_opening_101() {
    let dir = directory();
    write_opening(&dir, &expected_101(runtime_inputs(&dir)));
}

#[test]
#[ignore = "explicit isolated Battle -> Rust exchange directory required"]
fn verify_originals_101() {
    let dir = directory();
    let expected = expected_101(runtime_inputs(&dir));
    let originals = read_originals(&dir, &expected);
    let decision = originals.decision().expect("missing Battle decision");
    // There is only one original, not an independent durable receipt to compare.
    let receipt = decision.verify(&expected.frozen).unwrap();
    let Outcome::Victory(victory) = &receipt.terminal().outcome else { panic!("expected Battle victory") };
    let (binding, seat, frame) = receipt.clear_candidate(CharacterId(CHARACTER)).unwrap().parts();
    assert_eq!(binding, expected.frozen.binding());
    assert_eq!(seat, SeatIdentity { player_id: PLAYER, character: CharacterId(CHARACTER), slot: 0 });
    assert!(frame > 0 && frame == victory.lock_frame && frame == receipt.terminal().decision_frame);
    assert!(originals.zero().is_none() && originals.seal().is_none() && originals.wrap_up().is_none());
    assert!(originals.audited_seal().is_err() && originals.close_payload().is_err());
    assert_eq!(receipt.fixed_share_review(seat.character, None), Ok(FixedShareReview::PendingPersonalSeal));
    println!("isolated 101: battle={} character={} lock_frame={} eligible=true; no Z/closure/commit",
        binding.key.battle_id, seat.character.0, frame);
}

#[tokio::test]
#[ignore = "requires audited Battle originals for 101"]
async fn advance_to_102() {
    let root = directory();
    let stage = audited::advance(&root).await;
    let next = root.join("next");
    fs::create_dir(&next).unwrap();
    for filename in ["inputs.hex", "release.hex"] {
        write_new(next.join(filename), &fs::read(root.join(filename)).unwrap());
    }
    assert_eq!(runtime_inputs(&next), stage.runtime);
    write_opening(&next, &stage.opening);
}

#[tokio::test]
#[ignore = "requires audited Battle originals for both 101 and 102"]
async fn verify_originals_102() {
    use crate::player::mainline::progression_tests::{ScenarioOrder, run_verified_scenario};

    let pair = audited::replay_pair(&directory()).await;
    // Replay two isolated ledgers over the same verified pair, not two live characters.
    // These deliberately synthetic amounts and thresholds are not release data.
    let thresholds = [(1, 250), (2, 300), (3, 350), (4, 400)];
    let owner = CharacterId(CHARACTER);
    for order in [ScenarioOrder::TasksFirst, ScenarioOrder::ClearsFirst] {
        run_verified_scenario(order, owner, [&pair[0].pending, &pair[1].pending], [17, 29], &thresholds).unwrap();
        println!("isolated ledger: {order:?} verified, two test grants and one 1000 XP task grant");
    }
    for result in pair {
        let (binding, seat, frame) = result.pending.progress().parts();
        println!("isolated replay: copy={} battle={} character={} lock_frame={} history={} pending=true; no durable ACK",
            binding.target.copy.0, binding.key.battle_id, seat.character.0, frame, result.history.commit_record);
    }
}

// Codec-only values, never read from or written to the Battle exchange.
fn victory_fixture(expected: &IsolatedOpening) -> pb::PhaseOneOriginals {
    let opening = pb::PhaseOneOpening::decode(expected.encode_exchange().unwrap().as_slice()).unwrap();
    pb::PhaseOneOriginals {
        run: opening.run,
        terminal: Some(pb::PhaseOneTerminal {
            decision_frame: Some(77),
            outcome: Some(WireOutcome::Victory(pb::PhaseOneVictory {
                lock_frame: Some(77),
                seats: vec![pb::PhaseOneVictorySeat {
                    player_id: Some(PLAYER), character_id: Some(CHARACTER), slot: Some(0),
                    present_at_lock: Some(false),
                }],
            })),
        }),
        ..Default::default()
    }
}

#[test]
fn wire_requires_exact_opening_and_original_binding() {
    let expected = expected_101(inputs());
    let bytes = expected.encode_exchange().unwrap();
    let verify = |data: &[u8]| wire::verify_opening(&expected.frozen, &expected.create, data);
    verify(&bytes).unwrap();
    let mut opening = pb::PhaseOneOpening::decode(bytes.as_slice()).unwrap();
    opening.pvp = None;
    assert!(verify(&opening.encode_to_vec()).is_err());
    opening.pvp = Some(false);
    opening.create.as_mut().unwrap().players[0].current_weapon_id = None;
    assert!(verify(&opening.encode_to_vec()).is_err());
    let raw = victory_fixture(&expected);
    let check = |data: &[u8]| wire::decode_originals(&expected.frozen, data);
    let mut doubled = raw.encode_to_vec();
    doubled.extend(raw.encode_to_vec());
    assert!(check(&doubled).is_err());
    let mutations: &[fn(&mut pb::PhaseOneFrozenRun)] = &[
        |r| r.slot = None, |r| r.history = None, |r| r.difficulty = Some(999),
        |r| r.battle_instance = Some(0), |r| r.release_fingerprint = Some(vec![0; 32]),
        |r| r.inputs_digest = None, |r| r.occupancy_generation = Some(89),
        |r| r.player_spec.as_mut().unwrap().push(0), |r| r.admission_record = None,
    ];
    for mutate in mutations {
        let mut changed = raw.clone();
        mutate(changed.run.as_mut().unwrap());
        assert!(check(&changed.encode_to_vec()).is_err());
    }
}

#[test]
fn wire_preserves_false_and_zero_but_rejects_missing_or_conflicting_terminal() {
    let expected = expected_101(inputs());
    let decode = |raw: &pb::PhaseOneOriginals| wire::decode_originals(&expected.frozen, &raw.encode_to_vec());
    let mut raw = victory_fixture(&expected);
    let original = decode(&raw).unwrap().decision().unwrap().verify(&expected.frozen).unwrap();
    assert!(original.clear_candidate(CharacterId(CHARACTER)).is_none());
    let victory = |raw: &mut pb::PhaseOneOriginals, change: fn(&mut pb::PhaseOneVictory)| {
        let Some(WireOutcome::Victory(v)) = &mut raw.terminal.as_mut().unwrap().outcome else { unreachable!() };
        change(v);
    };
    let mutations: &[fn(&mut pb::PhaseOneVictory)] = &[
        |v| v.seats[0].present_at_lock = None, |v| v.seats[0].slot = None,
        |v| v.seats[0].character_id = Some(CHARACTER + 1), |v| v.seats.clear(),
        |v| v.lock_frame = Some(78), |v| v.lock_frame = None,
    ];
    for mutate in mutations {
        let mut changed = raw.clone();
        victory(&mut changed, *mutate);
        assert!(decode(&changed).is_err());
    }
    victory(&mut raw, |v| v.seats[0].present_at_lock = Some(true));
    let changed = decode(&raw).unwrap().decision().unwrap().verify(&expected.frozen).unwrap();
    assert_eq!(original.check_handoff(&changed), Err(ReconcileError::Conflict));
    raw.terminal.as_mut().unwrap().outcome = None;
    assert!(decode(&raw).is_err());
    raw.terminal = Some(pb::PhaseOneTerminal {
        decision_frame: Some(0), outcome: Some(WireOutcome::Failure(pb::PhaseOneFailure {})),
    });
    assert!(decode(&raw).is_err());
    raw.terminal.as_mut().unwrap().outcome = Some(WireOutcome::Aborted(pb::PhaseOneAborted {}));
    assert!(decode(&raw).is_ok());
    raw.terminal.as_mut().unwrap().decision_frame = None;
    assert!(decode(&raw).is_err());
}

#[test]
fn wire_closure_requires_complete_consistent_same_group_proof() {
    let expected = expected_101(inputs());
    let decode = |raw: &pb::PhaseOneOriginals| wire::decode_originals(&expected.frozen, &raw.encode_to_vec());
    let mut raw = victory_fixture(&expected);
    raw.zero = Some(pb::PhaseOneZeroReadback {
        frame: Some(77), rooms: vec![expected.create.room_id], goods: vec![1, 2],
        verified_local_goods: vec![1, 2], generation_audit_record: Some(4),
        pickup_audit_record: Some(5), authority_record: Some(6),
        economic_generated: Some(0), economic_in_flight: Some(0), final_entry: Some(0),
    });
    raw.seal = Some(pb::PhaseOneSeatSeal { frame: Some(77), final_entry: Some(0), authority_record: Some(6) });
    raw.wrap_up = Some(pb::PhaseOneGroupWrapUp { frame: Some(77), authority_record: Some(7) });
    decode(&raw).unwrap().close_payload().unwrap();
    let omissions: &[fn(&mut pb::PhaseOneOriginals)] = &[
        |r| r.terminal = None, |r| r.zero = None, |r| r.seal = None, |r| r.wrap_up = None,
    ];
    for omit in omissions {
        let mut partial = raw.clone();
        omit(&mut partial);
        assert!(decode(&partial).unwrap().close_payload().is_err());
    }
    let mutations: &[fn(&mut pb::PhaseOneOriginals)] = &[
        |r| r.zero.as_mut().unwrap().economic_generated = None,
        |r| r.zero.as_mut().unwrap().economic_in_flight = None,
        |r| r.zero.as_mut().unwrap().final_entry = None,
        |r| r.zero.as_mut().unwrap().economic_in_flight = Some(1),
        |r| r.zero.as_mut().unwrap().generation_audit_record = None,
        |r| r.zero.as_mut().unwrap().pickup_audit_record = Some(0),
        |r| r.zero.as_mut().unwrap().pickup_audit_record = Some(4),
        |r| r.zero.as_mut().unwrap().rooms = vec![1],
        |r| r.zero.as_mut().unwrap().verified_local_goods.clear(),
        |r| r.seal.as_mut().unwrap().authority_record = Some(8),
        |r| r.seal.as_mut().unwrap().final_entry = None,
        |r| r.seal.as_mut().unwrap().frame = Some(78),
        |r| r.wrap_up.as_mut().unwrap().frame = Some(76),
        |r| r.wrap_up.as_mut().unwrap().authority_record = None,
    ];
    for mutate in mutations {
        let mut changed = raw.clone();
        mutate(&mut changed);
        assert!(decode(&changed).is_err());
    }
    for ids in [vec![1, 1], vec![2, 1], vec![0, 1], vec![]] {
        let z = raw.zero.as_mut().unwrap();
        z.goods = ids.clone();
        z.verified_local_goods = ids;
        assert!(decode(&raw).is_err());
    }
}
