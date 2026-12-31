use super::{MotionStream, Player, PositionProvenance, PushBatch, Scene, SceneManager};
use crate::rules::{AcceptedMovement, SceneKey};
use crate::spatial_grid::SpatialGrid;
use protocol::types::TownAppearance;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

pub(super) struct Admission {
    pub(super) key: SceneKey,
    pub(super) session_id: u32,
    pub(super) player_id: i64,
    pub(super) enter_id: u64,
    pub(super) game_instance_id: u32,
    pub(super) appearance: TownAppearance,
    pub(super) movement: AcceptedMovement,
    pub(super) position_provenance: PositionProvenance,
    pub(super) motion: MotionStream,
}

impl SceneManager {
    pub(super) fn admit(&mut self, entry: Admission, pushes: &mut PushBatch) -> u64 {
        if let Some(old_player_id) = self.session_players.get(&entry.session_id).copied()
            && old_player_id != entry.player_id
        {
            self.remove_player(old_player_id, pushes);
        }
        if let Some(scene_id) = self.scenes_by_key.get(&entry.key).copied()
            && self.player_scenes.get(&entry.player_id).copied() == Some(scene_id)
        {
            self.reenter(scene_id, entry, pushes);
            return scene_id;
        }

        self.remove_player(entry.player_id, pushes);
        // 移除旧位置可能回收空场景，目标场景在之后才取得/创建。
        let scene_id = self.ensure_scene(entry.key);

        {
            let scene = self
                .scenes
                .get_mut(&scene_id)
                .expect("scene must exist after ensure_scene");
            if let Some(grid) = &mut scene.grid {
                grid.insert(entry.player_id, &entry.movement.pos);
            }
            scene.players.insert(
                entry.player_id,
                Player {
                    session_id: entry.session_id,
                    enter_id: entry.enter_id,
                    game_instance_id: entry.game_instance_id,
                    appearance: entry.appearance,
                    motion: entry.motion,
                    movement: entry.movement,
                    position_provenance: entry.position_provenance,
                    neighbors: HashSet::new(),
                    last_report_at: Instant::now(),
                    move_budget_px: entry.position_provenance.initial_move_budget(self.config),
                    pending_correction_seq: None,
                },
            );
            scene.subscribe_new(entry.player_id, self.aoi, pushes);
        }
        self.player_scenes.insert(entry.player_id, scene_id);
        self.session_players
            .insert(entry.session_id, entry.player_id);
        scene_id
    }

    fn ensure_scene(&mut self, key: SceneKey) -> u64 {
        if let Some(scene_id) = self.scenes_by_key.get(&key).copied() {
            return scene_id;
        }

        self.next_scene_id = self.next_scene_id.saturating_add(1);
        let scene_id = self.next_scene_id;
        self.scenes_by_key.insert(key, scene_id);
        self.scenes.insert(
            scene_id,
            Scene {
                key,
                info: key.scene_info(),
                players: HashMap::new(),
                grid: self.aoi.map(|aoi| SpatialGrid::new(aoi.enter_radius)),
            },
        );
        scene_id
    }

    fn reenter(&mut self, scene_id: u64, entry: Admission, pushes: &mut PushBatch) {
        let Admission {
            player_id,
            session_id,
            enter_id,
            game_instance_id,
            appearance,
            movement,
            position_provenance,
            motion,
            ..
        } = entry;
        let scene = self
            .scenes
            .get_mut(&scene_id)
            .expect("scene must exist for player_scenes entry");
        let player = scene
            .players
            .get_mut(&player_id)
            .expect("player must exist for re-entry");
        self.session_players.remove(&player.session_id);
        if let Some(grid) = &mut scene.grid {
            grid.move_player(player_id, &player.movement.pos, &movement.pos);
        }
        player.session_id = session_id;
        player.enter_id = enter_id;
        player.game_instance_id = game_instance_id;
        player.appearance = appearance;
        player.motion = motion;
        player.movement = movement;
        player.position_provenance = position_provenance;
        player.last_report_at = Instant::now();
        player.move_budget_px = position_provenance.initial_move_budget(self.config);
        player.pending_correction_seq = None;
        self.session_players.insert(session_id, player_id);
        scene.resubscribe(player_id, self.aoi, pushes);
    }

    pub(super) fn remove_player(&mut self, player_id: i64, pushes: &mut PushBatch) {
        let Some(scene_id) = self.player_scenes.remove(&player_id) else {
            return;
        };
        let Some(scene) = self.scenes.get_mut(&scene_id) else {
            return;
        };
        let Some(player) = scene.players.remove(&player_id) else {
            return;
        };

        self.session_players.remove(&player.session_id);
        self.attempts
            .record_departure(player.session_id, player_id, player.motion.seq);
        scene.unsubscribe(player_id, &player, pushes);
        // 空场景立即回收：场景键来自客户端（地图 / 家园主人），不回收会无限增长。
        if scene.players.is_empty() {
            let key = self
                .scenes
                .remove(&scene_id)
                .map(|scene| scene.key)
                .expect("scene checked above");
            self.scenes_by_key.remove(&key);
        }
    }
}
