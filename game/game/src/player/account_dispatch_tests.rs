use std::sync::Arc;
use std::time::Instant;

use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::delegate::BackendDelegate;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use backend_framework::session_delegate::SessionDelegate;
use protocol::game::*;
use protocol::message_map::MessageType;
use protocol::types::CharacterInfo;
use sqlx::postgres::PgPoolOptions;

use super::PlayerSessionDelegate;
use crate::domain::battle::ActivePlayerBattle;
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonRecord, PartyMember, PartyPresence, PartySnapshot,
};
use crate::game_shared::GameShared;

const SESSION: u32 = 42;
const OTHER_SESSION: u32 = 99;
const REPLACEMENT_SESSION: u32 = 101;
const ACCOUNT: i64 = 100;
const OTHER_ACCOUNT: i64 = 200;
const MAX_CHARACTERS: i32 = 4;

async fn closed_pool_shared() -> Arc<GameShared> {
    closed_pool_with_tables(crate::tables::tests::sample_tables()).await
}

async fn closed_pool_with_tables(tables: crate::tables::GameTables) -> Arc<GameShared> {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    pool.close().await;
    GameShared::new(
        pool,
        Arc::new(tables),
        BackendSession::new(SERVICE_ID_GAME, 1),
    )
}

fn player(session_id: u32, shared: Arc<GameShared>) -> PlayerSessionDelegate {
    let (identity, owner) = ConnectionIdentity::issue_owned(session_id);
    let delegate = PlayerSessionDelegate::new(session_id, shared, identity);
    delegate.bind_fixture_identity(owner);
    delegate
}

fn character(character_id: i64) -> CharacterInfo {
    CharacterInfo {
        character_id,
        class_id: 1,
        name: format!("Character{character_id}"),
        ..Default::default()
    }
}

fn occupy(
    delegate: &PlayerSessionDelegate,
    account_id: i64,
    session_id: u32,
    selected: &CharacterInfo,
) {
    *delegate.account_id.lock().unwrap() = Some(account_id);
    delegate
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(account_id, session_id);
    delegate.shared.account.seed_selection_for_test(
        account_id,
        session_id,
        crate::account::SelectedCharacter::for_test(selected.clone()),
    );
}

fn verified(delegate: &PlayerSessionDelegate, player_id: i64) -> super::VerifiedLogin<'_> {
    super::VerifiedLogin {
        player_id,
        nickname: "Alice".to_string(),
        attempt: delegate.shared.account.login_orders.begin("alice"),
    }
}

fn captain_party(shared: &Arc<GameShared>) -> (Arc<PlayerSessionDelegate>, PartySnapshot) {
    let captain = Arc::new(player(SESSION, shared.clone()));
    occupy(&captain, ACCOUNT, SESSION, &character(11));
    let teammate = player(OTHER_SESSION, shared.clone());
    occupy(&teammate, OTHER_ACCOUNT, OTHER_SESSION, &character(22));
    let presence = PartyPresence {
        participants: vec![(ACCOUNT, SESSION), (OTHER_ACCOUNT, OTHER_SESSION)],
        town_instance_id: 3,
    };
    for &(_, sid) in &presence.participants {
        shared
            .domain
            .town
            .bind_town_session(sid, presence.town_instance_id);
    }
    let member = |delegate: &PlayerSessionDelegate| {
        let selected = &delegate.selected_character().unwrap().character;
        PartyMember {
            player_id: delegate.account_id().unwrap(),
            character_id: selected.character_id,
            name: selected.name.clone(),
            class_id: selected.class_id,
            profession_id: 1,
            level: 10,
            online: true,
        }
    };
    let now = Instant::now();
    let party = shared
        .create_party("Handoff".into(), member(&captain), &presence)
        .unwrap();
    let invite = shared
        .invite_to_party(member(&captain), OTHER_ACCOUNT, &party, &presence, now)
        .unwrap();
    let party = shared
        .respond_party_invitation(
            OTHER_SESSION,
            invite,
            invite.invitation_id,
            true,
            member(&teammate),
            &party,
            Some(&presence),
            now,
        )
        .unwrap()
        .unwrap();
    assert_eq!(party.leader_player_id, ACCOUNT);
    (captain, party)
}

fn assert_captain_handoff(shared: &GameShared, initial: &PartySnapshot) {
    let mut expected = initial.clone();
    expected.members[0].online = false;
    expected.leader_player_id = OTHER_ACCOUNT;
    expected.revision += 1;
    assert_eq!(
        shared.domain.party.party_for_player(ACCOUNT),
        Some(expected)
    );
    assert_eq!(shared.account.session_for_player(ACCOUNT), None);
    assert_eq!(
        shared.account.session_for_player(OTHER_ACCOUNT),
        Some(OTHER_SESSION)
    );
    assert_eq!(
        shared.domain.town.session_in_town(OTHER_SESSION),
        !initial.in_dungeon()
    );
}

fn original_query() -> MainlineQueryReq {
    MainlineQueryReq { character_id: 11, operation_id: Some(71), rule_version: Some(9) }
}

fn mainline_write() -> MainlineWriteReq {
    MainlineWriteReq {
        character_id: 11, operation_id: 71, rule_version: 9,
        action: Some(mainline_write_req::Action::ClearTracking(MainlineEmpty {})),
    }
}

fn handled_requests() -> Vec<MessageType> {
    vec![
        MessageType::GameFetchCharacterListReq(FetchCharacterListReq::default()),
        MessageType::GameCreateCharacterReq(CreateCharacterReq::default()),
        MessageType::GameSelectCharacterReq(SelectCharacterReq::default()),
        MessageType::GameReadSelectedCharacterReq(ReadSelectedCharacterReq::default()),
        MessageType::GameDuelInviteReq(DuelInviteReq::default()),
        MessageType::GameDuelRespondReq(DuelRespondReq::default()),
        MessageType::GamePartyCreateReq(PartyCreateReq::default()),
        MessageType::GamePartyInviteReq(PartyInviteReq::default()),
        MessageType::GamePartyRespondReq(PartyRespondReq::default()),
        MessageType::GamePartyLeaveReq(PartyLeaveReq {
            intent: -7,
            party_id: 91,
            party_revision: 13,
            battle_id: 42,
            party_dungeon_id: 51,
        }),
        MessageType::GamePartyKickReq(PartyKickReq::default()),
        MessageType::GamePartyBrowseReq(PartyBrowseReq::default()),
        MessageType::GamePartyInspectReq(PartyInspectReq::default()),
        MessageType::GamePartyNearbyReq(PartyNearbyReq::default()),
        MessageType::GamePartyJoinReq(PartyJoinReq::default()),
        MessageType::GamePartyJoinRespondReq(PartyJoinRespondReq::default()),
        MessageType::GamePartyTransferCaptainReq(PartyTransferCaptainReq::default()),
        MessageType::GamePartyEnterDungeonReq(PartyEnterDungeonReq::default()),
        MessageType::GameEnterSceneReq(EnterSceneReq {
            enter_id: 1,
            ..Default::default()
        }),
        MessageType::GameLeaveSceneReq(LeaveSceneReq::default()),
        MessageType::GameFashionWearReq(FashionWearReq {
            character_id: 11,
            outfit: Some(protocol::types::FashionOutfit::default()),
        }),
        MessageType::GameWeaponSelectReq(WeaponSelectReq::default()),
        MessageType::GameSkillSlotsSyncReq(SkillSlotsSyncReq::default()),
        MessageType::GamePetSyncReq(PetSyncReq::default()),
        MessageType::GameProfessionChangeReq(ProfessionChangeReq::default()),
        MessageType::GameStoryCompleteReq(StoryCompleteReq::default()),
        original_query().into(),
        mainline_write().into(),
    ]
}

fn account_operations() -> Vec<MessageType> {
    vec![
        original_query().into(),
        mainline_write().into(),
        MessageType::GameStoryCompleteReq(StoryCompleteReq::default()),
        MessageType::GameFetchCharacterListReq(FetchCharacterListReq::default()),
        MessageType::GameCreateCharacterReq(CreateCharacterReq::default()),
        MessageType::GameSelectCharacterReq(SelectCharacterReq::default()),
        MessageType::GameReadSelectedCharacterReq(ReadSelectedCharacterReq::default()),
        MessageType::GameFashionWearReq(FashionWearReq {
            character_id: 11,
            outfit: Some(protocol::types::FashionOutfit::default()),
        }),
        MessageType::GameWeaponSelectReq(WeaponSelectReq::default()),
        MessageType::GameSkillSlotsSyncReq(SkillSlotsSyncReq::default()),
        MessageType::GamePetSyncReq(PetSyncReq::default()),
        MessageType::GameProfessionChangeReq(ProfessionChangeReq::default()),
    ]
}

fn resp_code(msg: &MessageType) -> i32 {
    match msg {
        MessageType::GameFetchCharacterListResp(r) => r.code,
        MessageType::GameCreateCharacterResp(r) => r.code,
        MessageType::GameSelectCharacterResp(r) => r.code,
        MessageType::GameReadSelectedCharacterResp(r) => r.code,
        MessageType::GameDuelInviteResp(r) => r.code,
        MessageType::GameDuelRespondResp(r) => r.code,
        MessageType::GamePartyCreateResp(r) => r.code,
        MessageType::GamePartyInviteResp(r) => r.code,
        MessageType::GamePartyRespondResp(r) => r.code,
        MessageType::GamePartyLeaveResp(r) => {
            assert_eq!(
                (
                    r.intent,
                    r.party_id,
                    r.party_revision,
                    r.battle_id,
                    r.party_dungeon_id
                ),
                (-7, 91, 13, 42, 51)
            );
            r.code
        }
        MessageType::GamePartyKickResp(r) => r.code,
        MessageType::GamePartyBrowseResp(r) => r.code,
        MessageType::GamePartyInspectResp(r) => r.code,
        MessageType::GamePartyNearbyResp(r) => r.code,
        MessageType::GamePartyJoinResp(r) => r.code,
        MessageType::GamePartyJoinRespondResp(r) => r.code,
        MessageType::GamePartyTransferCaptainResp(r) => r.code,
        MessageType::GamePartyEnterDungeonResp(r) => r.code,
        MessageType::GameEnterSceneResp(r) => r.code,
        MessageType::GameLeaveSceneResp(r) => r.code,
        MessageType::GameFashionWearResp(r) => r.code,
        MessageType::GameWeaponSelectResp(r) => r.code,
        MessageType::GameSkillSlotsSyncResp(r) => r.code,
        MessageType::GamePetSyncResp(r) => r.code,
        MessageType::GameProfessionChangeResp(r) => r.code,
        MessageType::GameStoryCompleteResp(r) => r.code,
        MessageType::GameMainlineQueryResp(r) => r.code,
        MessageType::GameMainlineWriteResp(r) => r.code,
        _ => panic!("unexpected response variant"),
    }
}

#[tokio::test]
async fn mainline_dispatch_rejects_unbound_wrong_owner_and_missing_authority() {
    use protocol::types::CommitStatus;
    let tables = crate::tables::tests::repository_profession_tables();
    let version = tables.mainline().rule_version().0.get();
    let shared = closed_pool_with_tables(tables).await;
    let delegate = player(SESSION, shared.clone());
    let view = MainlineQueryReq { character_id: 11, ..Default::default() };
    let write = MainlineWriteReq { rule_version: version, ..mainline_write() };
    for (selected, read_code, write_code) in [(None, 401, 401), (Some(22), 2, 2), (Some(11), 409, -1)] {
        if let Some(id) = selected {
            occupy(&delegate, ACCOUNT, SESSION, &character(id));
        }
        let MessageType::GameMainlineQueryResp(read) = delegate.on_client_request(view.clone().into()).await.unwrap()
        else { panic!("missing mainline query response") };
        assert_eq!((read.code, read.character_id, read.operation_id, read.rule_version), (read_code, 11, None, version));
        assert!(read.view.is_none());
        let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(write.clone().into()).await.unwrap()
        else { panic!("missing mainline write response") };
        assert_eq!((reply.code, reply.character_id, reply.operation_id, reply.rule_version), (write_code, 11, 71, version));
        assert_eq!(reply.commit_status, CommitStatus::Rejected as i32);
        assert!(reply.view.is_none());
        if write_code == 2 {
            assert_eq!(read.outcome, Some(mainline_query_resp::Outcome::Rejection(MainlineRejection::WrongCharacter as i32)));
            assert_eq!(reply.outcome, Some(mainline_write_resp::Outcome::Rejection(MainlineRejection::WrongCharacter as i32)));
        } else {
            assert!(read.outcome.is_none() && reply.outcome.is_none());
        }
        assert!(!shared.account.account_gate.has_slot(ACCOUNT));
    }

    // Recovery reaches the closed Game pool even with no publication or curve.
    // A storage error is not evidence of absence or a terminal rejection.
    let MessageType::GameMainlineQueryResp(original) = delegate.on_client_request(original_query().into()).await.unwrap()
    else { panic!("missing original query response") };
    assert_eq!((original.code, original.character_id, original.operation_id, original.rule_version), (409, 11, Some(71), 9));
    assert!(original.view.is_none() && original.outcome.is_none());
    shared.account.account_sessions.lock().unwrap().insert(ACCOUNT, OTHER_SESSION);
    let MessageType::GameMainlineQueryResp(replaced) = delegate.on_client_request(view.into()).await.unwrap()
    else { panic!("missing replaced query response") };
    assert_eq!((replaced.code, replaced.rule_version), (401, version));
    assert!(replaced.view.is_none() && replaced.outcome.is_none());
}

#[tokio::test]
async fn mainline_queued_requests_reject_same_character_new_selection_generation() {
    let shared = closed_pool_shared().await;
    let delegate = Arc::new(player(SESSION, shared.clone()));
    occupy(&delegate, ACCOUNT, SESSION, &character(11));
    let permit = shared.account.account_gate.acquire(ACCOUNT).await;
    let mut joins = Vec::new();
    for request in [MessageType::from(original_query()), mainline_write().into()] {
        let queued = delegate.clone();
        joins.push(tokio::spawn(async move { queued.on_client_request(request).await }));
    }
    shared.account.account_gate.wait_until_waiting(ACCOUNT, joins.len()).await;
    occupy(&delegate, ACCOUNT, SESSION, &character(11));
    drop(permit);
    for join in joins {
        assert_eq!(resp_code(&join.await.unwrap().unwrap()), 401);
    }
    assert_eq!(delegate.handler_entries(), 0);
}

async fn abort_join(join: tokio::task::JoinHandle<anyhow::Result<MessageType>>) {
    join.abort();
    let _ = join.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_all_handled_non_login_register_requests_cannot_dispatch_while_permit_held() {
    let requests = handled_requests();
    assert_eq!(requests.len(), 28);
    let shared = closed_pool_shared().await;
    let delegate = Arc::new(player(SESSION, shared.clone()));
    occupy(&delegate, ACCOUNT, SESSION, &character(11));
    let permit = shared.account.account_gate.acquire(ACCOUNT).await;
    let mut joins = Vec::new();
    for req in requests.clone() {
        let d = delegate.clone();
        joins.push(tokio::spawn(async move { d.on_client_request(req).await }));
    }
    shared
        .account
        .account_gate
        .wait_until_waiting(ACCOUNT, requests.len())
        .await;
    assert_eq!(delegate.handler_entries(), 0);
    for join in joins {
        abort_join(join).await;
    }
    assert_eq!(shared.account.account_gate.waiting_count(ACCOUNT), 0);
    assert_eq!(delegate.handler_entries(), 0);
    drop(permit);
    assert!(!shared.account.account_gate.has_slot(ACCOUNT));

    // Each branch uses its own fixture so a later request cannot inherit a
    // mutated captured character. Requests are aborted at the gate so town/SQL
    // handlers never run; this is admission evidence only.
    for (i, req) in requests.into_iter().enumerate() {
        let sid = SESSION + 1 + i as u32;
        let acc = ACCOUNT + 1 + i as i64;
        let d = Arc::new(player(sid, shared.clone()));
        occupy(&d, acc, sid, &character(11));
        let permit = shared.account.account_gate.acquire(acc).await;
        let queued = d.clone();
        let join = tokio::spawn(async move { queued.on_client_request(req).await });
        shared.account.account_gate.wait_until_waiting(acc, 1).await;
        assert_eq!(d.handler_entries(), 0);
        assert_eq!(
            d.selected_character().map(|c| c.character.character_id),
            Some(11)
        );
        abort_join(join).await;
        assert_eq!(shared.account.account_gate.waiting_count(acc), 0);
        drop(permit);
        assert!(!shared.account.account_gate.has_slot(acc));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_account_operations_return_replaced_401_without_sql_on_closed_pool() {
    let requests = account_operations();
    assert_eq!(requests.len(), 12);
    let shared = closed_pool_shared().await;
    let delegate = Arc::new(player(SESSION, shared.clone()));
    occupy(&delegate, ACCOUNT, SESSION, &character(11));
    let permit = shared.account.account_gate.acquire(ACCOUNT).await;
    let mut joins = Vec::new();
    for req in requests {
        let d = delegate.clone();
        joins.push(tokio::spawn(async move { d.on_client_request(req).await }));
    }
    shared
        .account
        .account_gate
        .wait_until_waiting(ACCOUNT, joins.len())
        .await;
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(ACCOUNT, OTHER_SESSION);
    drop(permit);
    for join in joins {
        let resp = join.await.unwrap().unwrap();
        assert_eq!(
            resp_code(&resp),
            401,
            "replaced queued write must not hit PoolClosed"
        );
        match resp {
            MessageType::GameMainlineQueryResp(r) => {
                assert_eq!((r.character_id, r.operation_id, r.rule_version), (11, Some(71), 9));
                assert!(r.outcome.is_none() && r.view.is_none());
            }
            MessageType::GameMainlineWriteResp(r) => {
                assert_eq!((r.character_id, r.operation_id, r.rule_version), (11, 71, 9));
                assert_eq!(r.commit_status, protocol::types::CommitStatus::Rejected as i32);
                assert!(r.outcome.is_none() && r.view.is_none());
            }
            MessageType::GameCreateCharacterResp(r) => {
                assert_eq!(
                    r.commit_status,
                    protocol::types::CommitStatus::Rejected as i32
                );
                assert_eq!(r.player_id, 0);
                assert!(r.summary.is_none());
            }
            MessageType::GameFetchCharacterListResp(r) => assert!(r.roster.is_none()),
            MessageType::GameReadSelectedCharacterResp(r) => assert!(r.snapshot.is_none()),
            MessageType::GameSelectCharacterResp(r) => {
                assert_eq!(
                    r.result,
                    protocol::types::SelectionResult::ResyncRequired as i32
                );
                assert!(r.snapshot.is_none() && r.party.is_none() && r.rejoin.is_none());
            }
            MessageType::GameFashionWearResp(r) => {
                assert_eq!(
                    r.commit_status,
                    protocol::types::CommitStatus::Rejected as i32
                );
                assert!(r.wardrobe.is_none());
            }
            _ => {}
        }
    }
    assert_eq!(delegate.handler_entries(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_write_then_replacement_then_read_preserve_storage_order() {
    let shared = closed_pool_shared().await;
    let original = Arc::new(player(SESSION, shared.clone()));
    occupy(&original, ACCOUNT, SESSION, &character(11));
    let seam = original.install_storage_seam();
    let writer = original.clone();
    let write = tokio::spawn(async move {
        writer
            .on_client_request(MessageType::GameFashionWearReq(FashionWearReq {
                character_id: 11,
                outfit: Some(protocol::types::FashionOutfit::default()),
            }))
            .await
    });
    seam.accepted.await.unwrap();
    let replacement = player(OTHER_SESSION, shared.clone());
    let mut login = tokio::spawn(async move {
        replacement
            .complete_authenticated_login(verified(&replacement, ACCOUNT), MAX_CHARACTERS)
            .await
    });
    // Seam still held. After: observe this account's gate wait event first.
    // Before (login not gated): JoinHandle completes here — that panic is the
    // defect assertion, not wait_until_waiting's diagnostic timeout.
    tokio::select! {
        biased;
        _ = shared.account.account_gate.wait_until_n_waiting(ACCOUNT, 1) => {}
        login_resp = &mut login => {
            panic!(
                "replacement login bound before accepted write finished: code={}",
                login_resp.unwrap().code
            );
        }
    }
    assert!(
        shared.account.account_gate.waiting_count(ACCOUNT) >= 1,
        "replacement must still be waiting the gate when the accepted write resumes"
    );
    seam.go.send(()).unwrap();
    seam.done.await.unwrap();
    let write_resp = write.await.unwrap().unwrap();
    assert_eq!(resp_code(&write_resp), -1);
    let login_resp = login.await.unwrap();
    assert_eq!(login_resp.code, 0);
    assert_eq!(
        shared.account.session_for_player(ACCOUNT),
        Some(OTHER_SESSION)
    );
    let reader = player(OTHER_SESSION, shared.clone());
    *reader.account_id.lock().unwrap() = Some(ACCOUNT);
    let list = reader
        .on_client_request(MessageType::GameFetchCharacterListReq(
            FetchCharacterListReq::default(),
        ))
        .await
        .unwrap();
    assert_eq!(resp_code(&list), -1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_before_handler_rejects_storage_and_purges_original_cache() {
    let shared = closed_pool_shared().await;
    let (original, initial) = captain_party(&shared);
    let seam = original.install_storage_seam();
    let writer = original.clone();
    let write = tokio::spawn(async move {
        writer
            .on_client_request(MessageType::GameFashionWearReq(FashionWearReq {
                character_id: 11,
                outfit: Some(protocol::types::FashionOutfit::default()),
            }))
            .await
    });
    seam.accepted.await.unwrap();
    original.revoke_identity();
    original.on_stop().await;
    assert_eq!(
        shared.account.session_for_player(ACCOUNT),
        Some(SESSION),
        "on_stop must not wait the gate or steal the accepted mapping"
    );
    seam.go.send(()).unwrap();
    seam.done.await.unwrap();
    let write_resp = write.await.unwrap().unwrap();
    // 邮箱已接纳，处理函数尚未运行。原会话被撤销后不得进入存储层。
    assert!(matches!(write_resp,MessageType::GameFashionWearResp(resp)
        if resp.code==401 && resp.commit_status==protocol::types::CommitStatus::Rejected as i32
            && resp.wardrobe.is_none()));
    assert_captain_handoff(&shared, &initial);
    shared.on_session_offline(SESSION);
    assert_captain_handoff(&shared, &initial);
    assert!(shared.account.character_for_session(SESSION).is_none());
    assert!(original.selected_character().is_none());
}

#[tokio::test]
async fn revoked_captain_dispatch_and_offline_callback_hand_off_once_in_either_order() {
    for callback_first in [false, true] {
        let shared = closed_pool_shared().await;
        let (captain, initial) = captain_party(&shared);
        let permit = shared.account.account_gate.acquire(ACCOUNT).await;
        let queued = captain.clone();
        let request = tokio::spawn(async move {
            queued
                .on_client_request(MessageType::GameFashionWearReq(FashionWearReq {
                    character_id: 11,
                    outfit: Some(protocol::types::FashionOutfit::default()),
                }))
                .await
        });
        shared
            .account
            .account_gate
            .wait_until_waiting(ACCOUNT, 1)
            .await;
        captain.revoke_identity();
        if callback_first {
            shared.on_session_offline(SESSION);
            assert_captain_handoff(&shared, &initial);
        }
        drop(permit);
        assert_eq!(resp_code(&request.await.unwrap().unwrap()), 401);
        assert_eq!(captain.handler_entries(), 0);
        assert_captain_handoff(&shared, &initial);
        assert!(!shared.domain.town.session_in_town(SESSION));
        assert!(shared.account.character_for_session(SESSION).is_none());
        assert!(captain.selected_character().is_none());
        if !callback_first {
            shared.on_session_offline(SESSION);
        }
        captain.on_stop().await;
        assert_captain_handoff(&shared, &initial);
    }
}

#[tokio::test]
async fn captain_stop_before_offline_retains_slot_and_late_callback_spares_returning_member() {
    let shared = closed_pool_shared().await;
    let (captain, initial) = captain_party(&shared);
    let initial = shared
        .set_party_dungeon(initial.party_id, ACCOUNT, true)
        .unwrap();
    let mut members = Vec::new();
    for member in &initial.members {
        let sid = shared.account.session_for_player(member.player_id).unwrap();
        shared.domain.town.clear_town_session(sid);
        shared.domain.battle.bind_battle_session(sid, 71, 4);
        shared.domain.battle.bind_player_battle(
            member.player_id,
            ActivePlayerBattle {
                duel_seat: None,
                battle_id: 71,
                battle_instance_id: 4,
                room_id: 20017,
                character_id: member.character_id,
                class_ids: vec![1, 1],
            },
        );
        members.push(PartyDungeonMemberReturn {
            player_id: member.player_id,
            session_id: sid,
            town_instance_id: 3,
            enter_id: 1,
            return_enter_id: 2,
            standing_return: None,
            scene: Default::default(),
            movement: Default::default(),
        });
    }
    shared
        .domain
        .party
        .register_party_dungeon(PartyDungeonRecord {
            reservation_id: initial.reservation_id.unwrap(),
            battle_id: 71,
            battle_instance_id: 4,
            copy_id: 17,
            room_id: 20017,
            party_dungeon_id: 902,
            members,
        })
        .unwrap();
    captain.revoke_identity();
    captain.on_stop().await;
    assert_captain_handoff(&shared, &initial);
    assert!(!shared.domain.battle.session_in_battle(SESSION));
    assert!(
        shared
            .domain
            .battle
            .active_battle_for_player(ACCOUNT)
            .is_none()
    );
    assert!(
        shared
            .domain
            .battle
            .session_battle_matches(OTHER_SESSION, 71, 4)
    );
    assert_eq!(
        shared
            .domain
            .battle
            .active_battle_for_player(OTHER_ACCOUNT)
            .unwrap()
            .battle_id,
        71
    );
    assert_eq!(
        shared.domain.party.party_dungeon(71).unwrap().members.len(),
        2
    );
    assert!(shared.account.character_for_session(SESSION).is_none());

    shared.bind_account(REPLACEMENT_SESSION, ACCOUNT).await;
    shared.account.seed_selection_for_test(
        ACCOUNT,
        REPLACEMENT_SESSION,
        crate::account::SelectedCharacter::for_test(character(11)),
    );
    shared.domain.town.bind_town_session(REPLACEMENT_SESSION, 3);
    let returned = shared
        .confirm_party_member_session(ACCOUNT, REPLACEMENT_SESSION, 11)
        .unwrap()
        .unwrap();
    assert!(returned.members[0].online);
    assert_eq!(returned.leader_player_id, OTHER_ACCOUNT);
    shared.on_session_offline(SESSION);
    captain.on_stop().await;
    assert_eq!(
        shared.account.session_for_player(ACCOUNT),
        Some(REPLACEMENT_SESSION)
    );
    assert_eq!(
        shared.domain.party.party_for_player(ACCOUNT),
        Some(returned)
    );
    assert!(shared.domain.town.session_in_town(REPLACEMENT_SESSION));
    assert_eq!(
        shared
            .account
            .character_for_session(REPLACEMENT_SESSION)
            .map(|v| v.character.clone()),
        Some(character(11))
    );
}

#[tokio::test]
async fn direct_replacement_keeps_online_captain_despite_late_old_session_cleanup() {
    let shared = closed_pool_shared().await;
    let (captain, initial) = captain_party(&shared);
    let replacement = player(REPLACEMENT_SESSION, shared.clone());
    let login = replacement
        .complete_authenticated_login(verified(&replacement, ACCOUNT), MAX_CHARACTERS)
        .await;
    assert_eq!(login.code, 0);
    assert_eq!(
        shared.domain.party.party_for_player(ACCOUNT).as_ref(),
        Some(&initial)
    );
    assert!(!shared.domain.town.session_in_town(SESSION));
    assert!(shared.account.character_for_session(SESSION).is_none());

    captain.revoke_identity();
    shared.on_session_offline(SESSION);
    captain.on_stop().await;
    assert_eq!(
        shared.account.session_for_player(ACCOUNT),
        Some(REPLACEMENT_SESSION)
    );
    assert_eq!(shared.domain.party.party_for_player(ACCOUNT), Some(initial));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn captured_selection_rejects_same_and_different_character_reselection_during_wait() {
    for next_id in [11, 22] {
        let shared = closed_pool_shared().await;
        let delegate = Arc::new(player(SESSION, shared.clone()));
        occupy(&delegate, ACCOUNT, SESSION, &character(11));
        let permit = shared.account.account_gate.acquire(ACCOUNT).await;
        let queued = delegate.clone();
        let join = tokio::spawn(async move {
            queued
                .on_client_request(MessageType::GameFashionWearReq(FashionWearReq {
                    character_id: 11,
                    outfit: Some(protocol::types::FashionOutfit::default()),
                }))
                .await
        });
        shared
            .account
            .account_gate
            .wait_until_waiting(ACCOUNT, 1)
            .await;
        delegate.shared.account.seed_selection_for_test(
            ACCOUNT,
            SESSION,
            crate::account::SelectedCharacter::for_test(character(next_id)),
        );
        drop(permit);
        let resp = join.await.unwrap().unwrap();
        assert_eq!(resp_code(&resp), 401);
        assert_eq!(delegate.handler_entries(), 0);
        assert_eq!(
            delegate
                .selected_character()
                .map(|c| c.character.character_id),
            Some(next_id)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_account_waits_while_other_account_progresses_and_error_releases() {
    let shared = closed_pool_shared().await;
    let blocked = Arc::new(player(SESSION, shared.clone()));
    occupy(&blocked, ACCOUNT, SESSION, &character(11));
    let other = Arc::new(player(OTHER_SESSION, shared.clone()));
    occupy(&other, OTHER_ACCOUNT, OTHER_SESSION, &character(22));
    let permit = shared.account.account_gate.acquire(ACCOUNT).await;
    let waiting = blocked.clone();
    let blocked_join = tokio::spawn(async move {
        waiting
            .on_client_request(MessageType::GameFetchCharacterListReq(
                FetchCharacterListReq::default(),
            ))
            .await
    });
    shared
        .account
        .account_gate
        .wait_until_waiting(ACCOUNT, 1)
        .await;
    let other_resp = other
        .on_client_request(MessageType::GameFetchCharacterListReq(
            FetchCharacterListReq::default(),
        ))
        .await
        .unwrap();
    assert_eq!(resp_code(&other_resp), -1);
    assert_eq!(blocked.handler_entries(), 0);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(ACCOUNT, OTHER_SESSION);
    drop(permit);
    let blocked_resp = blocked_join.await.unwrap().unwrap();
    assert_eq!(resp_code(&blocked_resp), 401);
    assert_eq!(shared.account.account_gate.waiting_count(ACCOUNT), 0);
    assert!(!shared.account.account_gate.has_slot(ACCOUNT));
    let released = shared.account.account_gate.acquire(ACCOUNT).await;
    drop(released);
    assert!(!shared.account.account_gate.has_slot(ACCOUNT));
}
