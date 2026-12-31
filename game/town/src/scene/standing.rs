use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::town_game_work_is_current;
use protocol::town_internal::{
    TownEnterStandingSceneReq, TownEnterStandingSceneResp, town_enter_standing_scene_req::Anchor,
};
use protocol::types::{SceneEnterType, TownMovement, TownVec3};

use crate::rules::{AcceptedMovement, SceneKey};
use crate::tables::TownMapId;

use super::{Player, SceneManager, TownEnterSceneReq, TownEnterSceneResp, TownShared};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PositionProvenance {
    SyncOnly,
    ServerAnchored,
}

impl PositionProvenance {
    pub(super) fn initial_move_budget(self, config: crate::rules::SyncConfig) -> f32 {
        match self {
            Self::SyncOnly => config.budget_cap_px(),
            // 新可信入场不预支突发位移；从锚提交起按服务端经过时间积累。
            Self::ServerAnchored => 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EntryPosition {
    SyncOnly,
    MapSpawn,
    Return { departed_enter_id: u64 },
}

pub(super) struct ReturnAnchor {
    pub(super) session_id: u32,
    pub(super) game_instance_id: u32,
    map_id: TownMapId,
    enter_id: u64,
    pos: TownVec3,
    facing: i32,
}

impl ReturnAnchor {
    pub(super) fn capture(key: SceneKey, player: &Player) -> Option<Self> {
        let SceneKey::Map(map_id) = key else {
            return None;
        };
        Some(Self {
            session_id: player.session_id,
            game_instance_id: player.game_instance_id,
            map_id: TownMapId(map_id),
            enter_id: player.enter_id,
            pos: player.proven_standing_position()?.clone(),
            facing: player.movement.facing,
        })
    }
}

impl Player {
    pub(super) fn proven_standing_position(&self) -> Option<&TownVec3> {
        // 预算校验和校正只约束上一接受坐标之后的位移，不能证明客户端提供的起点。
        match self.position_provenance {
            PositionProvenance::SyncOnly => None,
            PositionProvenance::ServerAnchored => Some(&self.movement.pos),
        }
    }
}

impl TownShared {
    /// 独立的 Game 转场入口；不接受客户端坐标、朝向或速度。
    pub(crate) fn standing_entry_rpc(
        &self,
        source: ServerSource,
        req: TownEnterStandingSceneReq,
    ) -> TownEnterStandingSceneResp {
        let enter_id = req.enter_id;
        let reject = |code, message: &str| self.reject_standing_entry(enter_id, code, message);
        let Ok(game_instance_id) = u32::try_from(source.instance_id) else {
            return reject(403, "standing entry requires a concrete game instance");
        };
        if source.service_id != SERVICE_ID_GAME {
            return reject(403, "standing entry requires a game source");
        }
        let mut manager = self.manager.lock().unwrap();
        if !town_game_work_is_current() {
            return reject(409, "stale game source");
        }
        let position = match req.anchor {
            Some(Anchor::MapSpawn(_)) => EntryPosition::MapSpawn,
            Some(Anchor::DepartedEnterId(departed_enter_id))
                if departed_enter_id > 0 && departed_enter_id < enter_id =>
            {
                EntryPosition::Return { departed_enter_id }
            }
            _ => return reject(400, "missing or invalid standing entry anchor"),
        };
        let result = manager.enter_with_position(
            self.instance_id,
            game_instance_id,
            TownEnterSceneReq {
                enter_id: req.enter_id,
                session_id: req.session_id,
                player_id: req.player_id,
                r#type: SceneEnterType::Map as i32,
                map_id: req.map_id,
                appearance: req.appearance,
                ..Default::default()
            },
            position,
        );
        self.send_pushes(result.pushes);
        TownEnterStandingSceneResp {
            entry: Some(result.response),
            scene_id: result.scene_id,
        }
    }

    fn reject_standing_entry(
        &self,
        enter_id: u64,
        code: i32,
        message: &str,
    ) -> TownEnterStandingSceneResp {
        TownEnterStandingSceneResp {
            entry: Some(TownEnterSceneResp {
                code,
                message: message.into(),
                enter_id,
                town_instance_id: self.instance_id,
                ..Default::default()
            }),
            scene_id: None,
        }
    }
}

impl SceneManager {
pub(super) fn check_standing_entry_owner(
        &self,
        session_id: u32,
        player_id: i64,
        game_instance_id: u32,
    ) -> Result<(), (i32, &'static str)> {
        if session_id == 0 || player_id <= 0 {
            return Err((400, "invalid standing entry identity"));
        }
        if self
            .session_players
            .get(&session_id)
            .is_some_and(|id| *id != player_id)
        {
            return Err((403, "session player mismatch"));
        }
        if let Some(scene_id) = self.player_scenes.get(&player_id) {
            let player = &self.scenes[scene_id].players[&player_id];
            if player.session_id != session_id || player.game_instance_id != game_instance_id {
                return Err((403, "standing entry owner mismatch"));
            }
        }
        if self
            .attempts
            .latest(session_id)
            .is_some_and(|a| a.game_instance_id != game_instance_id)
        {
            return Err((403, "standing entry game instance mismatch"));
        }
        Ok(())
    }

    pub(super) fn resolve_entry_position(
        &self,
        intent: EntryPosition,
        key: SceneKey,
        game_instance_id: u32,
        req: &TownEnterSceneReq,
    ) -> Result<(AcceptedMovement, PositionProvenance), (i32, &'static str)> {
        if intent == EntryPosition::SyncOnly {
            let movement = req.movement.clone().unwrap_or_default();
            self.config
                .check_movement_fields(&movement)
                .map_err(|message| (400, message))?;
            return Ok((movement.into(), PositionProvenance::SyncOnly));
        }
        if req.movement.is_some() {
            return Err((400, "standing entry must not provide movement"));
        }
        let SceneKey::Map(map_id) = key else {
            return Err((400, "standing entry requires a town map"));
        };
        let map_id = TownMapId(map_id);
        let (pos, facing) = match intent {
            EntryPosition::SyncOnly => unreachable!(),
            EntryPosition::MapSpawn => {
                let anchor = self
                    .tables
                    .spawn_anchor(map_id)
                    .ok_or((409, "town spawn anchor unavailable"))?;
                (&anchor.pos, anchor.facing)
            }
            EntryPosition::Return { departed_enter_id } => {
                if self.player_scenes.contains_key(&req.player_id) {
                    return Err((409, "standing return requires a departed player"));
                }
                let anchor = self
                    .attempts
                    .return_anchor(req.player_id)
                    .filter(|anchor| {
                        anchor.session_id == req.session_id
                            && anchor.game_instance_id == game_instance_id
                            && anchor.enter_id == departed_enter_id
                            && anchor.map_id == map_id
                    })
                    .ok_or((409, "verified town return anchor unavailable"))?;
                (&anchor.pos, anchor.facing)
            }
        };
        // 可信锚必须本就在边界内，不能经 clamp 从边界外跳到另一处并获得授权。
        if self.config.bounds.is_some_and(|b| {
            !(b.min_x..=b.max_x).contains(&pos.x)
                || !(b.min_y..=b.max_y).contains(&pos.y)
                || !(b.min_z..=b.max_z).contains(&pos.z)
        }) {
            return Err((409, "town standing anchor outside scene bounds"));
        }
        let movement = TownMovement {
            pos: Some(pos.clone()),
            facing,
            ..Default::default()
        };
        Ok((movement.into(), PositionProvenance::ServerAnchored))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use protocol::{town::TownMoveReport, town_internal::TownLeaveSceneReq, types::TownAppearance};

    use crate::rules::SyncConfig;
    use crate::tables::{TownNpcId, TownNpcSlot, TownTables};
    use crate::tables::npc_presence::{NpcInteractionBounds, NpcPresenceError, NpcPresenceQuery};
    use crate::scene::presence::VerifiedNpcRange;

    use super::*;

    const SESSION: u32 = 11;
    const PLAYER: i64 = 22;
    const GAME: u32 = 3;
    const TOWN: u32 = 2;
    const MAP: u32 = 41;
    const NPC: TownNpcId = TownNpcId(4);
    const SLOT: TownNpcSlot = TownNpcSlot(1);

    fn manager() -> SceneManager {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AxmolFighter-Config/table");
        SceneManager::new(
            SyncConfig { max_speed: 100.0, tolerance: 1.0, burst_seconds: 1.0, ..Default::default() },
            Arc::new(TownTables::load(&dir).unwrap()),
        )
    }

    fn pos(x: i32, z: i32) -> TownVec3 {
        TownVec3 { x, y: 0, z }
    }

    fn entry(enter_id: u64, map_id: u32) -> TownEnterSceneReq {
        TownEnterSceneReq {
            enter_id,
            session_id: SESSION,
            player_id: PLAYER,
            r#type: SceneEnterType::Map as i32,
            map_id,
            appearance: Some(TownAppearance { current_weapon_id: Some(0), ..Default::default() }),
            ..Default::default()
        }
    }

    fn player(m: &SceneManager) -> &Player {
        &m.scenes[&m.player_scenes[&PLAYER]].players[&PLAYER]
    }

    fn check(m: &SceneManager, accepted_enter_id: u64, map_id: u32) -> Result<VerifiedNpcRange, NpcPresenceError> {
        m.check_npc_presence(
            GAME,
            NpcPresenceQuery { session_id: SESSION, player_id: PLAYER, accepted_enter_id, map_id: TownMapId(map_id), slot: SLOT, npc_id: NPC },
            NpcInteractionBounds { half_x_px: 100, half_z_px: 40 },
        )
    }

    fn report(enter_id: u64, client_seq: u32, ack_correction_seq: u32, position: TownVec3) -> TownMoveReport {
        TownMoveReport {
            enter_id,
            client_seq,
            sample_frame: u64::from(client_seq),
            ack_correction_seq,
            movement: Some(TownMovement { pos: Some(position), facing: 1, ..Default::default() }),
            ..Default::default()
        }
    }

    fn leave(m: &mut SceneManager) {
        assert_eq!(m.leave_scene(GAME, TownLeaveSceneReq { session_id: SESSION, player_id: PLAYER }).response.code, 0);
    }

    #[test]
    fn trusted_map_spawn_can_walk_to_configured_npc_and_return_to_corrected_position() {
        let mut m = manager();
        let result = m.enter_with_position(TOWN, GAME, entry(1, MAP), EntryPosition::MapSpawn);
        assert_eq!(result.response.code, 0);
        assert_eq!(result.response.players[0].movement.as_ref().unwrap().pos, Some(pos(850_000, 200_000)));
        let scene_id = m.player_scenes[&PLAYER].try_into().unwrap();
        assert_eq!(check(&m, 1, MAP), Ok(VerifiedNpcRange::OutOfRange(scene_id)));
        assert_eq!(check(&m, 1, 42), Err(NpcPresenceError::WrongScene));
        assert_eq!(player(&m).move_budget_px, 0.0);
        let now = player(&m).last_report_at;
        m.move_report_at(SESSION, report(99, 1, 0, pos(524_000, 236_000)), now);
        assert_eq!(player(&m).proven_standing_position(), Some(&pos(850_000, 200_000)));

        for (i, x, z) in [(1, 760_000, 200_000), (2, 670_000, 200_000), (3, 580_000, 200_000)] {
            let result = m.move_report_at(SESSION, report(1, i, 0, pos(x, z)), now + Duration::from_secs(u64::from(i)));
            assert!(result.correction.is_none());
            assert_eq!(player(&m).proven_standing_position(), Some(&pos(x, z)));
        }
        assert_eq!(check(&m, 1, MAP), Ok(VerifiedNpcRange::InRange(scene_id)));

        // 报告超出预算时，继承的是已截断坐标，不是报告目标或额外的客户端 ACK。
        let correction = m.move_report_at(
            SESSION,
            report(1, 4, 0, pos(100_000, 200_000)),
            now + Duration::from_secs(4),
        ).correction.unwrap();
        let corrected = correction.pos.unwrap();
        assert_eq!(corrected, pos(480_000, 200_000));
        m.move_report_at(SESSION, report(1, 5, 0, pos(524_000, 236_000)), now + Duration::from_secs(5));
        assert_eq!(player(&m).proven_standing_position(), Some(&corrected));
        assert_eq!(check(&m, 1, MAP), Ok(VerifiedNpcRange::InRange(scene_id)));

        leave(&mut m);
        assert_eq!(check(&m, 1, MAP), Err(NpcPresenceError::NotInTown));
        let intent = EntryPosition::Return { departed_enter_id: 1 };
        assert_eq!(m.enter_with_position(TOWN, GAME, entry(2, 42), intent).response.code, 409);
        assert_eq!(m.enter_with_position(TOWN, GAME, entry(3, MAP), EntryPosition::Return { departed_enter_id: 2 }).response.code, 409);
        assert_eq!(m.enter_with_position(TOWN, GAME + 1, entry(4, MAP), intent).response.code, 403);
        assert_eq!(m.enter_with_position(TOWN, GAME, entry(4, MAP), intent).response.code, 0);
        assert_eq!(player(&m).proven_standing_position(), Some(&corrected));
        assert_eq!(player(&m).pending_correction_seq, None);
        assert_eq!(check(&m, 1, MAP), Err(NpcPresenceError::StaleEntry));
        let returned_scene_id = m.player_scenes[&PLAYER].try_into().unwrap();
        assert_eq!(check(&m, 4, MAP), Ok(VerifiedNpcRange::InRange(returned_scene_id)));
        leave(&mut m);
        assert_eq!(m.enter_with_position(TOWN, GAME, entry(5, MAP), intent).response.code, 409);
    }

    #[test]
    fn ordinary_entry_cannot_claim_or_replay_standing_anchor() {
        let mut m = manager();
        let mut req = entry(1, MAP);
        let forged = pos(524_000, 236_000);
        req.movement = report(1, 1, 0, forged.clone()).movement;
        assert_eq!(m.enter_with_position(TOWN, GAME, req.clone(), EntryPosition::MapSpawn).response.code, 400);
        req.enter_id = 2;
        assert_eq!(m.enter_scene(TOWN, GAME, req.clone()).response.code, 0);
        assert_eq!(player(&m).movement.pos, forged);
        assert_eq!(check(&m, 2, MAP), Err(NpcPresenceError::UnverifiedPosition));
        let now = Instant::now();
        assert!(m.move_report_at(SESSION, report(2, 1, 0, pos(50_000, 236_000)), now).correction.is_some());
        assert_eq!(player(&m).proven_standing_position(), None);
        leave(&mut m);
        assert_eq!(m.enter_with_position(TOWN, GAME, entry(3, MAP), EntryPosition::Return { departed_enter_id: 2 }).response.code, 409);

        assert_eq!(m.enter_with_position(TOWN, GAME, entry(4, MAP), EntryPosition::MapSpawn).response.code, 0);
        leave(&mut m);
        // 一次成功普通入场烧掉旧锚，普通返城仍可携带坐标但不恢复可信性。
        req.enter_id = 5;
        assert_eq!(m.enter_scene(TOWN, GAME, req).response.code, 0);
        assert_eq!(check(&m, 5, MAP), Err(NpcPresenceError::UnverifiedPosition));
        leave(&mut m);
        assert_eq!(m.enter_with_position(TOWN, GAME, entry(6, MAP), EntryPosition::Return { departed_enter_id: 4 }).response.code, 409);
    }

    #[test]
    fn return_anchor_is_revoked_by_session_game_or_player_replacement() {
        for revoke in 0..4 {
            let mut m = manager();
            assert_eq!(m.enter_with_position(TOWN, GAME, entry(1, MAP), EntryPosition::MapSpawn).response.code, 0);
            leave(&mut m);
            match revoke {
                0 => { m.leave_session(SESSION); }
                1 => { m.leave_game_instance(GAME); }
                2 => m.clear(),
                3 => {
                    let mut takeover = entry(1, MAP);
                    takeover.session_id = SESSION + 1;
                    assert_eq!(m.enter_scene(TOWN, GAME, takeover).response.code, 0);
                    m.leave_session(SESSION + 1);
                }
                _ => unreachable!(),
            }
            let intent = EntryPosition::Return { departed_enter_id: 1 };
            let result = m.enter_with_position(TOWN, GAME, entry(2, MAP), intent);
            assert_eq!(result.response.code, 409);
            assert_eq!(check(&m, 2, MAP), Err(NpcPresenceError::NotInTown));
        }
    }

    #[test]
    fn ordinary_same_scene_reentry_replaces_provenance_without_moving_to_spawn() {
        let mut m = manager();
        let spawned = m.enter_with_position(TOWN, GAME, entry(1, MAP), EntryPosition::MapSpawn);
        assert_eq!(spawned.response.code, 0);
        let scene_id = m.player_scenes[&PLAYER];
        let mut req = entry(2, MAP);
        let ordinary = pos(524_000, 236_000);
        req.movement = report(2, 1, 0, ordinary.clone()).movement;
        assert_eq!(m.enter_scene(TOWN, GAME, req).response.code, 0);
        assert_eq!(m.player_scenes[&PLAYER], scene_id);
        assert_eq!(player(&m).movement.pos, ordinary);
        assert_eq!(check(&m, 1, MAP), Err(NpcPresenceError::StaleEntry));
        assert_eq!(check(&m, 2, MAP), Err(NpcPresenceError::UnverifiedPosition));
    }

}
