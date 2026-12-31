use std::path::Path;

use prost::Message;
use protocol::types::{BattlePlayerSpec, CharacterInfo};

use super::*;
use crate::account::{AccountRuntime, SelectedCharacter};
use crate::domain::party::{PartyAuthority, PartyDungeonMemberReturn, PartyMember};
use crate::domain::phase_one_evidence::PriorRelease;
use crate::tables::CopyId;

mod lifecycle;
mod exchange;

fn nz(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

fn tables() -> GameTables {
    GameTables::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table"))
        .unwrap()
}

fn normal(copy: i32) -> CopyTarget {
    CopyTarget { copy: CopyId(copy), difficulty: Difficulty::Normal }
}

fn inputs() -> RuntimeInputs {
    RuntimeInputs {
        release: ReleaseVersion { fingerprint: [42; 32], version: nz(1) },
        digest: [43; 32],
    }
}

struct Fixture {
    party: PartySnapshot,
    presence: PartyPresence,
    run: PartyDungeonRecord,
    selection: SelectionRef,
    target: CopyTarget,
    create: BattleCreateReq,
}

impl Fixture {
    fn new(copy: i32, room: i32) -> Self {
        let mut parties = PartyAuthority::default();
        let party = parties.create("One".into(), PartyMember {
            player_id: 7, character_id: 71, name: "Original".into(),
            class_id: 1, profession_id: 1, level: 1, online: true,
        }).unwrap();
        let party = parties.set_in_dungeon(party.party_id, 7, true).unwrap();
        let accounts = AccountRuntime::new();
        accounts.seed_selection_for_test(7, 17, SelectedCharacter::for_test(CharacterInfo {
            character_id: 71, current_weapon_id: Some(0), active_pet_id: Some(0), ..Default::default()
        }));
        let selection = accounts.ready_selection_ref_for_session(17).unwrap();
        let run = PartyDungeonRecord {
            reservation_id: party.reservation_id.unwrap(),
            battle_id: 31, party_dungeon_id: 310, battle_instance_id: 8, copy_id: copy, room_id: room,
            members: vec![PartyDungeonMemberReturn {
                player_id: 7, session_id: 17, town_instance_id: 4, enter_id: 1, return_enter_id: 2,
                standing_return: None,
                scene: Default::default(), movement: Default::default(),
            }],
        };
        Self {
            party, run, selection,
            presence: PartyPresence { participants: vec![(7, 17)], town_instance_id: 4 },
            target: normal(copy),
            create: BattleCreateReq {
                battle_id: 31, party_dungeon_id: 310, copy_id: copy, room_id: room,
                random_seed: u64::MAX - 1, pvp: false, mode: BattleMode::PartyDungeon as i32,
                players: vec![BattlePlayerSpec {
                    session_id: 17, player_id: 7, character_id: 71, name: "Original".into(),
                    class_id: 1, profession_id: 1, slot: 0, camp: 2, level: 1,
                    current_weapon_id: Some(0), appearance: Some(Default::default()), ..Default::default()
                }],
            },
        }
    }

    fn pending(&self) -> PreCreate<'_> {
        PreCreate {
            party: &self.party, presence: &self.presence, selection: self.selection, run: &self.run,
            target: self.target, observed_inputs: inputs(), create: self.create.clone(),
        }
    }
}

// Structural fixtures for verifier tests, not implementations of the authority.
fn readback(opening: &OpeningRequest) -> AdmissionReadback {
    let prior = OriginalRunKey { battle_id: 30, party_dungeon_id: 300 };
    let character = opening.seat.character;
    let release = opening.observed_inputs.release;
    let history = if opening.required_clear.is_some() {
        AdmissionHistory::AfterRelease(PriorRelease {
            run: prior, character, release, occupancy_generation: nz(87),
            close_record: nz(101), release_record: nz(102),
        })
    } else {
        AdmissionHistory::FirstAdmission { record: nz(100) }
    };
    AdmissionReadback {
        opening: opening.clone(), confirmed_inputs: opening.observed_inputs,
        admission_record: nz(103), run_generation: nz(16),
        occupancy: Some(OccupancyReadback { original: opening.key(), character, generation: nz(88) }),
        history: Some(history),
        clear: opening.required_clear.map(|target| CommittedClearReadback {
            character, target, release, original: prior, commit_record: nz(104),
        }),
    }
}

#[test]
fn checks_actual_one_seat_room_difficulty_and_only_legacy_unconfigured() {
    let tables = tables();
    let fixture = Fixture::new(101, 2010101);
    let pending = fixture.pending();
    let opening = prepare(&tables, &pending).unwrap().unwrap();
    assert_eq!(opening.required_clear, None);
    assert_eq!(opening.source, ServerSource::new(SERVICE_ID_BATTLE, 8));
    let mut pending = fixture.pending();
    pending.target.difficulty = Difficulty::Hard;
    assert_eq!(prepare(&tables, &pending), Err(AdmissionDenial::InvalidTarget));
    let mut pending = fixture.pending();
    pending.create.players[0].character_id += 1;
    assert_eq!(prepare(&tables, &pending), Err(AdmissionDenial::WrongSeat));
    let mut pending = fixture.pending();
    pending.create.players.push(pending.create.players[0].clone());
    assert_eq!(prepare(&tables, &pending), Err(AdmissionDenial::WrongSeat));
    let mut pending = fixture.pending();
    pending.create.room_id += 1;
    assert_eq!(prepare(&tables, &pending), Err(AdmissionDenial::InvalidTarget));
    assert_eq!(prepare(&tables, &Fixture::new(999, 1).pending()), Ok(None));
}

#[test]
fn readback_binds_exact_create_projection_for_both_targets() {
    let tables = tables();
    for (copy, room, clear) in [(101, 2010101, None), (102, 2010201, Some(normal(101)))] {
        let fixture = Fixture::new(copy, room);
        let opening = prepare(&tables, &fixture.pending()).unwrap().unwrap();
        assert_eq!(opening.required_clear, clear);
        let readback = readback(&opening);
        let expected_history = readback.history.unwrap();
        let admitted = verify_readback(tables.phase_one_pve(), opening, readback).unwrap();
        let (frozen, create) = admitted.into_parts();
        assert_eq!(create, fixture.create);
        assert_eq!(frozen.binding().run_generation, nz(16));
        assert_eq!(frozen.seats()[0].occupancy_generation, nz(88));
        let initial = frozen.opening().unwrap();
        assert_eq!(initial.admission_record, nz(103));
        assert_eq!(initial.seed.get(), create.random_seed);
        assert_eq!(initial.room, RoomId(room));
        assert_eq!(initial.history, expected_history);
        assert_eq!(initial.inputs_digest, inputs().digest);
        assert_eq!(BattlePlayerSpec::decode(initial.player_spec_bytes()).unwrap(), create.players[0]);
    }
}

#[test]
fn missing_predecessor_occupancy_and_wrong_readbacks_fail_closed() {
    let tables = tables();
    let fixture = Fixture::new(102, 2010201);
    let opening = prepare(&tables, &fixture.pending()).unwrap().unwrap();
    let check = |reply, expected| {
        assert_eq!(verify_readback(tables.phase_one_pve(), opening.clone(), reply).unwrap_err(), expected);
    };
    let mut reply = readback(&opening);
    reply.history = None;
    check(reply, AdmissionDenial::MissingPredecessor);
    let mut reply = readback(&opening);
    reply.history = Some(AdmissionHistory::FirstAdmission { record: nz(100) });
    check(reply, AdmissionDenial::MissingPredecessor);
    let mut reply = readback(&opening);
    reply.occupancy = None;
    check(reply, AdmissionDenial::MissingOccupancy);
    let mut reply = readback(&opening);
    reply.occupancy.as_mut().unwrap().character = CharacterId(72);
    check(reply, AdmissionDenial::WrongReadback);
    let mut reply = readback(&opening);
    reply.confirmed_inputs.release.version = nz(2);
    check(reply, AdmissionDenial::WrongInputs);
    let mut reply = readback(&opening);
    reply.confirmed_inputs.digest = [44; 32];
    check(reply, AdmissionDenial::WrongInputs);
    let mut reply = readback(&opening);
    reply.opening.create.random_seed -= 1;
    check(reply, AdmissionDenial::WrongReadback);
    let mut reply = readback(&opening);
    reply.opening.source.instance_id += 1;
    check(reply, AdmissionDenial::WrongReadback);
    let mut reply = readback(&opening);
    reply.opening.create.players[0].current_weapon_id = None;
    check(reply, AdmissionDenial::WrongReadback);
    let mut reply = readback(&opening);
    let Some(AdmissionHistory::AfterRelease(prior)) = &mut reply.history else { unreachable!() };
    prior.release.version = nz(2);
    check(reply, AdmissionDenial::Evidence(EvidenceError::WrongPredecessor));
}

#[test]
fn second_target_needs_same_character_normal_committed_clear_not_just_release() {
    let tables = tables();
    let fixture = Fixture::new(102, 2010201);
    let opening = prepare(&tables, &fixture.pending()).unwrap().unwrap();
    let verify = |clear| {
        let mut reply = readback(&opening);
        reply.clear = clear;
        verify_readback(tables.phase_one_pve(), opening.clone(), reply).unwrap_err()
    };
    let clear = readback(&opening).clear.unwrap();
    assert_eq!(verify(None), AdmissionDenial::MissingClear);
    for invalid in [
        CommittedClearReadback { character: CharacterId(72), ..clear },
        CommittedClearReadback { target: CopyTarget { difficulty: Difficulty::Hard, ..clear.target }, ..clear },
        CommittedClearReadback { target: normal(102), ..clear },
        CommittedClearReadback { release: ReleaseVersion { version: nz(2), ..clear.release }, ..clear },
        CommittedClearReadback { original: opening.key(), ..clear },
    ] {
        assert_eq!(verify(Some(invalid)), AdmissionDenial::WrongClear);
    }
}

struct LocalVictoryOnly;

#[async_trait::async_trait]
impl IsolatedAdmissionAuthority for LocalVictoryOnly {
    async fn authorize_and_read_back(&self, _: &OpeningRequest) -> Result<AdmissionReadback, AuthorityDenial> {
        Err(AuthorityDenial::NotProven)
    }
}

#[tokio::test]
async fn configured_opening_cannot_use_local_victory_or_no_authority() {
    let tables = tables();
    let fixture = Fixture::new(102, 2010201);
    let opening = prepare(&tables, &fixture.pending()).unwrap().unwrap();
    assert!(matches!(request_isolated(tables.phase_one_pve(), opening.clone(), None, || true).await,
        AdmissionDecision::Denied(AdmissionDenial::NoIsolatedAuthority)));
    assert!(matches!(request_isolated(tables.phase_one_pve(), opening, Some(&LocalVictoryOnly), || true).await,
        AdmissionDecision::Denied(AdmissionDenial::Authority(AuthorityDenial::NotProven))));
}
