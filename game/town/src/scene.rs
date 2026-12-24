mod aoi;
mod attempts;
mod membership;
mod presence;
#[cfg(test)]
mod tests;

use attempts::EntryAttempts;
use membership::Admission;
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
    /// 自上次广播后是否发生变化（send-on-change）。
    dirty: bool,
    /// 当前 AOI 邻居（开启 AOI 时维护）。
    neighbors: HashSet<i64>,
    /// 上次接受移动上报的时刻（用于位移预算的时间间隔累积）。
    last_report_at: Instant,
    /// 位移预算（token bucket，像素）。进入场景时置满，随上报消耗、随时间恢复。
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
        };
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
        let movement = req.movement.unwrap_or_default();
        if let Err(message) = self.config.check_movement_fields(&movement) {
            return reject(400, message);
        }
        let Some(appearance) = valid_appearance(req.appearance) else {
            return reject(400, "missing or invalid current weapon");
        };
        let entry = Admission {
            key,
            session_id: req.session_id,
            player_id: req.player_id,
            enter_id: req.enter_id,
            game_instance_id,
            movement: movement.into(),
            appearance,
        };
        self.attempts.accept(req.session_id, game_instance_id);
        let mut pushes = PushBatch::default();
        let scene_id = self.admit(entry, &mut pushes);
        EnterSceneResult {
            response: self.enter_response(instance_id, scene_id, req.player_id),
            pushes,
        }
    }

    fn leave_scene(&mut self, game_instance_id: u32, req: TownLeaveSceneReq) -> LeaveSceneResult {
        let mut pushes = PushBatch::default();
        match self.session_players.get(&req.session_id).copied() {
            Some(player_id) if player_id == req.player_id => {
                let owner = self.scenes[&self.player_scenes[&player_id]].players[&player_id]
                    .game_instance_id;
                if owner != game_instance_id {
                    return LeaveSceneResult {
                        response: TownLeaveSceneResp {
                            code: 403,
                            message: "requester game instance mismatch".to_string(),
                        },
                        pushes,
                    };
                }
                self.remove_player(player_id, &mut pushes);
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

        let reported = report.movement.unwrap_or_default();
        if let Err(message) = self.config.check_movement_fields(&reported) {
            warn!(
                "dropped town move report seq={} session {}: {}",
                report.client_seq, session_id, message
            );
            return result;
        }
        let reported: AcceptedMovement = reported.into();

        let (accepted, corrected) = {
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
            if let Some(pending) = player.pending_correction_seq {
                if report.ack_correction_seq < pending {
                    warn!(
                        "dropped town move report seq={} ack={} while correction seq={} pending",
                        report.client_seq, report.ack_correction_seq, pending
                    );
                    return result;
                }
                player.pending_correction_seq = None;
            }

            // 预算恢复：按服务端接收时间间隔累积，再 cap 到突发上限。
            let budget = self.config.replenished_budget_px(
                player.move_budget_px,
                now.saturating_duration_since(player.last_report_at),
            );
            let validate =
                validate_movement(&player.movement, &reported, budget, self.config.bounds);
            player.move_budget_px = validate.remaining_budget_px;

            if let Some(grid) = &mut scene.grid {
                grid.move_player(player_id, &player.movement.pos, &validate.accepted.pos);
            }
            player.movement = validate.accepted.clone();
            player.last_report_at = now;
            if validate.corrected {
                player.pending_correction_seq = Some(report.client_seq);
            }
            player.dirty = true;
            (validate.accepted, validate.corrected)
        };

        if corrected {
            result.correction = Some(TownPositionCorrectionPush {
                enter_id: report.enter_id,
                client_seq: report.client_seq,
                pos: Some(accepted.pos),
            });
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

        let mut by_receiver: HashMap<(u32, u64), Vec<TownStateEntry>> = HashMap::new();
        for scene in self.scenes.values_mut() {
            let dirty: Vec<i64> = scene
                .players
                .iter()
                .filter(|(_, player)| player.dirty)
                .map(|(id, _)| *id)
                .collect();
            for player_id in dirty {
                let player = &scene.players[&player_id];
                let entry = TownStateEntry {
                    player_id,
                    server_time_ms,
                    movement: Some(player.movement.to_proto()),
                };
                for (_, other) in scene.interested_players(player_id) {
                    by_receiver
                        .entry((other.session_id, other.enter_id))
                        .or_default()
                        .push(entry.clone());
                }
                scene.players.get_mut(&player_id).unwrap().dirty = false;
            }
        }

        for ((session_id, enter_id), entries) in by_receiver {
            pushes.player_states.push((
                session_id,
                ScenePlayerStatesPush {
                    enter_id,
                    players: entries,
                },
            ));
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
