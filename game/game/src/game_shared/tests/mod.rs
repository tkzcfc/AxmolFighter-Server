mod battle;
mod membership;
mod party_result;
mod party_return;
use backend_framework::service_id::SERVICE_ID_GAME;
use sqlx::postgres::PgPoolOptions;

use super::GameShared;
use crate::domain::battle::{ActivePlayerBattle, BattleRecord};
use crate::domain::duel::{DUEL_INVITE_TTL, PendingDuel};
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord, PartyError,
    PartyMember, PartyPresence,
};
use backend_framework::delegate::BackendDelegate;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use protocol::battle_internal::BattleResultReq;
use protocol::message_map::MessageType;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn test_shared() -> Arc<GameShared> {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    GameShared::new(
        pool,
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    )
}

fn battle(battle_id: u32, instance: u32, character_id: i64) -> ActivePlayerBattle {
    ActivePlayerBattle {
        duel_seat: None,
        battle_id,
        battle_instance_id: instance,
        room_id: 30002,
        character_id,
        class_ids: vec![2, 4],
    }
}

fn result(battle_id: u32, players: &[i64]) -> BattleResultReq {
    BattleResultReq {
        battle_id,
        players: players
            .iter()
            .map(|pid| protocol::types::BattlePlayerResult {
                player_id: *pid,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn register_duel(shared: &GameShared) {
    shared.domain.battle.register_battle(
        5,
        BattleRecord {
            battle_instance_id: 1,
            player_ids: vec![100, 200],
        },
    );
}

fn party_member(player_id: i64) -> PartyMember {
    PartyMember {
        player_id,
        character_id: player_id + 1000,
        name: format!("player-{player_id}"),
        class_id: 1,
        profession_id: 1,
        level: 10,
        online: true,
    }
}

fn add_two_player_party(shared: &GameShared) {
    let now = Instant::now();
    let mut authority = shared.domain.party.party_authority.lock().unwrap();
    let party = authority.create("Party".into(), party_member(100)).unwrap();
    authority.invite(100, 200, now).unwrap();
    authority
        .respond(200, 100, party.party_id, true, party_member(200), now)
        .unwrap();
}
