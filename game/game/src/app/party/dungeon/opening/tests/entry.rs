//! Offline scripted port only. No production authority, exchange or DB.
use std::sync::{Mutex, OnceLock, Weak};
use std::sync::atomic::{AtomicUsize, Ordering};

use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::battle_internal::{BattleCancelResp, BattleCreateResp};
use protocol::town_internal::{TownLeaveSceneResp, TownSameScenePlayersResp, TownScenePlayersResp};
use protocol::types::{SceneInfo, TownPlayerInfo};

use super::*;
use crate::app::party::phase_one_admission::{
    AdmissionReadback, AuthorityDenial, CommittedClearReadback, OccupancyReadback, OpeningRequest,
};
use crate::domain::phase_one_evidence::{AdmissionHistory, PriorRelease};
use crate::player::IndependentRead;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Accepted,
    ExpOnly,
    LevelUp,
    Regressed,
    ExpRegressed,
    InvalidAuthorization,
    MissingClear,
    RefusedBeforeSend,
    JoinedDuringTown,
    ReboundTown,
    Reselected,
    Unknown,
    WrongReceipt,
    Ordinary,
    Group,
    Unresolved,
    WrongSnapshot,
    ReadOnly,
}

struct Script {
    case: Case,
    shared: OnceLock<Weak<GameShared>>,
    allocations: AtomicUsize,
    admission: Mutex<Option<OpeningRequest>>,
    consumed: Mutex<Option<OriginalRunKey>>,
}

#[async_trait::async_trait]
impl IsolatedAdmissionAuthority for Script {
    async fn authorize_and_read_back(&self, request: &OpeningRequest) -> Result<AdmissionReadback, AuthorityDenial> {
        assert_ne!(self.case, Case::Ordinary);
        let shared = self.shared.get().unwrap().upgrade().unwrap();
        let run = shared.domain.party.party_dungeon(51).unwrap();
        assert!(shared.party_entry_active(&run));
        assert_eq!(shared.domain.party.lock_route_attempts().instance_for(51, 7), Some(&4));
        assert_eq!(request.source, ServerSource::new(SERVICE_ID_BATTLE, 4));
        assert_eq!(request.key().party_dungeon_id, run.party_dungeon_id);
        assert_eq!(request.key().battle_id, 51);
        assert_ne!(request.create.random_seed, 0);
        let selected = shared.account.character_for_session(7).unwrap();
        assert_eq!(request.create.players, [battle_player_spec(&shared.tables, 7, 100, &selected, 0, 2).unwrap()]);
        assert!(self.admission.lock().unwrap().replace(request.clone()).is_none());
        if self.case == Case::MissingClear {
            assert_eq!(request.required_clear, Some(CopyTarget { copy: CopyId(101), difficulty: Difficulty::Normal }));
            return Err(AuthorityDenial::MissingClear);
        }
        let (history, clear) = if matches!(self.case, Case::ExpOnly | Case::LevelUp) {
            let required = CopyTarget { copy: CopyId(101), difficulty: Difficulty::Normal };
            assert_eq!(request.required_clear, Some(required));
            assert_eq!(request.create.copy_id, 102);
            let expected = if self.case == Case::LevelUp { (101, 2) } else { (100, 45) };
            assert_eq!((selected.character.level, selected.character.exp), expected);
            assert_eq!(request.create.players[0].level, expected.0);
            let run = OriginalRunKey { battle_id: 50, party_dungeon_id: 72 };
            let character = request.seat.character;
            let release = self.inputs().release;
            (AdmissionHistory::AfterRelease(PriorRelease {
                run, character, release, occupancy_generation: 6u64.try_into().unwrap(),
                close_record: 8u64.try_into().unwrap(), release_record: 9u64.try_into().unwrap(),
            }), Some(CommittedClearReadback {
                target: required, character, release, original: run, commit_record: 7u64.try_into().unwrap(),
            }))
        } else {
            assert!(request.required_clear.is_none());
            (AdmissionHistory::FirstAdmission { record: 9u64.try_into().unwrap() }, None)
        };
        Ok(AdmissionReadback {
            opening: request.clone(),
            confirmed_inputs: self.inputs(),
            admission_record: 10u64.try_into().unwrap(),
            run_generation: 11u64.try_into().unwrap(),
            occupancy: Some(OccupancyReadback {
                original: request.key(), character: request.seat.character, generation: 12u64.try_into().unwrap(),
            }),
            history: Some(history),
            clear,
        })
    }
}

impl TrustedOpening for Script {
    fn fixture_battle_id(&self) -> Option<u32> {
        assert_eq!(self.allocations.fetch_add(1, Ordering::SeqCst), 0);
        Some(51)
    }

    fn inputs(&self) -> RuntimeInputs {
        RuntimeInputs {
            release: ReleaseVersion { fingerprint: [1; 32], version: 1u64.try_into().unwrap() },
            digest: [2; 32],
        }
    }

    fn enqueue(&self, opening: IsolatedOpening) -> Option<oneshot::Receiver<Accepted>> {
        let (frozen, create) = opening.into_parts();
        let binding = frozen.binding();
        let admission = self.admission.lock().unwrap();
        let request = admission.as_ref().unwrap();
        assert_eq!(binding.key, request.key());
        assert_eq!(binding.battle_source, request.source);
        assert_eq!(create, request.create);
        assert!(self.consumed.lock().unwrap().replace(binding.key).is_none());
        if self.case == Case::RefusedBeforeSend {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        if self.case != Case::Unknown {
            let mut key = binding.key;
            if self.case == Case::WrongReceipt {
                key.party_dungeon_id += 1;
            }
            assert!(tx.send(Accepted { key, instance: 4 }).is_ok());
        }
        Some(rx)
    }
}

fn hosted(case: Case) -> (PlayerSessionDelegate, PartySnapshot, Arc<Script>, Arc<IndependentRead>) {
    let tables = Arc::new(repository_profession_tables());
    let mut hero = original_hero(&tables);
    match case {
        Case::ExpOnly => hero.exp = 45,
        Case::LevelUp | Case::Ordinary | Case::Group => { hero.level += 1; hero.exp = 2; }
        Case::WrongSnapshot => { hero.level += 1; hero.name = "Unrelated edit".into(); }
        Case::Regressed => hero.level -= 1,
        Case::ExpRegressed => hero.exp -= 1,
        Case::InvalidAuthorization => hero.level += 1,
        _ => {}
    }
    let mut latest = SelectedCharacter::for_test(hero);
    if case == Case::InvalidAuthorization {
        latest.profession_skill_authorization.confirmed_rule_ids.push(999);
    }
    hosted_snapshot(case, tables, latest)
}

fn hosted_snapshot(case: Case, tables: Arc<crate::tables::GameTables>, latest: SelectedCharacter)
    -> (PlayerSessionDelegate, PartySnapshot, Arc<Script>, Arc<IndependentRead>)
{
    let mut snapshots: Vec<_> = (case != Case::Unresolved).then(|| latest.into_snapshot(100)).into_iter().collect();
    if case == Case::Group {
        let mut other = original_hero(&tables);
        other.character_id = 72;
        other.name = "Other".into();
        other.level = 102;
        snapshots.push(SelectedCharacter::for_test(other).into_snapshot(200));
    }
    let read = Arc::new(IndependentRead {
        snapshots,
        ..Default::default()
    });
    let script = Arc::new(Script {
        case, shared: OnceLock::new(), allocations: AtomicUsize::new(0),
        admission: Mutex::new(None), consumed: Mutex::new(None),
    });
    let shared = GameShared::with_mainline(
        PgPoolOptions::new().connect_lazy("postgres://test:test@127.0.0.1/test").unwrap(),
        tables, BackendSession::new(SERVICE_ID_GAME, 1), read.clone(),
        if case == Case::ReadOnly { None } else { Some(script.clone()) },
    );
    assert!(script.shared.set(Arc::downgrade(&shared)).is_ok());
    let (delegate, party) = solo(shared);
    (delegate, party, script, read)
}

async fn exercise(case: Case) {
    let (delegate, party, script, read) = hosted(case);
    let shared = &delegate.shared;
    shared.pool.close().await;
    let group = case == Case::Group;
    let ordinary = matches!(case, Case::Ordinary | Case::Group);
    let party = if group {
        join_second(shared, &party);
        shared.domain.party.inspect_party(party.party_id).unwrap()
    } else { party };
    let mut expected = party.member_info();
    if ordinary || case == Case::LevelUp { expected[0].level = 101; }
    if group { expected[1].level = 102; }
    let mut states = Vec::new();
    let mut starts = Vec::new();
    let req = match case {
        Case::MissingClear | Case::ExpOnly | Case::LevelUp => departure(&party, 102, 2010201),
        Case::Ordinary => request(103, 2010301),
        Case::Group => request(101, 2010101),
        Case::RefusedBeforeSend => request(101, 2010101),
        _ => departure(&party, 101, 2010101),
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    let mut permit = Some(shared.account.account_gate.acquire(100).await);
    let entry = delegate.handle_party_enter_dungeon(req, &mut permit);
    tokio::pin!(entry);
    let mut presence = 0;
    let mut traffic = Vec::new();
    let success = ordinary || matches!(case, Case::Accepted | Case::ExpOnly | Case::LevelUp);
    let mut response = None;
    loop {
        let data = if response.is_some() {
            let Ok(data) = rx.try_recv() else { break };
            data
        } else {
            tokio::select! {
                result = &mut entry => { response = Some(result); continue; }
                data = rx.recv() => data.unwrap(),
            }
        };
        let frame = try_extract_frame(&mut BytesMut::from(data.as_ref())).unwrap().unwrap();
        let mut serial = frame.serial;
        let mut source = None;
        let mut message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
        if let MessageType::GatewayInternalForwardToServerReq(forward) = message {
            source = Some((forward.target_service_id, forward.target_instance_id));
            let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice())).unwrap().unwrap();
            serial = inner.serial;
            message = decode_message(inner.msg_id as u32, &inner.payload).unwrap();
        }
        let result: MessageType = match message {
            MessageType::TownInternalTownSameScenePlayersReq(req) => {
                assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                assert_eq!(req.target_player_ids, if group { vec![200] } else { vec![] });
                presence += 1;
                if presence == 3 {
                    assert!(script.admission.lock().unwrap().is_some());
                    if case == Case::ReboundTown {
                        shared.domain.town.bind_town_session(7, 3);
                    } else if case == Case::Reselected {
                        let same = shared.account.character_for_session(7).unwrap();
                        shared.account.seed_selection_for_test(100, 7, (*same).clone());
                    }
                }
                TownSameScenePlayersResp { same_scene_player_ids: req.target_player_ids, ..Default::default() }.into()
            }
            MessageType::TownInternalTownScenePlayersReq(_) => {
                assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                assert_eq!(presence, 2);
                if case == Case::JoinedDuringTown {
                    join_second(shared, &party);
                }
                let ids = if group { vec![100, 200] } else { vec![100] };
                TownScenePlayersResp {
                    scene: Some(SceneInfo { map_id: 1001, ..Default::default() }),
                    enter_ids: vec![2; ids.len()], accepted_enter_ids: vec![2; ids.len()],
                    players: ids.iter().map(|&player_id| TownPlayerInfo { player_id, movement: Some(Default::default()), ..Default::default() }).collect(),
                    player_ids: ids,
                    ..Default::default()
                }.into()
            }
            MessageType::GatewayInternalBindServiceReq(req) => {
                assert_eq!(req.service_id, SERVICE_ID_BATTLE);
                assert!(script.admission.lock().unwrap().is_none());
                if req.session_id == 7 {
                    assert_eq!(req.target_instance_id, -1);
                    traffic.push("prebind");
                } else {
                    assert!(group);
                    assert_eq!((req.session_id, req.target_instance_id), (8, 4));
                    traffic.push("bind");
                }
                let reserved = shared.domain.party.inspect_party(party.party_id).unwrap();
                assert_eq!(reserved.revision, party.revision + 1);
                assert_eq!(reserved.members, party.members);
                BindServiceResp { session_id: req.session_id, service_id: SERVICE_ID_BATTLE, instance_id: 4, ..Default::default() }.into()
            }
            MessageType::BattleInternalBattleCreateReq(req) => {
                assert!(ordinary);
                assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                assert_eq!((req.battle_id, req.copy_id), (51, if group { 101 } else { 103 }));
                assert_eq!(req.players.len(), expected.len());
                for (spec, member) in req.players.iter().zip(&expected) {
                    assert_eq!((spec.player_id, spec.slot, spec.level), (member.player_id, member.slot, member.level));
                }
                traffic.push("ordinary");
                BattleCreateResp { battle_id: 51, battle_instance_id: 4, ..Default::default() }.into()
            }
            MessageType::BattleInternalBattleCancelReq(req) => {
                assert!(matches!(case, Case::Unknown | Case::WrongReceipt));
                assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                assert_eq!(req.battle_id, 51);
                assert!(shared.domain.party.party_dungeon(51).is_some());
                traffic.push("cancel");
                BattleCancelResp { code: 0 }.into()
            }
            MessageType::TownInternalTownLeaveSceneReq(req) => {
                assert!(success);
                assert!(req.session_id == 7 || (group && req.session_id == 8));
                traffic.push("leave");
                TownLeaveSceneResp::default().into()
            }
            MessageType::GatewayInternalUnbindServiceReq(req) => {
                assert!(req.session_id == 7 || (group && req.session_id == 8));
                assert_eq!(req.service_id, if success { SERVICE_ID_TOWN } else { SERVICE_ID_BATTLE });
                traffic.push("unbind");
                UnbindServiceResp { session_id: req.session_id, service_id: req.service_id, ..Default::default() }.into()
            }
            MessageType::GamePartyStatePush(push) => {
                assert_eq!(push.in_dungeon, success);
                if success {
                    assert_eq!((push.party_id, push.revision), (party.party_id, party.revision + 2));
                    assert_eq!(push.members, expected);
                    states.push(frame.session_id);
                }
                continue;
            }
            MessageType::GamePartyDungeonStartPush(push) => {
                assert_eq!(states.len(), expected.len());
                assert_eq!(push.roster, expected);
                assert_eq!(push.battle_id, 51);
                starts.push(frame.session_id);
                traffic.push("start");
                continue;
            }
            _ => panic!("unexpected entry transport"),
        };
        reply(&shared.session, serial, result, source);
    }
    let result = response.unwrap();
    assert_eq!(read.reads.load(Ordering::SeqCst), expected.len());
    if case == Case::JoinedDuringTown {
        assert_eq!(result.code, 409);
        assert_eq!(presence, 2);
        assert!(traffic.is_empty());
        assert_eq!(script.allocations.load(Ordering::SeqCst), 0);
        assert!(script.admission.lock().unwrap().is_none());
        let current = shared.domain.party.inspect_party(party.party_id).unwrap();
        assert_eq!(current.members.len(), 2);
        assert!(!current.in_dungeon());
        return;
    }
    assert_eq!(script.allocations.load(Ordering::SeqCst), 1);
    assert_eq!(result.code == 0, success, "{case:?}: {}", result.message);
    if success {
        assert_eq!(result.roster, expected);
        assert_eq!(party.members[0].level, 100);
        let published = shared.domain.party.inspect_party(party.party_id).unwrap();
        assert_eq!(published.member_info(), expected);
        assert_eq!(published.revision, party.revision + 2);
        assert_eq!(states, if group { vec![7, 8] } else { vec![7] });
        assert_eq!(starts, states);
        assert!(PersonalOpening::capture(&delegate, &published, &departure(&party, 101, 2010101)).is_err());
    }
    assert_eq!(script.admission.lock().unwrap().is_some(), !ordinary);
    assert_eq!(script.consumed.lock().unwrap().is_some(), !matches!(case,
        Case::Ordinary | Case::Group | Case::MissingClear | Case::ReboundTown | Case::Reselected));
    assert_eq!(presence, if ordinary || case == Case::MissingClear { 2 } else { 3 });
    match case {
        Case::Accepted | Case::ExpOnly | Case::LevelUp => assert_eq!(traffic, ["prebind", "leave", "unbind", "start"]),
        Case::Ordinary => assert_eq!(traffic, ["prebind", "ordinary", "leave", "unbind", "start"]),
        Case::Group => assert_eq!(traffic, ["prebind", "ordinary", "bind", "leave", "unbind", "leave", "unbind", "start", "start"]),
        Case::Unknown | Case::WrongReceipt => assert_eq!(traffic, ["prebind", "cancel", "unbind"]),
        _ => assert_eq!(traffic, ["prebind", "unbind"]),
    }
    assert_eq!(shared.domain.party.inspect_party(party.party_id).unwrap().in_dungeon(), success);
    assert_eq!(shared.domain.party.party_dungeon(51).is_some(), success);
    assert_eq!(shared.domain.town.session_in_town(7), !success);
    if !success {
        assert_eq!(shared.domain.party.lock_route_attempts().instance_for(51, 7), None);
    }
}

#[tokio::test]
async fn every_login_requires_the_hosts_independent_snapshot_before_personal_entry() {
    for case in [Case::Unresolved, Case::WrongSnapshot, Case::Regressed, Case::ExpRegressed, Case::InvalidAuthorization, Case::ReadOnly] {
        let (first, party, script, read) = hosted(case);
        let shared = first.shared.clone();
        shared.pool.close().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(tx);
        let (identity, owner) = ConnectionIdentity::issue_owned(8);
        let fresh = PlayerSessionDelegate::new(8, shared.clone(), identity);
        fresh.bind_fixture_identity(owner);
        *fresh.account_id.lock().unwrap() = Some(100);
        for delegate in [&first, &fresh] {
            if delegate.session_id == 8 {
                shared.account.account_sessions.lock().unwrap().insert(100, 8);
                shared.domain.town.bind_town_session(8, 3);
                shared.account.seed_selection_for_test(100, 8, SelectedCharacter::for_test(original_hero(&shared.tables)));
            }
            let mut permit = Some(shared.account.account_gate.acquire(100).await);
            let original = delegate.selected_character().unwrap();
            let result = tokio::select! {
                value = delegate.handle_party_enter_dungeon(departure(&party, 101, 2010101), &mut permit) => value,
                _ = rx.recv() => panic!("transport before independent readback"),
            };
            assert_eq!((result.code, result.message.as_str()), (503, UNAVAILABLE));
            assert!(rx.is_empty());
            assert!(Arc::ptr_eq(&original, &delegate.selected_character().unwrap()));
            assert_eq!(shared.domain.party.inspect_party(party.party_id).as_ref(), Some(&party));
        }
        assert_eq!(read.reads.load(Ordering::SeqCst), if case == Case::ReadOnly { 0 } else { 2 });
        assert_eq!(script.allocations.load(Ordering::SeqCst), 0);
        assert!(script.admission.lock().unwrap().is_none());
        assert!(script.consumed.lock().unwrap().is_none());
    }
}

#[tokio::test]
async fn ordinary_reload_requires_independent_agreement_and_cannot_reclaim_a_freeze() {
    for case in [Case::Accepted, Case::WrongSnapshot, Case::Unresolved] {
        let (delegate, _, _, read) = hosted(case);
        let shared = &delegate.shared;
        shared.pool.close().await;
        let owner = shared.account.ready_selection_ref_for_session(7).unwrap();
        let sql = (*delegate.selected_character().unwrap()).clone().into_snapshot(100);
        let restored = delegate.reload_selection_fixture(owner, sql.clone()).await;
        assert_eq!(restored, case == Case::Accepted);
        assert_eq!(delegate.selected_character().is_some(), restored);
        if restored {
            assert!(shared.account.selections.lock().unwrap().require_reload(owner));
        }
        assert!(!delegate.reload_selection_fixture(owner, sql).await);
        assert!(delegate.selected_character().is_none());
        assert_eq!(read.reads.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn growth_can_unlock_only_the_current_branch_at_its_configured_threshold() {
    let tables = Arc::new(repository_profession_tables());
    let profession = ProfessionId(11);
    let mut hero = original_hero(&tables);
    hero.profession_id = profession.0;
    hero.skill_slots = tables.default_hotbar_full(profession).unwrap();
    hero.level = 1;
    let prior = SelectedCharacter::for_test(hero);
    let mut latest = prior.clone();
    latest.character.level = 20;
    let completions = std::collections::HashSet::from([tables.profession_skill_completion_key(profession).unwrap().clone()]);
    let qualification = crate::tables::TransferQualification {
        base_class: crate::tables::CharacterClassId(1), current_profession: profession,
        level: latest.character.level, confirmed_completions: &completions,
    };
    latest.profession_skill_authorization = crate::repository::skills::confirmed_authorization(&tables, &qualification);
    assert_ne!(latest.profession_skill_authorization, prior.profession_skill_authorization);
    let (delegate, _, _, _) = hosted_snapshot(Case::Accepted, tables, latest.clone());
    let shared = &delegate.shared;
    shared.pool.close().await;
    shared.account.seed_selection_for_test(100, 7, prior.clone());
    let party = {
        let mut parties = shared.domain.party.party_authority.lock().unwrap();
        parties.remove_member(100).unwrap();
        parties.create("Branch".into(), party_member(100, &prior.character)).unwrap()
    };
    let owner = shared.account.ready_selection_ref_for_session(7).unwrap();
    let original = delegate.selected_character().unwrap();
    let route = route(&delegate, &party, &departure(&party, 101, 2010101)).await.unwrap().unwrap();
    assert_eq!(route.seat.selection, owner);
    assert_eq!(*route.seat.selected, latest);
    assert_eq!(route.spec.profession_skill_authorization.as_ref(), Some(&latest.profession_skill_authorization));
    assert_eq!(*original, prior);
}

#[tokio::test]
async fn delayed_party_state_or_invalid_departure_never_downgrades_to_group_create() {
    let (delegate, party, script, read) = hosted(Case::Accepted);
    let shared = &delegate.shared;
    shared.pool.close().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(tx);
    let mut permit = Some(shared.account.account_gate.acquire(100).await);
    let original = departure(&party, 101, 2010101);
    let mut invalid = vec![departure(&party, 103, 2010301)];
    for (id, revision, character) in [
        (0, party.revision, 71), (party.party_id, 0, 71),
        (party.party_id, party.revision + 1, 71), (party.party_id, party.revision, 0),
        (party.party_id, party.revision, 72),
    ] {
        let mut req = original.clone();
        let intent = req.mainline_departure.as_mut().unwrap();
        intent.party_id = id;
        intent.party_revision = revision;
        intent.character_id = character;
        invalid.push(req);
    }
    for req in invalid {
        let result = delegate.handle_party_enter_dungeon(req, &mut permit).await;
        assert_eq!(result.code, 409);
    }
    join_second(shared, &party);
    // The client still sees the previous solo 1421. Even a fresh group revision
    // cannot make this explicit personal intent an ordinary multiplayer request.
    let pair = shared.domain.party.inspect_party(party.party_id).unwrap();
    for req in [original.clone(), departure(&pair, 101, 2010101)] {
        let result = tokio::select! {
            value = delegate.handle_party_enter_dungeon(req, &mut permit) => value,
            _ = rx.recv() => panic!("personal intent downgraded to group traffic"),
        };
        assert_eq!(result.code, 409);
    }
    let replacement = {
        let mut parties = shared.domain.party.party_authority.lock().unwrap();
        parties.remove_member(100).unwrap();
        parties.create("Replacement".into(), party_member(100, &original_hero(&shared.tables))).unwrap()
    };
    assert_ne!(replacement.party_id, party.party_id);
    assert_eq!(replacement.revision, party.revision);
    assert_eq!(delegate.handle_party_enter_dungeon(original, &mut permit).await.code, 409);
    assert!(rx.is_empty());
    assert_eq!(read.reads.load(Ordering::SeqCst), 0);
    assert_eq!(script.allocations.load(Ordering::SeqCst), 0);
    assert!(script.admission.lock().unwrap().is_none());
}

fn join_second(shared: &GameShared, party: &PartySnapshot) {
    let mut other = original_hero(&shared.tables);
    other.character_id = 72;
    other.name = "Other".into();
    shared.account.account_sessions.lock().unwrap().insert(200, 8);
    shared.domain.town.bind_town_session(8, 3);
    shared.account.seed_selection_for_test(200, 8, SelectedCharacter::for_test(other.clone()));
    let mut parties = shared.domain.party.party_authority.lock().unwrap();
    let now = Instant::now();
    parties.invite(100, 200, now).unwrap();
    parties.respond(200, 100, party.party_id, true, party_member(200, &other), now).unwrap().unwrap();
}

#[tokio::test]
async fn late_growth_read_cannot_overwrite_a_new_arc_generation_or_frozen_selection() {
    for change in ["same generation", "reselection", "frozen"] {
        let (delegate, party, script, read) = hosted(Case::LevelUp);
        let shared = &delegate.shared;
        shared.pool.close().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(tx);
        let (resume, wait) = oneshot::channel();
        *read.suspend.lock().unwrap() = Some(wait);
        let mut permit = Some(shared.account.account_gate.acquire(100).await);
        let entry = delegate.handle_party_enter_dungeon(departure(&party, 102, 2010201), &mut permit);
        tokio::pin!(entry);
        tokio::select! {
            biased;
            _ = &mut entry => panic!("readback did not suspend"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(read.reads.load(Ordering::SeqCst), 1);
        let owner = shared.account.ready_selection_ref_for_session(7).unwrap();
        let prior = delegate.selected_character().unwrap();
        match change {
            "same generation" => assert!(shared.account.selections.lock().unwrap().confirm(
                owner, &prior, |selected| selected.character.name = "Newer".into(),
            )),
            "reselection" => shared.account.seed_selection_for_test(100, 7, (*prior).clone()),
            _ => assert!(shared.account.selections.lock().unwrap().require_reload(owner)),
        }
        let current = delegate.selected_character();
        resume.send(()).unwrap();
        let result = tokio::select! {
            value = &mut entry => value,
            _ = rx.recv() => panic!("stale growth reached Town"),
        };
        assert_ne!(result.code, 0);
        assert!(rx.is_empty());
        assert_eq!(script.allocations.load(Ordering::SeqCst), 0);
        assert_eq!(prior.character.level, 100);
        match current {
            Some(value) => assert!(Arc::ptr_eq(&value, &delegate.selected_character().unwrap())),
            None => {
                assert!(delegate.selected_character().is_none());
                let response = delegate.handle_read_selected_character(protocol::game::ReadSelectedCharacterReq {
                    character_id: 71,
                }).await;
                assert_eq!(response.code, 412);
                assert!(delegate.selected_character().is_none());
            }
        }
    }
}

#[tokio::test]
async fn ordinary_solo_and_group_freeze_verified_levels_for_every_roster() {
    for case in [Case::Ordinary, Case::Group] {
        tokio::time::timeout(Duration::from_secs(5), exercise(case)).await.unwrap();
    }
}

#[tokio::test]
async fn actual_entry_consumes_only_the_bound_opening_and_distinguishes_unsent_from_uncertain() {
    for case in [Case::Accepted, Case::ExpOnly, Case::LevelUp, Case::MissingClear, Case::RefusedBeforeSend, Case::ReboundTown,
        Case::JoinedDuringTown, Case::Reselected, Case::Unknown, Case::WrongReceipt] {
        tokio::time::timeout(Duration::from_secs(5), exercise(case)).await.unwrap();
    }
}
