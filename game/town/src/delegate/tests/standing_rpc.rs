use std::path::Path;

use protocol::message_map::{decode_message, encode_message};
use protocol::town_internal::{
    TownEnterStandingSceneReq, TownEnterStandingSceneResp, TownNpcPresenceReq, TownNpcPresenceResp,
    TownNpcPresenceResult, TownStandingMapSpawn, town_enter_standing_scene_req::Anchor,
};
use protocol::types::{TownMovement, TownVec3};

use super::*;

const MAP_ID: u32 = 42;
const SESSION_ID: u32 = 10;
const PLAYER_ID: i64 = 100;

fn delegate() -> TownDelegate {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
    TownDelegate::new(
        BackendSession::new(SERVICE_ID_TOWN, 7),
        7,
        SyncConfig::default(),
        Arc::new(TownTables::load(&dir).unwrap()),
    )
}

fn entry(enter_id: u64, anchor: Option<Anchor>) -> TownEnterStandingSceneReq {
    TownEnterStandingSceneReq {
        session_id: SESSION_ID,
        player_id: PLAYER_ID,
        enter_id,
        map_id: MAP_ID,
        appearance: Some(TownAppearance {
            current_weapon_id: Some(0),
            ..Default::default()
        }),
        anchor,
    }
}

fn spawn() -> Option<Anchor> {
    Some(Anchor::MapSpawn(TownStandingMapSpawn {}))
}

fn query(accepted_enter_id: u64) -> TownNpcPresenceReq {
    // 广场出生锚和槽 2 相差 6 px / 96 px；这里测试 Game 提供的规则半宽。
    TownNpcPresenceReq {
        session_id: SESSION_ID,
        player_id: PLAYER_ID,
        accepted_enter_id,
        map_id: MAP_ID,
        slot: 2,
        npc_id: 330,
        half_x_px: 100,
        half_z_px: 100,
    }
}

async fn enter(
    delegate: &TownDelegate,
    source: ServerSource,
    req: TownEnterStandingSceneReq,
) -> TownEnterStandingSceneResp {
    let resp = delegate.on_server_request(source, req.into()).await.unwrap();
    let MessageType::TownInternalTownEnterStandingSceneResp(resp) = resp else {
        panic!("expected standing entry response");
    };
    resp
}

async fn presence(
    delegate: &TownDelegate,
    source: ServerSource,
    req: TownNpcPresenceReq,
) -> TownNpcPresenceResp {
    let resp = delegate.on_server_request(source, req.into()).await.unwrap();
    let (msg_id, payload) = encode_message(&resp).unwrap();
    assert_eq!(msg_id, 61015);
    let MessageType::TownInternalTownNpcPresenceResp(resp) = decode_message(msg_id, &payload).unwrap() else {
        panic!("expected NPC presence response");
    };
    resp
}

#[tokio::test]
async fn standing_entry_and_presence_share_current_runtime_scene_id() {
    let town = delegate();
    let game = ServerSource::new(SERVICE_ID_GAME, 1);
    let entered = enter(&town, game, entry(1, spawn())).await;
    let accepted = entered.entry.unwrap();
    assert_eq!((accepted.code, accepted.enter_id), (0, 1));
    let id = entered.scene_id.unwrap();
    assert_ne!(id, 0);
    assert_ne!(id, u64::from(MAP_ID));
    let eligible = presence(&town, game, query(1)).await;
    assert_eq!(eligible.result, TownNpcPresenceResult::Eligible as i32);
    assert_eq!(eligible.scene_id, Some(id));
    assert_eq!(eligible.accepted_enter_id, 1);

    let mut out_of_range = query(1);
    out_of_range.half_x_px = 6;
    out_of_range.half_z_px = 96;
    let boundary = presence(&town, game, out_of_range.clone()).await;
    assert_eq!(boundary.result, TownNpcPresenceResult::Eligible as i32);
    assert_eq!(boundary.scene_id, Some(id));
    out_of_range.half_z_px = 95;
    let distant = presence(&town, game, out_of_range).await;
    assert_eq!(distant.result, TownNpcPresenceResult::OutOfRange as i32);
    assert_eq!(distant.scene_id, Some(id));
    assert_eq!(distant.accepted_enter_id, 1);

    town.on_server_request(
        game,
        TownLeaveSceneReq { session_id: SESSION_ID, player_id: PLAYER_ID }.into(),
    ).await.unwrap();
    let returned = enter(&town, game, entry(2, Some(Anchor::DepartedEnterId(1)))).await;
    assert_eq!(returned.entry.unwrap().code, 0);
    let returned_id = returned.scene_id.unwrap();
    assert_ne!(returned_id, id);
    assert_eq!(presence(&town, game, query(2)).await.scene_id, Some(returned_id));

    let stale = presence(&town, game, query(1)).await;
    assert_eq!(stale.result, TownNpcPresenceResult::StaleEntry as i32);
    assert_eq!(stale.scene_id, None);
    assert_eq!(stale.accepted_enter_id, 1);
}

#[tokio::test]
async fn presence_requires_accepted_entry_and_exact_placement_before_reporting_distance() {
    let town = delegate();
    let game = ServerSource::new(SERVICE_ID_GAME, 1);
    let active = enter(&town, game, entry(1, spawn())).await;
    let id = active.scene_id.unwrap();
    let mut rejected_entry = entry(2, spawn());
    rejected_entry.map_id = 0;
    let rejected = enter(&town, game, rejected_entry).await;
    assert_eq!(rejected.entry.unwrap().code, 400);
    assert_eq!(rejected.scene_id, None);

    // The rejected ID was consumed, but must not replace the current accepted ID.
    let replay = enter(&town, game, entry(2, spawn())).await;
    assert_eq!(replay.entry.unwrap().code, 409);
    let snapshot = scene_players(&town, 1, SESSION_ID, PLAYER_ID).await;
    assert_eq!(snapshot.enter_ids, [2]);
    assert_eq!(snapshot.accepted_enter_ids, [1]);
    assert_eq!(snapshot.scene_id, Some(id));
    assert_eq!(snapshot.standing_enter_id, Some(1));
    let unauthorized = scene_players(&town, 2, SESSION_ID, PLAYER_ID).await;
    assert_eq!(unauthorized.code, 403);
    assert_eq!((unauthorized.scene_id, unauthorized.standing_enter_id), (None, None));
    let far = TownNpcPresenceReq { half_z_px: 40, ..query(1) };
    let resp = presence(&town, game, far.clone()).await;
    assert_eq!(resp.result, TownNpcPresenceResult::OutOfRange as i32);
    assert_eq!(resp.scene_id, Some(id));
    for (req, reason) in [
        (TownNpcPresenceReq { accepted_enter_id: 2, ..far.clone() }, TownNpcPresenceResult::StaleEntry),
        (TownNpcPresenceReq { map_id: 41, ..far.clone() }, TownNpcPresenceResult::WrongScene),
        (TownNpcPresenceReq { npc_id: 337, ..far.clone() }, TownNpcPresenceResult::NpcPlacementMismatch),
        (TownNpcPresenceReq { slot: 4, ..far.clone() }, TownNpcPresenceResult::NpcPlacementMismatch),
        (TownNpcPresenceReq { session_id: SESSION_ID + 1, ..far.clone() }, TownNpcPresenceResult::NotInTown),
    ] {
        let accepted_enter_id = req.accepted_enter_id;
        let resp = presence(&town, game, req).await;
        assert_eq!(resp.result, reason as i32);
        assert_eq!(resp.scene_id, None);
        assert_eq!(resp.accepted_enter_id, accepted_enter_id);
    }
    let resp = presence(&town, ServerSource::new(SERVICE_ID_GAME, 2), far).await;
    assert_eq!(resp.result, TownNpcPresenceResult::WrongGameInstance as i32);
    assert_eq!(resp.scene_id, None);
}

#[tokio::test]
async fn new_rpcs_do_not_expose_scene_id_on_rejection() {
    let town = delegate();
    let game = ServerSource::new(SERVICE_ID_GAME, 1);
    for source in [ServerSource::new(SERVICE_ID_TOWN, 1), ServerSource::any_instance(SERVICE_ID_GAME)] {
        let resp = enter(&town, source, entry(1, spawn())).await;
        assert_eq!(resp.entry.unwrap().code, 403);
        assert_eq!(resp.scene_id, None);
        let resp = presence(&town, source, query(1)).await;
        assert_eq!(resp.result, TownNpcPresenceResult::UnauthorizedGame as i32);
        assert_eq!(resp.scene_id, None);
    }
    for anchor in [None, Some(Anchor::DepartedEnterId(0)), Some(Anchor::DepartedEnterId(1))] {
        let resp = enter(&town, game, entry(1, anchor)).await;
        let echoed = resp.entry.unwrap();
        assert_eq!((echoed.code, echoed.enter_id), (400, 1));
        assert_eq!(resp.scene_id, None);
    }
    let mut invalid = query(1);
    invalid.half_x_px = 0;
    let resp = presence(&town, game, invalid).await;
    assert_eq!(resp.result, TownNpcPresenceResult::InvalidRequest as i32);
    assert_eq!(resp.scene_id, None);
}

#[tokio::test]
async fn legacy_entry_keeps_requested_position_but_does_not_prove_npc_presence() {
    let town = delegate();
    let game = ServerSource::new(SERVICE_ID_GAME, 1);
    let pos = TownVec3 { x: 1_906_000, y: 0, z: 346_000 };
    let req = TownEnterSceneReq {
        enter_id: 1,
        session_id: SESSION_ID,
        player_id: PLAYER_ID,
        map_id: MAP_ID,
        r#type: SceneEnterType::Map as i32,
        appearance: entry(1, spawn()).appearance,
        movement: Some(TownMovement { pos: Some(pos.clone()), ..Default::default() }),
        ..Default::default()
    };
    let resp = town.on_server_request(game, req.into()).await.unwrap();
    let MessageType::TownInternalTownEnterSceneResp(resp) = resp else {
        panic!("expected legacy entry response");
    };
    assert_eq!(resp.code, 0);
    assert_eq!(resp.players[0].movement.as_ref().unwrap().pos.as_ref(), Some(&pos));
    let resp = presence(&town, game, TownNpcPresenceReq { half_z_px: 40, ..query(1) }).await;
    assert_eq!(resp.result, TownNpcPresenceResult::UnverifiedPosition as i32);
    assert_eq!(resp.scene_id, None);
    let snapshot = scene_players(&town, 1, SESSION_ID, PLAYER_ID).await;
    assert!(snapshot.scene_id.is_some_and(|id| id != 0));
    assert_eq!(snapshot.standing_enter_id, None);
    town.shared.leave_session(SESSION_ID);
    let absent = scene_players(&town, 1, SESSION_ID, PLAYER_ID).await;
    assert_eq!((absent.scene_id, absent.standing_enter_id), (None, None));
}
