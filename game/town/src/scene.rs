mod aoi;
mod attempts;
mod membership;
mod motion;
mod presence;
mod standing;
#[cfg(test)]
mod tests;

use attempts::EntryAttempts;
use membership::Admission;
use motion::{MotionStream, StatePacket};
use standing::{EntryPosition, PositionProvenance, ReturnAnchor};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use backend_framework::session::{BackendSession, town_game_work_is_current};
use protocol::message_map::MessageType;
use protocol::town::{
    ScenePlayerAppearancePush, ScenePlayerEnterPush, ScenePlayerLeavePush, ScenePlayerStatesPush,
    TownMoveReport, TownPositionCorrectionPush, TownStateEntry,
};
use protocol::town_internal::{
    TownEnterSceneReq, TownEnterSceneResp, TownLeaveSceneReq, TownLeaveSceneResp,
    TownSameScenePlayersReq, TownSameScenePlayersResp, TownScenePlayersReq, TownScenePlayersResp,
    TownUpdateAppearanceReq,
};
use protocol::types::{SceneInfo, TownAppearance, TownPlayerInfo};
use tracing::warn;

use crate::rules::{AcceptedMovement, AoiConfig, SceneKey, SyncConfig, validate_movement};
use crate::spatial_grid::SpatialGrid;
use crate::tables::TownTables;

#[derive(Clone)]
struct Player {
    session_id: u32,
    enter_id: u64,
    // game 重连会丢弃其会话状态，按进入请求的来源清理，避免残留幽灵玩家。
    game_instance_id: u32,
    appearance: TownAppearance,
    movement: AcceptedMovement,
    position_provenance: PositionProvenance,
    motion: MotionStream,
    /// 当前 AOI 邻居（开启 AOI 时维护）。
    neighbors: HashSet<i64>,
    /// 上次接受移动上报的时刻（用于位移预算的时间间隔累积）。
    last_report_at: Instant,
    /// 位移预算（token bucket，像素）。随上报消耗、随时间恢复；可信锚入场不预支。
    move_budget_px: f32,
    /// 待客户端确认的校正序号（已下发的最近一次校正的 client_seq）。
    pending_correction_seq: Option<u32>,
}

impl Player {
    fn to_info(&self, player_id: i64) -> TownPlayerInfo {
        TownPlayerInfo {
            player_id,
            appearance: Some(self.appearance.clone()),
            movement: Some(self.movement.to_proto()),
            motion_seq: self.motion.seq,
        }
    }
}

#[derive(Default)]
struct PushBatch {
    /// 接收方编号在生成批次时固定，旧批次不能在发送时改贴新入场编号。
    player_enter: Vec<(u32, ScenePlayerEnterPush)>,
    player_leave: Vec<(u32, ScenePlayerLeavePush)>,
    player_appearance: Vec<(u32, ScenePlayerAppearancePush)>,
    player_states: Vec<(u32, ScenePlayerStatesPush)>,
}

impl PushBatch {
    fn enter(&mut self, receiver: &Player, info: TownPlayerInfo) {
        self.player_enter.push((
            receiver.session_id,
            ScenePlayerEnterPush {
                enter_id: receiver.enter_id,
                player: Some(info),
            },
        ));
    }

    fn leave(&mut self, receiver: &Player, player_id: i64) {
        self.player_leave.push((
            receiver.session_id,
            ScenePlayerLeavePush {
                enter_id: receiver.enter_id,
                player_id,
            },
        ));
    }

    fn appearance(&mut self, receiver: &Player, player_id: i64, appearance: TownAppearance) {
        self.player_appearance.push((
            receiver.session_id,
            ScenePlayerAppearancePush {
                enter_id: receiver.enter_id,
                player_id,
                appearance: Some(appearance),
            },
        ));
    }
}

struct EnterSceneResult {
    response: TownEnterSceneResp,
    pushes: PushBatch,
    scene_id: Option<u64>,
}

struct LeaveSceneResult {
    response: TownLeaveSceneResp,
    pushes: PushBatch,
}

#[derive(Default)]
struct MoveReportResult {
    correction: Option<TownPositionCorrectionPush>,
    pushes: PushBatch,
}

struct Scene {
    key: SceneKey,
    info: SceneInfo,
    players: HashMap<i64, Player>,
    grid: Option<SpatialGrid>,
}

struct SceneManager {
    tables: Arc<TownTables>,
    next_scene_id: u64,
    scenes_by_key: HashMap<SceneKey, u64>,
    scenes: HashMap<u64, Scene>,
    player_scenes: HashMap<i64, u64>,
    session_players: HashMap<u32, i64>,
    attempts: EntryAttempts,
    config: SyncConfig,
    aoi: Option<AoiConfig>,
}

fn valid_appearance(appearance: Option<TownAppearance>) -> Option<TownAppearance> {
    appearance.filter(|a| a.current_weapon_id.is_some_and(|id| id >= 0))
}

impl SceneManager {
    fn new(config: SyncConfig, tables: Arc<TownTables>) -> Self {
        config.validate().expect("invalid town sync configuration");
        Self {
            tables,
            next_scene_id: 0,
            scenes_by_key: HashMap::new(),
            scenes: HashMap::new(),
            player_scenes: HashMap::new(),
            session_players: HashMap::new(),
            attempts: EntryAttempts::default(),
            config,
            aoi: config.aoi(),
        }
    }

    fn enter_scene(
        &mut self,
        instance_id: u32,
        game_instance_id: u32,
        req: TownEnterSceneReq,
    ) -> EnterSceneResult {
        self.enter_with_position(instance_id, game_instance_id, req, EntryPosition::SyncOnly)
    }

    fn enter_with_position(
        &mut self,
        instance_id: u32,
        game_instance_id: u32,
        req: TownEnterSceneReq,
        position: EntryPosition,
    ) -> EnterSceneResult {
        let reject = |code: i32, message: &str| EnterSceneResult {
            response: TownEnterSceneResp {
                enter_id: req.enter_id,
                code,
                message: message.to_string(),
                town_instance_id: instance_id,
                scene: None,
                players: vec![],
            },
            pushes: PushBatch::default(),
            scene_id: None,
        };
        if position != EntryPosition::SyncOnly
            && let Err((code, message)) = self.check_standing_entry_owner(
                req.session_id,
                req.player_id,
                game_instance_id,
            )
        {
            return reject(code, message);
        }
        if let Err((code, message)) =
            self.consume_attempt(req.session_id, req.enter_id, game_instance_id)
        {
            return reject(code, message);
        }
        let key = match SceneKey::from_parts(
            req.r#type,
            req.map_id,
            req.owner_uid,
            req.player_id,
            &self.tables,
        ) {
            Ok(key) => key,
            Err(message) => return reject(400, message),
        };
        let (movement, position_provenance) = match self.resolve_entry_position(
            position,
            key,
            game_instance_id,
            &req,
        ) {
            Ok(position) => position,
            Err((code, message)) => return reject(code, message),
        };
        let Some(appearance) = valid_appearance(req.appearance) else {
            return reject(400, "missing or invalid current weapon");
        };
        // 在移除原角色、切房或转移来源归属前预留基线，序号耗尽时保留原场景及订阅。
        let previous_seq = match self.player_scenes.get(&req.player_id) {
            Some(scene_id) => self.scenes[scene_id].players[&req.player_id].motion.seq,
            None => self.attempts.departed_seq(req.session_id, req.player_id),
        };
        let Some(motion) = MotionStream::enter(req.player_id, previous_seq, &movement) else {
            return reject(409, "motion sequence exhausted");
        };
        let entry = Admission {
            key,
            session_id: req.session_id,
            player_id: req.player_id,
            enter_id: req.enter_id,
            game_instance_id,
            movement,
            position_provenance,
            motion,
            appearance,
        };
        self.attempts.accept(req.session_id, req.player_id, game_instance_id);
        let mut pushes = PushBatch::default();
        let scene_id = self.admit(entry, &mut pushes);
        EnterSceneResult {
            response: self.enter_response(instance_id, scene_id, req.player_id),
            pushes,
            scene_id: Some(scene_id),
        }
    }

    fn leave_scene(&mut self, game_instance_id: u32, req: TownLeaveSceneReq) -> LeaveSceneResult {
        let mut pushes = PushBatch::default();
        match self.session_players.get(&req.session_id).copied() {
            Some(player_id) if player_id == req.player_id => {
                let scene = &self.scenes[&self.player_scenes[&player_id]];
                let player = &scene.players[&player_id];
                if player.game_instance_id != game_instance_id {
                    return LeaveSceneResult {
                        response: TownLeaveSceneResp {
                            code: 403,
                            message: "requester game instance mismatch".to_string(),
                        },
                        pushes,
                    };
                }
                let anchor = ReturnAnchor::capture(scene.key, player);
                self.remove_player(player_id, &mut pushes);
                self.attempts.set_return_anchor(player_id, anchor);
            }
            Some(_) => {
                return LeaveSceneResult {
                    response: TownLeaveSceneResp {
                        code: 403,
                        message: "session player mismatch".to_string(),
                    },
                    pushes,
                };
            }
            None => {}
        }

        LeaveSceneResult {
            response: TownLeaveSceneResp {
                code: 0,
                message: String::new(),
            },
            pushes,
        }
    }

    fn leave_session(&mut self, session_id: u32) -> PushBatch {
        self.attempts.disconnect(session_id);
        let mut pushes = PushBatch::default();
        if let Some(player_id) = self.session_players.get(&session_id).copied() {
            self.remove_player(player_id, &mut pushes);
        }
        pushes
    }

    fn leave_game_instance(&mut self, game_instance_id: u32) -> PushBatch {
        self.attempts.disconnect_game(game_instance_id);
        let players: Vec<i64> = self
            .scenes
            .values()
            .flat_map(|scene| scene.players.iter())
            .filter(|(_, player)| player.game_instance_id == game_instance_id)
            .map(|(player_id, _)| *player_id)
            .collect();
        let mut pushes = PushBatch::default();
        for player_id in players {
            self.remove_player(player_id, &mut pushes);
        }
        pushes
    }

    fn move_report(&mut self, session_id: u32, report: TownMoveReport) -> MoveReportResult {
        self.move_report_at(session_id, report, Instant::now())
    }

    fn move_report_at(
        &mut self,
        session_id: u32,
        report: TownMoveReport,
        now: Instant,
    ) -> MoveReportResult {
        let mut result = MoveReportResult::default();
        let Some(player_id) = self.session_players.get(&session_id).copied() else {
            warn!(
                "ignored town move report for unknown session {}",
                session_id
            );
            return result;
        };
        let Some(scene_id) = self.player_scenes.get(&player_id).copied() else {
            warn!(
                "ignored town move report without scene session {}",
                session_id
            );
            return result;
        };

        let Some(reported) = report.movement.filter(|movement| movement.pos.is_some()) else {
            return result;
        };
        if let Err(message) = self.config.check_movement_fields(&reported) {
            warn!(
                "dropped town move report seq={} session {}: {}",
                report.client_seq, session_id, message
            );
            return result;
        }
        let reported: AcceptedMovement = reported.into();

        {
            let Some(scene) = self.scenes.get_mut(&scene_id) else {
                return result;
            };
            let Some(player) = scene.players.get_mut(&player_id) else {
                return result;
            };
            if report.enter_id != player.enter_id {
                return result;
            }

            // 校正确认：若上一份校正尚未被客户端确认，丢弃中间在途上报，
            // 既不校验也不更新权威状态，同时不推进预算累积时间（时间继续累积预算）。
            if let Some(pending) = player.pending_correction_seq
                && report.ack_correction_seq != pending
            {
                return result;
            }

            let elapsed = now.saturating_duration_since(player.last_report_at);
            let Some((next_seq, frames)) = player.motion.accept_report(
                report.client_seq,
                report.sample_frame,
                elapsed,
                player.movement.moving,
                player.pending_correction_seq.is_some()
                    || (player.movement.moving && !reported.moving),
            ) else {
                return result;
            };
            let budget = self
                .config
                .replenished_budget_px(player.move_budget_px, elapsed);
            let validate =
                validate_movement(&player.movement, &reported, budget, self.config.bounds);
            player.move_budget_px = validate.remaining_budget_px;
            player.last_report_at = now;
            player.pending_correction_seq = validate.corrected.then_some(report.client_seq);

            // 原地移动帧和转向仍有表现意义；相同的静止 ACK 只提交水位与预算。
            if !validate.corrected
                && !validate.accepted.moving
                && validate.accepted == player.movement
            {
                return result;
            }

            if let Some(grid) = &mut scene.grid {
                grid.move_player(player_id, &player.movement.pos, &validate.accepted.pos);
            }
            // 已接受的位置沿原入场锚继承来源；校正不是新的可信锚，普通同步也不会提升来源。
            player.movement = validate.accepted;
            player.motion.enqueue(
                player_id,
                &player.movement,
                next_seq,
                if validate.corrected { 0 } else { frames },
            );
            if validate.corrected {
                result.correction = Some(TownPositionCorrectionPush {
                    enter_id: report.enter_id,
                    client_seq: report.client_seq,
                    pos: Some(player.movement.pos.clone()),
                });
            }
        }

        if let Some(aoi) = self.aoi {
            self.scenes
                .get_mut(&scene_id)
                .expect("scene must exist for accepted movement")
                .refresh_interest(player_id, aoi, true, &mut result.pushes);
        }

        result
    }

    /// 外观与运动状态使用相同订阅关系。
    fn update_appearance(
        &mut self,
        game_instance_id: u32,
        req: TownUpdateAppearanceReq,
    ) -> PushBatch {
        let mut pushes = PushBatch::default();
        let Some(player_id) = self.session_players.get(&req.session_id).copied() else {
            warn!(
                "ignored town appearance update for unknown session {}",
                req.session_id
            );
            return pushes;
        };
        if player_id != req.player_id {
            warn!(
                "ignored town appearance update with player mismatch session {}",
                req.session_id
            );
            return pushes;
        }
        let Some(scene_id) = self.player_scenes.get(&player_id).copied() else {
            return pushes;
        };
        let Some(scene) = self.scenes.get_mut(&scene_id) else {
            return pushes;
        };
        let Some(player) = scene.players.get_mut(&player_id) else {
            return pushes;
        };
        if player.game_instance_id != game_instance_id {
            warn!(
                "ignored town appearance update from non-owning game instance {} session {}",
                game_instance_id, req.session_id
            );
            return pushes;
        }
        let Some(appearance) = valid_appearance(req.appearance) else {
            warn!("ignored town appearance with missing or invalid current weapon");
            return pushes;
        };
        player.appearance = appearance;

        let appearance = player.appearance.clone();
        for (_, other) in scene.interested_players(player_id) {
            pushes.appearance(other, player_id, appearance.clone());
        }
        pushes
    }

    fn tick(&mut self, server_time_ms: u64) -> PushBatch {
        let mut pushes = PushBatch::default();

        let mut by_receiver: HashMap<(u32, u64), StatePacket> = HashMap::new();
        for scene in self.scenes.values_mut() {
            let ready: Vec<i64> = scene
                .players
                .iter()
                .filter(|(_, player)| !player.motion.pending.is_empty())
                .map(|(id, _)| *id)
                .collect();
            for player_id in ready {
                let player = scene.players.get_mut(&player_id).unwrap();
                let size = player.motion.stamp_batch(server_time_ms);
                let entries = &scene.players[&player_id].motion.pending;
                for (_, other) in scene.interested_players(player_id) {
                    let batch = by_receiver
                        .entry((other.session_id, other.enter_id))
                        .or_insert_with(|| StatePacket::new(other.enter_id, self.config.tick_ms));
                    if let Some(full) = batch.append(entries, size) {
                        pushes.player_states.push((other.session_id, full));
                    }
                }
                scene
                    .players
                    .get_mut(&player_id)
                    .unwrap()
                    .motion
                    .pending
                    .clear();
            }
        }

        for ((session_id, _), batch) in by_receiver {
            pushes.player_states.push((session_id, batch.push));
        }
        pushes
    }

    fn clear(&mut self) {
        self.scenes_by_key.clear();
        self.scenes.clear();
        self.player_scenes.clear();
        self.session_players.clear();
        self.attempts.clear();
    }

    fn enter_response(
        &self,
        instance_id: u32,
        scene_id: u64,
        player_id: i64,
    ) -> TownEnterSceneResp {
        let scene = self
            .scenes
            .get(&scene_id)
            .expect("scene must exist for response");
        TownEnterSceneResp {
            enter_id: scene.players[&player_id].enter_id,
            code: 0,
            message: String::new(),
            town_instance_id: instance_id,
            scene: Some(scene.info.clone()),
            // 自身状态保留在进入响应中，其余条目严格对应已建立的订阅。
            players: std::iter::once(scene.players[&player_id].to_info(player_id))
                .chain(
                    scene
                        .interested_players(player_id)
                        .map(|(id, player)| player.to_info(id)),
                )
                .collect(),
        }
    }
}

pub(crate) struct TownShared {
    session: Arc<BackendSession>,
    instance_id: u32,
    // 状态变更与同步入发送队列共用锁，避免并发任务把进入/离开/状态推送倒序发送。
    manager: Mutex<SceneManager>,
}

impl TownShared {
    pub(crate) fn new(
        session: Arc<BackendSession>,
        instance_id: u32,
        config: SyncConfig,
        tables: Arc<TownTables>,
    ) -> Arc<Self> {
        Arc::new_cyclic(move |weak| {
            let shared = Self {
                session,
                instance_id,
                manager: Mutex::new(SceneManager::new(config, tables)),
            };
            spawn_tick_task(weak.clone(), config);
            shared
        })
    }

    pub(crate) fn enter_scene(
        &self,
        game_instance_id: u32,
        req: TownEnterSceneReq,
    ) -> TownEnterSceneResp {
        let mut manager = self.manager.lock().unwrap();
        // Cleanup takes this same lock. An earlier commit is cleaned up, a later one must
        // observe revocation before consuming the entry attempt. The dispatcher omits its reply.
        if !town_game_work_is_current() {
            return TownEnterSceneResp {
                code: 409,
                message: "stale game source".into(),
                enter_id: req.enter_id,
                town_instance_id: self.instance_id,
                ..Default::default()
            };
        }
        let result = manager.enter_scene(self.instance_id, game_instance_id, req);
        self.send_pushes(result.pushes);
        drop(manager);
        result.response
    }

    pub(crate) fn leave_scene(
        &self,
        game_instance_id: u32,
        req: TownLeaveSceneReq,
    ) -> TownLeaveSceneResp {
        let mut manager = self.manager.lock().unwrap();
        if !town_game_work_is_current() {
            return TownLeaveSceneResp {
                code: 409,
                message: "stale game source".into(),
            };
        }
        let result = manager.leave_scene(game_instance_id, req);
        self.send_pushes(result.pushes);
        drop(manager);
        result.response
    }

    pub(crate) fn same_scene_players(
        &self,
        game_instance_id: u32,
        req: TownSameScenePlayersReq,
    ) -> TownSameScenePlayersResp {
        self.manager
            .lock()
            .unwrap()
            .same_scene_players(game_instance_id, req)
    }

    pub(crate) fn scene_players(
        &self,
        game_instance_id: u32,
        req: TownScenePlayersReq,
    ) -> TownScenePlayersResp {
        self.manager
            .lock()
            .unwrap()
            .scene_players(game_instance_id, req)
    }

    pub(crate) fn leave_session(&self, session_id: u32) {
        let mut manager = self.manager.lock().unwrap();
        let pushes = manager.leave_session(session_id);
        self.send_pushes(pushes);
        drop(manager);
    }

    pub(crate) fn leave_game_instance(&self, game_instance_id: u32) {
        let mut manager = self.manager.lock().unwrap();
        let pushes = manager.leave_game_instance(game_instance_id);
        self.send_pushes(pushes);
        drop(manager);
    }

    pub(crate) fn move_report(&self, session_id: u32, report: TownMoveReport) {
        let mut manager = self.manager.lock().unwrap();
        let result = manager.move_report(session_id, report);
        if let Some(correction) = result.correction {
            self.session.send_msg(
                &MessageType::TownTownPositionCorrectionPush(correction),
                0,
                session_id,
            );
        }
        self.send_pushes(result.pushes);
        drop(manager);
    }

    pub(crate) fn update_appearance(&self, game_instance_id: u32, req: TownUpdateAppearanceReq) {
        let mut manager = self.manager.lock().unwrap();
        if !town_game_work_is_current() {
            return;
        }
        let pushes = manager.update_appearance(game_instance_id, req);
        self.send_pushes(pushes);
        drop(manager);
    }

    fn tick(&self) {
        let now_ms = epoch_ms();
        let mut manager = self.manager.lock().unwrap();
        let pushes = manager.tick(now_ms);
        self.send_pushes(pushes);
        drop(manager);
    }

    pub(crate) fn clear(&self) {
        self.manager.lock().unwrap().clear();
    }

    fn send_pushes(&self, pushes: PushBatch) {
        for (session_id, push) in pushes.player_enter {
            self.session
                .send_msg(&MessageType::TownScenePlayerEnterPush(push), 0, session_id);
        }
        for (session_id, push) in pushes.player_leave {
            self.session
                .send_msg(&MessageType::TownScenePlayerLeavePush(push), 0, session_id);
        }
        for (session_id, push) in pushes.player_appearance {
            self.session.send_msg(
                &MessageType::TownScenePlayerAppearancePush(push),
                0,
                session_id,
            );
        }
        for (session_id, push) in pushes.player_states {
            self.session
                .send_msg(&MessageType::TownScenePlayerStatesPush(push), 0, session_id);
        }
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn spawn_tick_task(weak: std::sync::Weak<TownShared>, config: SyncConfig) {
    let period = std::time::Duration::from_millis(config.tick_ms);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let Some(shared) = weak.upgrade() else {
                break;
            };
            shared.tick();
        }
    });
}
