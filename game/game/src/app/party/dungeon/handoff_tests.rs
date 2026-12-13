use std::sync::Arc;
use std::time::{Duration, Instant};

use backend_framework::server_source::ServerSource;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME};
use backend_framework::session::BackendSession;
use protocol::battle_internal::{BattleMode, BattleResultReq, PveResult};
use protocol::types::{BattlePlayerResult, CharacterInfo};
use sqlx::postgres::PgPoolOptions;

use super::super::mapping::party_member;
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonRecord, PartyError, PartySnapshot,
};
use crate::game_shared::GameShared;

fn reserved_pair() -> (Arc<GameShared>, PartySnapshot) {
    let shared = GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let [captain, member] = [(100, 7), (200, 8)].map(|(pid, sid)| {
        let character = CharacterInfo {
            character_id: pid + 1000,
            name: format!("Member{pid}"),
            class_id: 1,
            ..Default::default()
        };
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(pid, sid);
        shared
            .account
            .set_selected_character_for_session(sid, character.clone());
        party_member(pid, &character)
    });
    let now = Instant::now();
    let mut authority = shared.domain.party.party_authority.lock().unwrap();
    let id = authority
        .create("Handoff".into(), captain)
        .unwrap()
        .party_id;
    authority.invite(100, 200, now).unwrap();
    authority
        .respond(200, 100, id, true, member, now)
        .unwrap()
        .unwrap();
    let reservation = authority.set_in_dungeon(id, 100, true).unwrap();
    drop(authority);
    (shared, reservation)
}

#[tokio::test(flavor = "current_thread")]
async fn aborted_recovery_snapshots_only_captain_before_late_member_attempt() {
    let (shared, party) = reserved_pair();
    let _entry = shared.account.try_begin_transition(&[7, 8]).unwrap();
    let run = PartyDungeonRecord {
        party_id: party.party_id,
        battle_id: 51,
        battle_instance_id: 4,
        party_dungeon_id: 99,
        copy_id: 17,
        room_id: 20017,
        members: [(100, 7), (200, 8)]
            .into_iter()
            .map(|(player_id, session_id)| PartyDungeonMemberReturn {
                player_id,
                session_id,
                town_instance_id: 3,
                enter_id: 1,
                return_enter_id: 2,
                scene: Default::default(),
                movement: Default::default(),
            })
            .collect(),
    };
    assert!(shared.enroll_party_dungeon_with_route_attempts(
        shared.domain.battle.battle_enrollment_epoch(),
        run.clone(),
        &[7]
    ));
    assert!(shared.commit_party_entry_players(&party, &run));
    assert!(shared.commit_party_entry_route(&party, &run, 0));

    let snapshot = GameShared::observe_next_recovery_snapshot();
    let result = BattleResultReq {
        battle_id: run.battle_id,
        party_dungeon_id: run.party_dungeon_id,
        copy_id: run.copy_id,
        mode: BattleMode::PartyDungeon as i32,
        pve_result: PveResult::Aborted as i32,
        players: run
            .members
            .iter()
            .enumerate()
            .map(|(slot, member)| BattlePlayerResult {
                player_id: member.player_id,
                slot: slot as i32,
                camp: 1,
                win: false,
            })
            .collect(),
        ..Default::default()
    };
    // Split the second iteration immediately after its entry checks.
    let state = &shared.domain.party;
    assert_eq!(shared.account.session_for_player(200), Some(8));
    assert!(shared.party_entry_active(&run));
    assert_eq!(state.inspect_party(run.party_id).as_ref(), Some(&party));
    shared
        .handle_battle_result(ServerSource::new(SERVICE_ID_BATTLE, 4), result)
        .await;
    assert!(
        !shared
            .domain
            .battle
            .active_battles
            .lock()
            .unwrap()
            .contains_key(&51)
    );
    assert!(state.party_recovery_pending(51));
    let observed = tokio::time::timeout(Duration::from_secs(2), snapshot)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed, (51, 99, vec![7]));

    // Recovery uses that frozen list for unbind. Exercise the state steps on
    // either side of the omitted Gateway bind while entry still holds both guards.
    assert!(state.mark_party_battle_route_attempt(51, 8, 4));
    assert!(!shared.commit_party_entry_route(&party, &run, 1));
    assert!(!shared.party_entry_active(&run));
    assert_eq!(state.lock_route_attempts().instance_for(51, 8), Some(&4));
}

#[tokio::test]
async fn disconnect_between_reservation_lookup_and_release_leaves_party_reserved() {
    let (shared, party) = reserved_pair();
    let _entry = shared.account.try_begin_transition(&[7, 8]).unwrap();
    let id = party.party_id;
    // Split finish_party_dungeon_reservation at its two separate lock scopes.
    let saved = shared.domain.party.inspect_party(id).unwrap();
    assert_eq!(saved.leader_player_id, 100);
    assert!(shared.mark_session_offline_with_sessions(
        100,
        7,
        &mut shared.account.account_sessions.lock().unwrap()
    ));
    assert_eq!(
        shared.set_party_dungeon(id, saved.leader_player_id, false),
        Err(PartyError::NotCaptain)
    );
    let current = shared.domain.party.inspect_party(id).unwrap();
    assert_eq!(current.leader_player_id, 200);
    assert!(current.in_dungeon);
}
