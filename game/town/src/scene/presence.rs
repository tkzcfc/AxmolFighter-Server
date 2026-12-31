use std::num::NonZeroU64;

use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::town_game_work_is_current;
use protocol::town_internal::{TownNpcPresenceReq, TownNpcPresenceResp, TownNpcPresenceResult};

use crate::rules::SceneKey;
use crate::tables::{TownMapId, TownNpcId, TownNpcSlot};
use crate::tables::npc_presence::{NpcInteractionBounds, NpcPresenceError, NpcPresenceQuery};

use super::{
    SceneManager, TownSameScenePlayersReq, TownSameScenePlayersResp, TownScenePlayersReq,
    TownScenePlayersResp, TownShared,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VerifiedNpcRange {
    InRange(NonZeroU64),
    OutOfRange(NonZeroU64),
}

impl TownShared {
    pub(crate) fn npc_presence_rpc(
        &self,
        source: ServerSource,
        req: TownNpcPresenceReq,
    ) -> TownNpcPresenceResp {
        use TownNpcPresenceResult as Wire;

        let checked = self.check_npc_presence(
            source,
            NpcPresenceQuery {
                session_id: req.session_id,
                player_id: req.player_id,
                accepted_enter_id: req.accepted_enter_id,
                map_id: TownMapId(req.map_id),
                slot: TownNpcSlot(req.slot),
                npc_id: TownNpcId(req.npc_id),
            },
            NpcInteractionBounds {
                half_x_px: req.half_x_px,
                half_z_px: req.half_z_px,
            },
        );
        let (result, scene_id) = match checked {
            Ok(VerifiedNpcRange::InRange(id)) => (Wire::Eligible, Some(id.get())),
            Ok(VerifiedNpcRange::OutOfRange(id)) => (Wire::OutOfRange, Some(id.get())),
            Err(error) => {
                let result = match error {
                    NpcPresenceError::UnauthorizedGame => Wire::UnauthorizedGame,
                    NpcPresenceError::StaleGameSource => Wire::StaleGameSource,
                    NpcPresenceError::NotInTown => Wire::NotInTown,
                    NpcPresenceError::SessionPlayerMismatch => Wire::SessionPlayerMismatch,
                    NpcPresenceError::WrongGameInstance => Wire::WrongGameInstance,
                    NpcPresenceError::StaleEntry => Wire::StaleEntry,
                    NpcPresenceError::WrongScene => Wire::WrongScene,
                    NpcPresenceError::NpcPlacementMismatch => Wire::NpcPlacementMismatch,
                    NpcPresenceError::UnverifiedPosition => Wire::UnverifiedPosition,
                    NpcPresenceError::InvalidRequest => Wire::InvalidRequest,
                };
                (result, None)
            }
        };
        TownNpcPresenceResp {
            result: result as i32,
            scene_id,
            accepted_enter_id: req.accepted_enter_id,
        }
    }

    /// 只从受信的 Game 分发路径调用。不存在客户端或对话回调入口。
    fn check_npc_presence(
        &self,
        source: ServerSource,
        query: NpcPresenceQuery,
        bounds: NpcInteractionBounds,
    ) -> Result<VerifiedNpcRange, NpcPresenceError> {
        if source.service_id != SERVICE_ID_GAME {
            return Err(NpcPresenceError::UnauthorizedGame);
        }
        let game_instance_id = u32::try_from(source.instance_id)
            .map_err(|_| NpcPresenceError::UnauthorizedGame)?;
        let manager = self.manager.lock().unwrap();
        if !town_game_work_is_current() {
            return Err(NpcPresenceError::StaleGameSource);
        }
        manager.check_npc_presence(game_instance_id, query, bounds)
    }
}

impl SceneManager {
    pub(super) fn check_npc_presence(
        &self,
        game_instance_id: u32,
        query: NpcPresenceQuery,
        bounds: NpcInteractionBounds,
    ) -> Result<VerifiedNpcRange, NpcPresenceError> {
        if query.session_id == 0
            || query.player_id <= 0
            || query.accepted_enter_id == 0
            || query.map_id.0 == 0
            || i32::try_from(query.map_id.0).is_err()
            || query.slot.0 <= 0
            || query.npc_id.0 <= 0
            || bounds.half_x_px == 0
            || bounds.half_z_px == 0
        {
            return Err(NpcPresenceError::InvalidRequest);
        }
        let player_id = *self
            .session_players
            .get(&query.session_id)
            .ok_or(NpcPresenceError::NotInTown)?;
        if player_id != query.player_id {
            return Err(NpcPresenceError::SessionPlayerMismatch);
        }

        // 用当前接受的入场和运行时场景实例查人，不能按请求地图另找一个场景。
        let scene_id = self.player_scenes[&player_id];
        let scene = &self.scenes[&scene_id];
        let player = &scene.players[&player_id];
        if player.game_instance_id != game_instance_id {
            return Err(NpcPresenceError::WrongGameInstance);
        }
        if player.enter_id != query.accepted_enter_id {
            return Err(NpcPresenceError::StaleEntry);
        }
        if scene.key != SceneKey::Map(query.map_id.0) {
            return Err(NpcPresenceError::WrongScene);
        }
        let placement = self
            .tables
            .npc_placement(query.map_id, query.slot)
            .filter(|placement| placement.npc_id == query.npc_id)
            .ok_or(NpcPresenceError::NpcPlacementMismatch)?;
        let pos = player.proven_standing_position().ok_or(NpcPresenceError::UnverifiedPosition)?;
        let scene_id = NonZeroU64::new(scene_id).ok_or(NpcPresenceError::NotInTown)?;
        Ok(if bounds.contains(placement, pos) {
            VerifiedNpcRange::InRange(scene_id)
        } else {
            VerifiedNpcRange::OutOfRange(scene_id)
        })
    }

    pub(super) fn session_presence_game_instance(&self, session_id: u32) -> Option<u32> {
        let player_id = *self.session_players.get(&session_id)?;
        Some(self.scenes[&self.player_scenes[&player_id]].players[&player_id].game_instance_id)
    }

    pub(super) fn same_scene_players(
        &self,
        game_instance_id: u32,
        req: TownSameScenePlayersReq,
    ) -> TownSameScenePlayersResp {
        let reject = |code, message: &str| TownSameScenePlayersResp {
            code,
            message: message.into(),
            same_scene_player_ids: vec![],
        };
        let Some(session_player_id) = self.session_players.get(&req.session_id).copied() else {
            return reject(404, "requester is not in town");
        };
        if session_player_id != req.player_id {
            return reject(403, "session player mismatch");
        }
        let Some(scene_id) = self.player_scenes.get(&req.player_id).copied() else {
            return reject(404, "requester is not in town");
        };
        let Some(player) = self
            .scenes
            .get(&scene_id)
            .and_then(|scene| scene.players.get(&req.player_id))
        else {
            return reject(404, "requester is not in town");
        };
        if player.game_instance_id != game_instance_id {
            return reject(403, "requester game instance mismatch");
        }

        TownSameScenePlayersResp {
            code: 0,
            message: String::new(),
            same_scene_player_ids: req
                .target_player_ids
                .into_iter()
                .filter(|player_id| self.player_scenes.get(player_id).copied() == Some(scene_id))
                .collect(),
        }
    }

    pub(super) fn scene_players(
        &self,
        game_instance_id: u32,
        req: TownScenePlayersReq,
    ) -> TownScenePlayersResp {
        let reject = |code, message: &str| TownScenePlayersResp {
            code,
            message: message.into(),
            ..Default::default()
        };
        let Some(player_id) = self.session_players.get(&req.session_id).copied() else {
            let attempt = self.attempts.latest(req.session_id);
            if attempt.is_some_and(|attempt| attempt.game_instance_id != game_instance_id) {
                return reject(403, "session game instance mismatch");
            }
            // 离场后仍返回已消耗的编号，供 Game 分配下一次进入编号。
            return TownScenePlayersResp {
                player_ids: vec![req.player_id],
                enter_ids: vec![attempt.map_or(0, |attempt| attempt.enter_id)],
                accepted_enter_ids: vec![0],
                ..Default::default()
            };
        };
        if player_id != req.player_id {
            return reject(403, "session player mismatch");
        }
        let Some(scene_id) = self.player_scenes.get(&player_id).copied() else {
            return reject(404, "requester is not in town");
        };
        let scene = &self.scenes[&scene_id];
        let requester = &scene.players[&player_id];
        if requester.game_instance_id != game_instance_id {
            return reject(403, "requester game instance mismatch");
        }
        let mut player_ids: Vec<_> = if req.subscribed_only {
            std::iter::once(player_id)
                .chain(scene.interested_players(player_id).map(|(id, _)| id))
                .collect()
        } else {
            scene.players.keys().copied().collect()
        };
        player_ids.sort_unstable();
        let players: Vec<_> = player_ids
            .iter()
            .map(|id| scene.players[id].to_info(*id))
            .collect();
        let enter_ids: Vec<_> = player_ids
            .iter()
            .map(|id| {
                self.attempts
                    .latest(scene.players[id].session_id)
                    .expect("present session must have an attempt")
                    .enter_id
            })
            .collect();
        let accepted_enter_ids = player_ids
            .iter()
            .map(|id| scene.players[id].enter_id)
            .collect();
        TownScenePlayersResp {
            code: 0,
            message: String::new(),
            player_ids,
            scene: Some(scene.info.clone()),
            players,
            enter_ids,
            accepted_enter_ids,
            scene_id: Some(scene_id),
            standing_enter_id: requester.proven_standing_position().map(|_| requester.enter_id),
        }
    }
}

#[cfg(test)]
mod npc_tests {
    use std::{path::Path, sync::Arc, time::Instant};

    use protocol::{
        town::TownMoveReport,
        town_internal::{TownEnterSceneReq, TownLeaveSceneReq},
        types::{SceneEnterType, TownAppearance, TownMovement, TownVec3},
    };

    use crate::rules::SyncConfig;
    use crate::tables::{TownMapId, TownNpcId, TownNpcSlot, TownTables};

    use super::*;

    #[test]
    fn npc_query_checks_live_entry_but_sync_does_not_prove_standing_position() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        let mut manager = SceneManager::new(
            SyncConfig::default(),
            Arc::new(TownTables::load(&dir).unwrap()),
        );
        let session_id = 3;
        let player_id = 7;
        let game_instance = 2;
        let map_id = TownMapId(23);
        let slot = TownNpcSlot(4);
        let movement = TownMovement {
            pos: Some(TownVec3 {
                x: 3_704_000,
                y: 0,
                z: 144_000,
            }),
            ..Default::default()
        };
        let mut entry = TownEnterSceneReq {
            enter_id: 1,
            session_id,
            player_id,
            r#type: SceneEnterType::Map as i32,
            map_id: map_id.0,
            movement: Some(movement.clone()),
            appearance: Some(TownAppearance {
                current_weapon_id: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let query = NpcPresenceQuery {
            session_id,
            player_id,
            accepted_enter_id: entry.enter_id,
            map_id,
            slot,
            npc_id: TownNpcId(111),
        };
        let bounds = NpcInteractionBounds {
            half_x_px: 100,
            half_z_px: 40,
        };
        let check = |m: &SceneManager, q| m.check_npc_presence(game_instance, q, bounds);
        assert_eq!(check(&manager, query), Err(NpcPresenceError::NotInTown));
        assert_eq!(
            manager.enter_scene(1, game_instance, entry.clone()).response.code,
            0
        );
        assert_eq!(check(&manager, query), Err(NpcPresenceError::UnverifiedPosition));
        assert_eq!(
            manager.check_npc_presence(game_instance + 1, query, bounds),
            Err(NpcPresenceError::WrongGameInstance)
        );
        assert_eq!(
            check(&manager, NpcPresenceQuery { player_id: 8, ..query }),
            Err(NpcPresenceError::SessionPlayerMismatch)
        );
        assert_eq!(
            check(&manager, NpcPresenceQuery { map_id: TownMapId(24), ..query }),
            Err(NpcPresenceError::WrongScene)
        );
        assert_eq!(
            check(&manager, NpcPresenceQuery { slot: TownNpcSlot(1), ..query }),
            Err(NpcPresenceError::NpcPlacementMismatch)
        );
        assert_eq!(
            check(&manager, NpcPresenceQuery { npc_id: TownNpcId(34), ..query }),
            Err(NpcPresenceError::NpcPlacementMismatch)
        );

        // 即使一次合规移动提交了更新，更新仍追溯至客户端提供的起点。
        let mut reported = movement;
        reported.pos.as_mut().unwrap().x += 1000;
        let result = manager.move_report_at(
            session_id,
            TownMoveReport {
                enter_id: 1,
                client_seq: 1,
                sample_frame: 1,
                movement: Some(reported.clone()),
                ..Default::default()
            },
            Instant::now(),
        );
        assert!(result.correction.is_none());
        let scene_id = manager.player_scenes[&player_id];
        assert_eq!(
            manager.scenes[&scene_id].players[&player_id].movement.pos,
            reported.pos.unwrap()
        );
        assert_eq!(check(&manager, query), Err(NpcPresenceError::UnverifiedPosition));

        // 被拒尝试的高水位不能代替已接受的入场编号。
        entry.enter_id = 2;
        entry.map_id = 0;
        assert_eq!(
            manager.enter_scene(1, game_instance, entry.clone()).response.code,
            400
        );
        assert_eq!(check(&manager, query), Err(NpcPresenceError::UnverifiedPosition));
        assert_eq!(
            check(&manager, NpcPresenceQuery { accepted_enter_id: 2, ..query }),
            Err(NpcPresenceError::StaleEntry)
        );
        entry.enter_id = 3;
        entry.map_id = map_id.0;
        assert_eq!(
            manager.enter_scene(1, game_instance, entry.clone()).response.code,
            0
        );
        assert_eq!(manager.player_scenes[&player_id], scene_id);
        assert_eq!(check(&manager, query), Err(NpcPresenceError::StaleEntry));
        let current = NpcPresenceQuery { accepted_enter_id: 3, ..query };
        assert_eq!(check(&manager, current), Err(NpcPresenceError::UnverifiedPosition));

        manager.leave_scene(game_instance, TownLeaveSceneReq { player_id, session_id });
        assert_eq!(check(&manager, current), Err(NpcPresenceError::NotInTown));

        entry.enter_id = 4;
        assert_eq!(manager.enter_scene(1, game_instance, entry).response.code, 0);
        assert_ne!(manager.player_scenes[&player_id], scene_id);
        assert_eq!(check(&manager, current), Err(NpcPresenceError::StaleEntry));
    }
}
