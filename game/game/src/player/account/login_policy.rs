use std::sync::Arc;

use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use bytes::Bytes;
use protocol::game::LoginReq;
use protocol::types::{CharacterInfo, CommitStatus, LoginResult};
use sqlx::postgres::PgPoolOptions;
use tokio::sync::mpsc::{UnboundedReceiver, error::TryRecvError};

use super::{VerifiedLogin, login_error};
use crate::domain::battle::ActivePlayerBattle;
use crate::domain::party::{PartyMember, PartyPresence, PartySnapshot};
use crate::game_shared::GameShared;
use crate::player::PlayerSessionDelegate;

const SESSION: u32 = 42;
const OTHER_SESSION: u32 = 99;
const ACCOUNT: i64 = 100;
const OTHER_ACCOUNT: i64 = 200;
const TOWN: u32 = 7;
const OTHER_TOWN: u32 = 8;
const BATTLE_ID: u32 = 5;
const OTHER_BATTLE_ID: u32 = 6;
const MAX_CHARACTERS: i32 = 4;

struct Occupied {
    delegate: PlayerSessionDelegate,
    gateway_rx: UnboundedReceiver<Bytes>,
    character: CharacterInfo,
    party: PartySnapshot,
    player_battle: ActivePlayerBattle,
}

async fn closed_pool_shared() -> Arc<GameShared> {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    // PoolClosed on the first query; these tests never open a database connection.
    pool.close().await;
    GameShared::new(
        pool,
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    )
}

async fn new_delegate(session_id: u32) -> PlayerSessionDelegate {
    let shared = closed_pool_shared().await;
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

fn player_battle(battle_id: u32, character_id: i64) -> ActivePlayerBattle {
    ActivePlayerBattle {
        duel_seat: None,
        battle_id,
        battle_instance_id: 1,
        room_id: 30002,
        character_id,
        class_ids: vec![1],
    }
}

fn verified<'a>(
    delegate: &'a PlayerSessionDelegate,
    player_id: i64,
    account: &'a str,
    nickname: &str,
) -> VerifiedLogin<'a> {
    VerifiedLogin {
        player_id,
        nickname: nickname.to_string(),
        attempt: delegate.shared.account.login_orders.begin(account),
    }
}

fn attach_gateway(delegate: &PlayerSessionDelegate) -> UnboundedReceiver<Bytes> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    delegate.shared.session.set_gateway_tx(sender);
    receiver
}

fn assert_no_gateway(rx: &mut UnboundedReceiver<Bytes>) {
    assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
}

fn occupy(
    delegate: &PlayerSessionDelegate,
    account_id: i64,
    session_id: u32,
    selected: &CharacterInfo,
    town: u32,
    battle: &ActivePlayerBattle,
) -> PartySnapshot {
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
    delegate
        .shared
        .domain
        .town
        .bind_town_session(session_id, town);
    delegate.shared.domain.battle.bind_battle_session(
        session_id,
        battle.battle_id,
        battle.battle_instance_id,
    );
    delegate
        .shared
        .domain
        .battle
        .bind_player_battle(account_id, battle.clone());
    delegate
        .shared
        .create_party(
            "Party".to_string(),
            PartyMember {
                player_id: account_id,
                character_id: selected.character_id,
                name: selected.name.clone(),
                class_id: selected.class_id,
                profession_id: 0,
                level: 10,
                online: true,
            },
            &PartyPresence {
                participants: vec![(account_id, session_id)],
                town_instance_id: town,
            },
        )
        .unwrap()
}

async fn occupied_session() -> Occupied {
    let delegate = new_delegate(SESSION).await;
    let selected = character(11);
    let battle = player_battle(BATTLE_ID, 11);
    let party = occupy(&delegate, ACCOUNT, SESSION, &selected, TOWN, &battle);
    let gateway_rx = attach_gateway(&delegate);
    Occupied {
        delegate,
        gateway_rx,
        character: selected,
        party,
        player_battle: battle,
    }
}

fn assert_occupied(occupied: &Occupied) {
    let delegate = &occupied.delegate;
    assert_eq!(delegate.account_id(), Some(ACCOUNT));
    assert_eq!(
        delegate.selected_character().map(|v| v.character.clone()),
        Some(occupied.character.clone())
    );
    assert_eq!(
        delegate.shared.account.session_for_player(ACCOUNT),
        Some(SESSION)
    );
    assert_eq!(
        delegate
            .shared
            .account
            .character_for_session(SESSION)
            .map(|v| v.character.clone()),
        Some(occupied.character.clone())
    );
    assert_eq!(
        delegate
            .shared
            .domain
            .town
            .town_instance_for_session(SESSION),
        Some(TOWN)
    );
    assert!(delegate.shared.domain.battle.session_in_battle(SESSION));
    assert_eq!(
        delegate
            .shared
            .domain
            .battle
            .active_battle_for_player(ACCOUNT),
        Some(occupied.player_battle.clone())
    );
    assert_eq!(
        delegate.shared.domain.party.party_for_player(ACCOUNT),
        Some(occupied.party.clone())
    );
    assert!(
        delegate
            .shared
            .account
            .session_for_player(OTHER_ACCOUNT)
            .is_none()
    );
}

#[tokio::test]
async fn verified_same_account_login_keeps_selected_town_party_and_battle_without_gateway_commands()
{
    let mut occupied = occupied_session().await;
    let resp = occupied
        .delegate
        .complete_authenticated_login(
            verified(&occupied.delegate, ACCOUNT, "alice", "Alice"),
            MAX_CHARACTERS,
        )
        .await;
    assert_eq!(resp.code, 0);
    assert_eq!(resp.result, LoginResult::Authenticated as i32);
    assert_eq!(resp.account_info.as_ref().unwrap().player_id, ACCOUNT);
    assert_eq!(resp.account_info.as_ref().unwrap().nickname, "Alice");
    assert_eq!(
        resp.server_config.as_ref().map(|c| c.max_character_count),
        Some(MAX_CHARACTERS)
    );
    assert_occupied(&occupied);
    assert_no_gateway(&mut occupied.gateway_rx);
}

#[tokio::test]
async fn verified_different_account_login_is_rejected_and_preserves_identity() {
    let mut occupied = occupied_session().await;
    let resp = occupied
        .delegate
        .complete_authenticated_login(
            verified(&occupied.delegate, OTHER_ACCOUNT, "bob", "Bob"),
            MAX_CHARACTERS,
        )
        .await;
    assert_eq!(
        resp,
        login_error(
            LoginResult::AlreadyBound,
            401,
            "account switch requires a new connection"
        )
    );
    assert_occupied(&occupied);
    assert_no_gateway(&mut occupied.gateway_rx);
}

#[tokio::test]
async fn verified_stale_session_cannot_reacquire_account_or_kick_new_owner() {
    let mut occupied = occupied_session().await;
    let owner_character = character(22);
    let owner_battle = player_battle(OTHER_BATTLE_ID, 22);
    occupied
        .delegate
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(ACCOUNT, OTHER_SESSION);
    occupied.delegate.shared.account.seed_selection_for_test(
        ACCOUNT,
        OTHER_SESSION,
        crate::account::SelectedCharacter::for_test(owner_character.clone()),
    );
    occupied
        .delegate
        .shared
        .domain
        .town
        .bind_town_session(OTHER_SESSION, OTHER_TOWN);
    occupied.delegate.shared.domain.battle.bind_battle_session(
        OTHER_SESSION,
        owner_battle.battle_id,
        owner_battle.battle_instance_id,
    );

    let resp = occupied
        .delegate
        .complete_authenticated_login(
            verified(&occupied.delegate, ACCOUNT, "alice", "Alice"),
            MAX_CHARACTERS,
        )
        .await;
    assert_eq!(
        resp,
        login_error(
            LoginResult::SessionInvalid,
            401,
            "session is no longer the live account session"
        )
    );

    assert_eq!(occupied.delegate.account_id(), Some(ACCOUNT));
    assert!(occupied.delegate.selected_character().is_none());
    assert_eq!(
        occupied.delegate.shared.account.session_for_player(ACCOUNT),
        Some(OTHER_SESSION)
    );
    assert_eq!(
        occupied
            .delegate
            .shared
            .account
            .character_for_session(SESSION)
            .map(|v| v.character.clone()),
        Some(occupied.character.clone())
    );
    assert_eq!(
        occupied
            .delegate
            .shared
            .account
            .character_for_session(OTHER_SESSION)
            .map(|v| v.character.clone()),
        Some(owner_character)
    );
    assert_eq!(
        occupied
            .delegate
            .shared
            .domain
            .town
            .town_instance_for_session(SESSION),
        Some(TOWN)
    );
    assert_eq!(
        occupied
            .delegate
            .shared
            .domain
            .town
            .town_instance_for_session(OTHER_SESSION),
        Some(OTHER_TOWN)
    );
    assert!(
        occupied
            .delegate
            .shared
            .domain
            .battle
            .session_in_battle(SESSION)
    );
    assert!(
        occupied
            .delegate
            .shared
            .domain
            .battle
            .session_in_battle(OTHER_SESSION)
    );
    assert_eq!(
        occupied
            .delegate
            .shared
            .domain
            .battle
            .active_battle_for_player(ACCOUNT),
        Some(occupied.player_battle.clone())
    );
    assert_eq!(
        occupied
            .delegate
            .shared
            .domain
            .party
            .party_for_player(ACCOUNT),
        Some(occupied.party.clone())
    );
    assert_no_gateway(&mut occupied.gateway_rx);
}

#[tokio::test]
async fn verified_first_login_binds_account_without_gateway_commands() {
    let delegate = new_delegate(SESSION).await;
    delegate
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(OTHER_ACCOUNT, OTHER_SESSION);
    let mut gateway_rx = attach_gateway(&delegate);

    let resp = delegate
        .complete_authenticated_login(
            verified(&delegate, ACCOUNT, "alice", "Alice"),
            MAX_CHARACTERS,
        )
        .await;
    assert_eq!(resp.code, 0);
    assert_eq!(resp.result, LoginResult::Authenticated as i32);
    assert_eq!(resp.account_info.as_ref().unwrap().player_id, ACCOUNT);
    assert_eq!(delegate.account_id(), Some(ACCOUNT));
    assert!(delegate.selected_character().is_none());
    assert_eq!(
        delegate.shared.account.session_for_player(ACCOUNT),
        Some(SESSION)
    );
    assert_eq!(
        delegate.shared.account.session_for_player(OTHER_ACCOUNT),
        Some(OTHER_SESSION)
    );
    assert!(
        delegate
            .shared
            .account
            .character_for_session(SESSION)
            .is_none()
    );
    assert!(
        delegate
            .shared
            .domain
            .town
            .town_instance_for_session(SESSION)
            .is_none()
    );
    assert!(!delegate.shared.domain.battle.session_in_battle(SESSION));
    assert!(
        delegate
            .shared
            .domain
            .party
            .party_for_player(ACCOUNT)
            .is_none()
    );
    assert_no_gateway(&mut gateway_rx);
}

#[tokio::test]
async fn verified_first_login_of_elsewhere_bound_account_uses_bind_account() {
    let delegate = new_delegate(SESSION).await;
    delegate
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(ACCOUNT, OTHER_SESSION);
    delegate.shared.account.seed_selection_for_test(
        ACCOUNT,
        OTHER_SESSION,
        crate::account::SelectedCharacter::for_test(character(22)),
    );
    delegate
        .shared
        .domain
        .town
        .bind_town_session(OTHER_SESSION, OTHER_TOWN);
    let mut gateway_rx = attach_gateway(&delegate);

    let resp = delegate
        .complete_authenticated_login(
            verified(&delegate, ACCOUNT, "alice", "Alice"),
            MAX_CHARACTERS,
        )
        .await;
    assert_eq!(resp.code, 0);
    assert_eq!(delegate.account_id(), Some(ACCOUNT));
    assert_eq!(
        delegate.shared.account.session_for_player(ACCOUNT),
        Some(SESSION)
    );
    assert!(
        gateway_rx.try_recv().is_ok(),
        "first bind of an account owned elsewhere still uses bind_account"
    );
}

#[tokio::test]
async fn login_database_error_preserves_prior_identity() {
    let mut occupied = occupied_session().await;
    let resp = occupied
        .delegate
        .handle_login(LoginReq {
            account: "alice".to_string(),
            password: "secret".to_string(),
        })
        .await;
    assert_eq!(
        resp,
        login_error(LoginResult::Unavailable, -1, "internal server error")
    );
    assert_occupied(&occupied);
    assert_no_gateway(&mut occupied.gateway_rx);
}

#[tokio::test]
async fn login_invalid_credentials_length_preserves_prior_identity() {
    let mut occupied = occupied_session().await;
    let resp = occupied
        .delegate
        .handle_login(LoginReq {
            account: String::new(),
            password: "secret".to_string(),
        })
        .await;
    assert_eq!(resp.code, 3);
    assert_eq!(resp.result, LoginResult::CredentialsRejected as i32);
    assert_eq!(resp.message, "account length is invalid");
    assert_occupied(&occupied);
    assert_no_gateway(&mut occupied.gateway_rx);
}

#[tokio::test]
async fn verified_revoked_unbound_login_is_rejected() {
    let delegate = new_delegate(SESSION).await;
    delegate.revoke_identity();
    let mut gateway_rx = attach_gateway(&delegate);
    let resp = delegate
        .complete_authenticated_login(
            verified(&delegate, ACCOUNT, "alice", "Alice"),
            MAX_CHARACTERS,
        )
        .await;
    assert_eq!(
        resp,
        login_error(
            LoginResult::SessionInvalid,
            401,
            "session is no longer the live account session"
        )
    );
    assert!(delegate.account_id().is_none());
    assert!(
        delegate
            .shared
            .account
            .session_for_player(ACCOUNT)
            .is_none()
    );
    assert_no_gateway(&mut gateway_rx);
}

#[tokio::test]
async fn delayed_verified_login_cannot_replace_a_newer_success_or_kick_the_owner() {
    let old = new_delegate(SESSION).await;
    let (identity, owner) = ConnectionIdentity::issue_owned(OTHER_SESSION);
    let fresh = PlayerSessionDelegate::new(OTHER_SESSION, old.shared.clone(), identity);
    fresh.bind_fixture_identity(owner);
    let mut gateway_rx = attach_gateway(&old);
    let delayed = verified(&old, ACCOUNT, "alice", "Alice");
    let newer = verified(&fresh, ACCOUNT, "alice", "Alice");
    let accepted = fresh
        .complete_authenticated_login(newer, MAX_CHARACTERS)
        .await;
    assert_eq!(accepted.result, LoginResult::Authenticated as i32);
    let stale = old
        .complete_authenticated_login(delayed, MAX_CHARACTERS)
        .await;
    assert_eq!(stale, super::invalid_session());
    assert_eq!(old.account_id(), None);
    assert_eq!(fresh.account_id(), Some(ACCOUNT));
    assert_eq!(
        fresh.shared.account.session_for_player(ACCOUNT),
        Some(OTHER_SESSION)
    );
    assert_no_gateway(&mut gateway_rx);
}

#[tokio::test]
async fn login_rejects_invalid_server_config_and_id_without_binding() {
    let delegate = new_delegate(SESSION).await;
    for (id, limit) in [(0, 4), (-1, 4), (ACCOUNT, 0), (ACCOUNT, -1)] {
        let reply = delegate
            .complete_authenticated_login(verified(&delegate, id, "alice", "Alice"), limit)
            .await;
        assert_eq!(reply, super::unavailable());
        assert_eq!(delegate.account_id(), None);
        assert_eq!(delegate.shared.account.session_for_player(id), None);
    }
}

#[tokio::test]
async fn revoked_or_replaced_auth_requests_fail_before_password_or_database_work() {
    let delegate = new_delegate(SESSION).await;
    for replaced in [true, false] {
        if replaced {
            *delegate.account_id.lock().unwrap() = Some(ACCOUNT);
            delegate
                .shared
                .account
                .account_sessions
                .lock()
                .unwrap()
                .insert(ACCOUNT, OTHER_SESSION);
        } else {
            *delegate.account_id.lock().unwrap() = None;
            delegate.revoke_identity();
        }
        assert_eq!(
            delegate.handle_login(LoginReq::default()).await,
            super::invalid_session()
        );
        let register = delegate
            .handle_register(protocol::game::RegisterReq::default())
            .await;
        assert_eq!(
            (register.code, register.player_id, register.commit_status),
            (401, 0, CommitStatus::Rejected as i32)
        );
    }
}

#[test]
fn lost_commit_reply_is_not_a_rejection() {
    let lost = sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into());
    assert_eq!(super::failed_commit_status(&lost), CommitStatus::Unknown);
}
