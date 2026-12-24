use backend_framework::rpc::RpcError;
use protocol::game::EnterSceneResp;
use protocol::message_map::MessageType;
use protocol::town_internal::{TownEnterSceneResp, TownScenePlayersResp};
use protocol::types::SceneInfo;
use tracing::warn;

pub(super) fn enter_scene_error(enter_id: u64, code: i32, message: &str) -> EnterSceneResp {
    EnterSceneResp {
        enter_id,
        code: if code == 0 { -1 } else { code },
        message: message.to_string(),
        scene: None,
        players: vec![],
    }
}

pub(super) fn town_enter_reply(
    enter_id: u64,
    town_result: Result<MessageType, RpcError>,
) -> Result<TownEnterSceneResp, EnterSceneResp> {
    let town_resp = match town_result {
        Ok(MessageType::TownInternalTownEnterSceneResp(resp)) => resp,
        Ok(_) => {
            warn!("unexpected town enter scene response type");
            return Err(enter_scene_error(enter_id, -1, "invalid town response"));
        }
        Err(RpcError::Gateway { code, message }) => {
            warn!(
                "gateway rejected town enter scene request: code={} message={}",
                code, message
            );
            return Err(enter_scene_error(
                enter_id,
                code as i32,
                if message.is_empty() {
                    "town server unavailable"
                } else {
                    &message
                },
            ));
        }
        Err(err) => {
            warn!("town enter scene request failed: {}", err);
            return Err(enter_scene_error(enter_id, -1, "town server unavailable"));
        }
    };

    if town_resp.enter_id != enter_id {
        warn!(
            "town enter response id mismatch: expected={} received={}",
            enter_id, town_resp.enter_id
        );
        return Err(enter_scene_error(
            enter_id,
            -1,
            "town enter response id mismatch",
        ));
    }
    if town_resp.code != 0 {
        return Err(EnterSceneResp {
            enter_id,
            code: town_resp.code,
            message: town_resp.message,
            scene: None,
            players: vec![],
        });
    }
    if town_resp.scene.is_none()
        || town_resp.players.iter().any(|player| {
            !player
                .appearance
                .as_ref()
                .and_then(|appearance| appearance.current_weapon_id)
                .is_some_and(|id| id >= 0)
        })
    {
        return Err(enter_scene_error(
            enter_id,
            -1,
            "invalid town enter scene response",
        ));
    }
    Ok(town_resp)
}

pub(super) fn accepted_town_scene(
    snapshot: &TownScenePlayersResp,
    player_id: i64,
) -> Result<Option<&SceneInfo>, ()> {
    if snapshot.code != 0
        || snapshot.player_ids.len() != snapshot.enter_ids.len()
        || snapshot.player_ids.len() != snapshot.accepted_enter_ids.len()
    {
        return Err(());
    }
    let mut indices = snapshot
        .player_ids
        .iter()
        .enumerate()
        .filter_map(|(index, id)| (*id == player_id).then_some(index));
    let Some(index) = indices.next() else {
        return Err(());
    };
    if indices.next().is_some() {
        return Err(());
    }
    let accepted_id = snapshot.accepted_enter_ids[index];
    if accepted_id > snapshot.enter_ids[index] || (accepted_id == 0) != snapshot.scene.is_none() {
        return Err(());
    }
    if snapshot.scene.is_some() {
        if snapshot.players.len() != snapshot.player_ids.len()
            || snapshot
                .players
                .iter()
                .zip(&snapshot.player_ids)
                .any(|(player, id)| player.player_id != *id)
        {
            return Err(());
        }
    } else if snapshot.player_ids != [player_id] || !snapshot.players.is_empty() {
        return Err(());
    }
    Ok(snapshot.scene.as_ref())
}
