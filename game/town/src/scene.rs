use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use backend_framework::session::BackendSession;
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
use protocol::types::{
    SceneEnterType, SceneInfo, TownAppearance, TownMovement, TownPlayerInfo, TownVec3, TownVel,
};
use tracing::warn;

use crate::spatial_grid::SpatialGrid;
use crate::tables::{TownMapId, TownTables};

/// 坐标/位移定点缩放：真实值 = 字段值 / POSITION_SCALE（1/1000 像素）。
const POSITION_SCALE: f32 = 1000.0;

/// 广播 tick 之间允许的最大服务端时间间隔（毫秒）。用于避免停机/长间隔导致的
/// 位移上限放大到不合理程度。
const MAX_TICK_DELTA_MS: u64 = 10_000;

/// 客户端上报的表现状态名（motion 名）字节上限：该字符串原样广播给场景内其他玩家，
/// 不加限制会被用来放大广播流量与内存占用。
const MAX_STATE_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SceneKey {
    Map(u32),
    Home(u64),
}

impl SceneKey {
    /// 由进入请求确定目标场景。map_id 与 owner_uid 都来自客户端，必须校验：
    /// 地图必须在 town 表中；家园目前只允许进入自己的（没有访问授权关系）。
    fn from_parts(
        scene_type: i32,
        map_id: u32,
        owner_uid: u64,
        player_id: i64,
        tables: &TownTables,
    ) -> Result<Self, &'static str> {
        match SceneEnterType::try_from(scene_type) {
            Ok(SceneEnterType::Map) if map_id == 0 => Err("map_id must be greater than 0"),
            Ok(SceneEnterType::Map) if !tables.has_map(TownMapId(map_id)) => Err("unknown map_id"),
            Ok(SceneEnterType::Map) => Ok(Self::Map(map_id)),
            Ok(SceneEnterType::Home) if owner_uid == 0 => Err("owner_uid must be greater than 0"),
            Ok(SceneEnterType::Home) if u64::try_from(player_id).ok() != Some(owner_uid) => {
                Err("not allowed to enter another player's home")
            }
            Ok(SceneEnterType::Home) => Ok(Self::Home(owner_uid)),
            Ok(SceneEnterType::None) | Err(_) => Err("invalid scene enter type"),
        }
    }

    fn scene_info(self) -> SceneInfo {
        match self {
            Self::Map(map_id) => SceneInfo {
                r#type: SceneEnterType::Map as i32,
                map_id,
                owner_uid: 0,
            },
            Self::Home(owner_uid) => SceneInfo {
                r#type: SceneEnterType::Home as i32,
                map_id: 0,
                owner_uid,
            },
        }
    }
}

/// 场景可选矩形边界（定点坐标）。用于把违规位移 clamp 回边界内。
#[derive(Clone, Copy, Debug)]
pub struct SceneBounds {
    pub min_x: i32,
    pub min_y: i32,
    pub min_z: i32,
    pub max_x: i32,
    pub max_y: i32,
    pub max_z: i32,
}

/// 城镇同步配置（移动校验 / 广播 / AOI）。
#[derive(Clone, Copy, Debug)]
pub struct SyncConfig {
    /// 允许的最大移动速度（像素/秒）。
    pub max_speed: f32,
    /// 位移校验容差（相对 max_speed 的倍数）。
    pub tolerance: f32,
    /// 位移预算（token bucket）的突发时长（秒）。
    pub burst_seconds: f32,
    /// AOI 进入半径（地面 XZ 像素）。与退出半径同时为 0 时整个场景可见。
    pub aoi_radius: f32,
    /// AOI 退出半径（地面 XZ 像素），开启时必须严格大于进入半径。
    pub aoi_leave_radius: f32,
    /// 广播 tick 间隔（毫秒）。
    pub tick_ms: u64,
    /// 场景边界（可选）。None 表示不校验边界。
    pub bounds: Option<SceneBounds>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            max_speed: 600.0,
            tolerance: 1.5,
            burst_seconds: 0.5,
            aoi_radius: 0.0,
            aoi_leave_radius: 0.0,
            tick_ms: 100,
            bounds: None,
        }
    }
}

impl SyncConfig {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if !self.max_speed.is_finite() || self.max_speed <= 0.0 {
            return Err("sync.max_speed must be finite and greater than 0");
        }
        if !self.tolerance.is_finite() || self.tolerance <= 0.0 {
            return Err("sync.tolerance must be finite and greater than 0");
        }
        if !self.burst_seconds.is_finite() || self.burst_seconds <= 0.0 {
            return Err("sync.burst_seconds must be finite and greater than 0");
        }
        if !self.budget_rate_px_per_s().is_finite() || !self.budget_cap_px().is_finite() {
            return Err("sync movement budget must be finite");
        }
        if self.tick_ms < 10 {
            return Err("sync.tick_ms must be at least 10");
        }
        if !self.aoi_radius.is_finite()
            || !self.aoi_leave_radius.is_finite()
            || self.aoi_radius < 0.0
            || self.aoi_leave_radius < 0.0
        {
            return Err("sync AOI radii must be finite and non-negative");
        }
        if self.aoi_radius == 0.0 && self.aoi_leave_radius == 0.0 {
            return Ok(());
        }
        if self.aoi_radius * POSITION_SCALE < 1.0 || self.aoi_leave_radius <= self.aoi_radius {
            return Err("sync AOI requires aoi_radius >= 0.001 and aoi_leave_radius > aoi_radius");
        }
        let enter = (f64::from(self.aoi_radius) * f64::from(POSITION_SCALE)).ceil();
        let leave = (f64::from(self.aoi_leave_radius) * f64::from(POSITION_SCALE)).ceil();
        if leave >= (i64::MAX / 4) as f64 {
            return Err("sync AOI radii exceed the supported fixed-point range");
        }
        if leave <= enter {
            return Err("sync AOI hysteresis must span at least one fixed-point unit");
        }
        Ok(())
    }

    /// 校验客户端上报运动状态中不参与位移校验的字段：状态名长度、速度有限且不超过允许速率。
    fn check_movement_fields(&self, movement: &TownMovement) -> Result<(), &'static str> {
        if movement.state.len() > MAX_STATE_BYTES {
            return Err("movement state is too long");
        }
        if let Some(vel) = &movement.vel {
            if !(vel.x.is_finite() && vel.y.is_finite() && vel.z.is_finite()) {
                return Err("movement velocity is not finite");
            }
            let speed_sq = vel.x * vel.x + vel.y * vel.y + vel.z * vel.z;
            let max_speed = self.budget_rate_px_per_s();
            if speed_sq > max_speed * max_speed {
                return Err("movement velocity exceeds allowed speed");
            }
        }
        Ok(())
    }

    fn aoi(&self) -> Option<AoiConfig> {
        (self.aoi_radius > 0.0).then(|| AoiConfig {
            enter_radius: (f64::from(self.aoi_radius) * f64::from(POSITION_SCALE)).ceil() as i64,
            leave_radius: (f64::from(self.aoi_leave_radius) * f64::from(POSITION_SCALE)).ceil()
                as i64,
        })
    }

    /// 位移预算上限（像素）：max_speed × tolerance × burst_seconds。
    fn budget_cap_px(&self) -> f32 {
        self.max_speed.max(0.0) * self.tolerance * self.burst_seconds.max(0.0)
    }

    /// 位移预算恢复速率（像素/秒）：max_speed × tolerance。
    fn budget_rate_px_per_s(&self) -> f32 {
        self.max_speed.max(0.0) * self.tolerance
    }
}

#[derive(Clone, Copy)]
struct AoiConfig {
    enter_radius: i64,
    leave_radius: i64,
}

/// 高度不影响城镇地面上的订阅；先拓宽再相减，覆盖协议坐标的完整范围。
fn within_ground_radius(a: &TownVec3, b: &TownVec3, radius: i64) -> bool {
    let dx = i128::from(a.x) - i128::from(b.x);
    let dz = i128::from(a.z) - i128::from(b.z);
    dx * dx + dz * dz <= i128::from(radius) * i128::from(radius)
}

/// 服务端保存的「最后接受的权威移动状态」。
#[derive(Clone, Debug)]
pub struct AcceptedMovement {
    pub pos: TownVec3,
    pub facing: i32,
    pub moving: bool,
    pub vel: TownVel,
    pub state: String,
}

impl AcceptedMovement {
    fn to_proto(&self) -> TownMovement {
        TownMovement {
            pos: Some(self.pos.clone()),
            facing: self.facing,
            moving: self.moving,
            vel: Some(self.vel.clone()),
            state: self.state.clone(),
        }
    }
}

impl From<TownMovement> for AcceptedMovement {
    fn from(m: TownMovement) -> Self {
        Self {
            pos: m.pos.unwrap_or_default(),
            facing: m.facing,
            moving: m.moving,
            vel: m.vel.unwrap_or_default(),
            state: m.state,
        }
    }
}

/// 移动校验结果：服务端权威接受的移动状态，以及是否发生了校正（需要回发校正包）。
#[derive(Debug)]
struct ValidateResult {
    accepted: AcceptedMovement,
    corrected: bool,
}

/// 纯函数：校验一次移动上报。
///
/// - `last`：最后一次接受的权威状态（首个上报时与出生状态一致）。
/// - `reported`：客户端本次上报。
/// - `budget`：玩家当前的位移预算（像素）。通过 `&mut` 传入，校验时按接受/截断增减。
/// - `config`：边界/朝向校验配置。
///
/// 校验规则：位移（欧氏距离，像素）不得超过预算；超出则沿方向 clamp 到预算并把预算
/// 清零；随后按可选边界 clamp；朝向非法（非 0/1）归 0。
fn validate_movement(
    last: &AcceptedMovement,
    reported: &AcceptedMovement,
    budget: &mut f32,
    config: &SyncConfig,
) -> ValidateResult {
    let mut accepted = reported.clone();
    let mut corrected = false;

    let dx = i64::from(reported.pos.x) - i64::from(last.pos.x);
    let dy = i64::from(reported.pos.y) - i64::from(last.pos.y);
    let dz = i64::from(reported.pos.z) - i64::from(last.pos.z);
    let dist_sq = i128::from(dx) * i128::from(dx)
        + i128::from(dy) * i128::from(dy)
        + i128::from(dz) * i128::from(dz);
    let dist_px = ((dist_sq as f64).sqrt() / POSITION_SCALE as f64) as f32;

    if dist_px > *budget {
        // 沿方向 clamp 到预算上限（dist_sq > 0，因为超过预算必然有位移）。
        let allowed_scaled = (*budget as f64) * (POSITION_SCALE as f64);
        let allowed_sq = (allowed_scaled * allowed_scaled) as i128;
        let scale = scale_to_allowed(allowed_sq, dist_sq);
        accepted.pos.x = apply_scaled_axis(last.pos.x, dx, scale);
        accepted.pos.y = apply_scaled_axis(last.pos.y, dy, scale);
        accepted.pos.z = apply_scaled_axis(last.pos.z, dz, scale);
        *budget = 0.0;
        corrected = true;
    } else {
        *budget -= dist_px;
    }

    // 可选边界 clamp。
    if let Some(bounds) = config.bounds {
        let clamped_x = accepted.pos.x.clamp(bounds.min_x, bounds.max_x);
        let clamped_y = accepted.pos.y.clamp(bounds.min_y, bounds.max_y);
        let clamped_z = accepted.pos.z.clamp(bounds.min_z, bounds.max_z);
        if clamped_x != accepted.pos.x || clamped_y != accepted.pos.y || clamped_z != accepted.pos.z
        {
            accepted.pos.x = clamped_x;
            accepted.pos.y = clamped_y;
            accepted.pos.z = clamped_z;
            corrected = true;
        }
    }

    // 朝向规范化。
    if accepted.facing != 0 && accepted.facing != 1 {
        accepted.facing = 0;
        corrected = true;
    }

    ValidateResult {
        accepted,
        corrected,
    }
}

/// 给定平方上限与平方距离，返回位移缩放因子（<= 1.0）。
///
/// 零预算 / 零位移返 0 是 clamp 规则本身。`SyncConfig::validate` 已拒绝非有限
/// `max_speed`/`tolerance`/`burst_seconds` 及其乘积（`budget_rate_px_per_s` 与
/// `budget_cap_px`）；本函数只消费该预算与 i32 端点差的 i128 平方，比值开方
/// 在该域内有限，不再把非有限静默成 0。
fn scale_to_allowed(allowed_sq: i128, dist_sq: i128) -> f64 {
    if dist_sq <= 0 || allowed_sq <= 0 {
        return 0.0;
    }
    ((allowed_sq as f64) / (dist_sq as f64)).sqrt().min(1.0)
}

/// 按缩放因子缩放定点位移，并在宽整数上重建坐标，避免 i32 端点差提前收窄。
fn apply_scaled_axis(last: i32, delta: i64, scale: f64) -> i32 {
    let moved = ((delta as f64) * scale).round() as i128;
    (i128::from(last) + moved).clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
}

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

struct EnterAttempt {
    enter_id: u64,
    game_instance_id: u32,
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
    /// (receiver_session, appearance push)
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

/// 移动上报处理结果：可选的校正包 + 待广播批次。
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

impl Scene {
    /// 关闭 AOI 时直接遍历场景；开启时只访问已有订阅，避免每个脏玩家扫描全场。
    fn interested_players(&self, player_id: i64) -> impl Iterator<Item = (i64, &Player)> {
        let (neighbors, everyone) = if self.grid.is_some() {
            (Some(self.players[&player_id].neighbors.iter()), None)
        } else {
            (None, Some(self.players.iter()))
        };
        neighbors
            .into_iter()
            .flatten()
            .map(|id| (*id, &self.players[id]))
            .chain(
                everyone
                    .into_iter()
                    .flatten()
                    .filter(move |(id, _)| **id != player_id)
                    .map(|(id, player)| (*id, player)),
            )
    }

    /// 只有移动者的关系可能变化。已有关系使用退出半径，新关系由附近网格发现。
    fn refresh_interest(
        &mut self,
        player_id: i64,
        aoi: AoiConfig,
        notify_self: bool,
        pushes: &mut PushBatch,
    ) {
        let player = &self.players[&player_id];
        let grid = self.grid.as_ref().expect("AOI scene must have a grid");
        let position = &player.movement.pos;
        let neighbors: HashSet<i64> = grid
            .candidates(position)
            .filter(|id| *id != player_id)
            .filter(|id| {
                within_ground_radius(position, &self.players[id].movement.pos, aoi.enter_radius)
            })
            .chain(player.neighbors.iter().copied().filter(|id| {
                within_ground_radius(position, &self.players[id].movement.pos, aoi.leave_radius)
            }))
            .collect();
        let entering: Vec<i64> = neighbors.difference(&player.neighbors).copied().collect();
        let leaving: Vec<i64> = player.neighbors.difference(&neighbors).copied().collect();
        let session_id = player.session_id;
        let enter_id = player.enter_id;
        let info = player.to_info(player_id);

        for other_id in leaving {
            let other = self
                .players
                .get_mut(&other_id)
                .expect("neighbor must exist");
            other.neighbors.remove(&player_id);
            pushes.leave(other, player_id);
            if notify_self {
                pushes.player_leave.push((
                    session_id,
                    ScenePlayerLeavePush {
                        enter_id,
                        player_id: other_id,
                    },
                ));
            }
        }
        for other_id in entering {
            let other = self
                .players
                .get_mut(&other_id)
                .expect("candidate must exist");
            other.neighbors.insert(player_id);
            pushes.enter(other, info.clone());
            if notify_self {
                pushes.player_enter.push((
                    session_id,
                    ScenePlayerEnterPush {
                        enter_id,
                        player: Some(other.to_info(other_id)),
                    },
                ));
            }
        }
        self.players.get_mut(&player_id).unwrap().neighbors = neighbors;
    }
}

struct SceneManager {
    tables: Arc<TownTables>,
    next_scene_id: u64,
    scenes_by_key: HashMap<SceneKey, u64>,
    scenes: HashMap<u64, Scene>,
    player_scenes: HashMap<i64, u64>,
    session_players: HashMap<u32, i64>,
    /// 每个见过的在线会话只保存最高编号，离场不清除，断连/来源下线时回收。
    session_enter_attempts: HashMap<u32, EnterAttempt>,
    config: SyncConfig,
    aoi: Option<AoiConfig>,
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
            session_enter_attempts: HashMap::new(),
            config,
            aoi: config.aoi(),
        }
    }

    fn session_presence_game_instance(&self, session_id: u32) -> Option<u32> {
        let player_id = *self.session_players.get(&session_id)?;
        Some(self.scenes[&self.player_scenes[&player_id]].players[&player_id].game_instance_id)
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
        if req.enter_id == 0 {
            return reject(400, "enter_id must be greater than 0");
        }
        if self
            .session_enter_attempts
            .get(&req.session_id)
            .is_some_and(|previous| req.enter_id <= previous.enter_id)
        {
            return reject(409, "stale enter_id");
        }
        // 拒绝的尝试仍消耗单调编号，但保留已接受在场（或无在场时上次尝试）的来源；
        // 成功进入才把所有者改成本次请求来源。首次无效尝试记录请求来源。
        let attempt_owner = self
            .session_presence_game_instance(req.session_id)
            .or_else(|| {
                self.session_enter_attempts
                    .get(&req.session_id)
                    .map(|attempt| attempt.game_instance_id)
            })
            .unwrap_or(game_instance_id);
        self.session_enter_attempts.insert(
            req.session_id,
            EnterAttempt {
                enter_id: req.enter_id,
                game_instance_id: attempt_owner,
            },
        );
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
        let movement: AcceptedMovement = movement.into();
        let appearance = req.appearance.unwrap_or_default();
        self.session_enter_attempts
            .get_mut(&req.session_id)
            .expect("enter attempt recorded before validation")
            .game_instance_id = game_instance_id;

        let mut pushes = PushBatch::default();
        if let Some(old_player_id) = self.session_players.get(&req.session_id).copied()
            && old_player_id != req.player_id
        {
            self.remove_player(old_player_id, &mut pushes);
        }
        if let Some(scene_id) = self.scenes_by_key.get(&key).copied()
            && self.player_scenes.get(&req.player_id).copied() == Some(scene_id)
        {
            return self.update_player_in_scene(
                instance_id,
                game_instance_id,
                scene_id,
                req.session_id,
                req.player_id,
                req.enter_id,
                appearance,
                movement,
                pushes,
            );
        }

        self.remove_player(req.player_id, &mut pushes);
        // 移除旧位置可能回收空场景，目标场景在之后才取得/创建。
        let scene_id = self.ensure_scene(key);

        {
            let scene = self
                .scenes
                .get_mut(&scene_id)
                .expect("scene must exist after ensure_scene");
            if let Some(grid) = &mut scene.grid {
                grid.insert(req.player_id, &movement.pos);
            }
            scene.players.insert(
                req.player_id,
                Player {
                    session_id: req.session_id,
                    enter_id: req.enter_id,
                    game_instance_id,
                    appearance,
                    movement,
                    dirty: true,
                    neighbors: HashSet::new(),
                    last_report_at: Instant::now(),
                    move_budget_px: self.config.budget_cap_px(),
                    pending_correction_seq: None,
                },
            );
            if let Some(aoi) = self.aoi {
                // 进入者通过响应取得完整快照，不再发送重复进入推送。
                scene.refresh_interest(req.player_id, aoi, false, &mut pushes);
            } else {
                let info = scene.players[&req.player_id].to_info(req.player_id);
                for (_, other) in scene.interested_players(req.player_id) {
                    pushes.enter(other, info.clone());
                }
            }
        }
        self.player_scenes.insert(req.player_id, scene_id);
        self.session_players.insert(req.session_id, req.player_id);

        EnterSceneResult {
            response: self.enter_response(instance_id, scene_id, req.player_id),
            pushes,
        }
    }

    fn leave_scene(
        &mut self,
        game_instance_id: u32,
        req: TownLeaveSceneReq,
    ) -> LeaveSceneResult {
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

    fn same_scene_players(
        &self,
        game_instance_id: u32,
        req: TownSameScenePlayersReq,
    ) -> TownSameScenePlayersResp {
        let Some(session_player_id) = self.session_players.get(&req.session_id).copied() else {
            return TownSameScenePlayersResp {
                code: 404,
                message: "requester is not in town".to_string(),
                same_scene_player_ids: vec![],
            };
        };
        if session_player_id != req.player_id {
            return TownSameScenePlayersResp {
                code: 403,
                message: "session player mismatch".to_string(),
                same_scene_player_ids: vec![],
            };
        }
        let Some(player) = self
            .player_scenes
            .get(&req.player_id)
            .and_then(|scene_id| self.scenes.get(scene_id))
            .and_then(|scene| scene.players.get(&req.player_id))
        else {
            return TownSameScenePlayersResp {
                code: 404,
                message: "requester is not in town".to_string(),
                same_scene_player_ids: vec![],
            };
        };
        if player.game_instance_id != game_instance_id {
            return TownSameScenePlayersResp {
                code: 403,
                message: "requester game instance mismatch".to_string(),
                same_scene_player_ids: vec![],
            };
        }
        let Some(scene_id) = self.player_scenes.get(&req.player_id).copied() else {
            return TownSameScenePlayersResp {
                code: 404,
                message: "requester is not in town".to_string(),
                same_scene_player_ids: vec![],
            };
        };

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

    fn scene_players(
        &self,
        game_instance_id: u32,
        req: TownScenePlayersReq,
    ) -> TownScenePlayersResp {
        let Some(player_id) = self.session_players.get(&req.session_id).copied() else {
            let attempt = self.session_enter_attempts.get(&req.session_id);
            if attempt.is_some_and(|attempt| attempt.game_instance_id != game_instance_id) {
                return TownScenePlayersResp {
                    code: 403,
                    message: "session game instance mismatch".into(),
                    ..Default::default()
                };
            }
            return TownScenePlayersResp {
                code: 0,
                message: String::new(),
                player_ids: vec![req.player_id],
                scene: None,
                players: vec![],
                enter_ids: vec![attempt.map_or(0, |attempt| attempt.enter_id)],
                accepted_enter_ids: vec![0],
            };
        };
        if player_id != req.player_id {
            return TownScenePlayersResp {
                code: 403,
                message: "session player mismatch".into(),
                player_ids: vec![],
                scene: None,
                players: vec![],
                enter_ids: vec![],
                accepted_enter_ids: vec![],
            };
        }
        let Some(scene_id) = self.player_scenes.get(&player_id).copied() else {
            return TownScenePlayersResp {
                code: 404,
                message: "requester is not in town".into(),
                player_ids: vec![],
                scene: None,
                players: vec![],
                enter_ids: vec![],
                accepted_enter_ids: vec![],
            };
        };
        let scene = &self.scenes[&scene_id];
        if scene.players[&player_id].game_instance_id != game_instance_id {
            return TownScenePlayersResp {
                code: 403,
                message: "requester game instance mismatch".into(),
                player_ids: vec![],
                scene: None,
                players: vec![],
                enter_ids: vec![],
                accepted_enter_ids: vec![],
            };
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
            .map(|id| self.session_enter_attempts[&scene.players[id].session_id].enter_id)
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
        }
    }

    fn leave_session(&mut self, session_id: u32) -> PushBatch {
        self.session_enter_attempts.remove(&session_id);
        let mut pushes = PushBatch::default();
        if let Some(player_id) = self.session_players.get(&session_id).copied() {
            self.remove_player(player_id, &mut pushes);
        }
        pushes
    }

    fn leave_game_instance(&mut self, game_instance_id: u32) -> PushBatch {
        self.session_enter_attempts
            .retain(|_, attempt| attempt.game_instance_id != game_instance_id);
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

    /// 处理一次移动上报：校验 → 更新权威状态 → 生成校正/广播。
    fn move_report(&mut self, session_id: u32, report: TownMoveReport) -> MoveReportResult {
        self.move_report_at(session_id, report, Instant::now())
    }

    /// `move_report` 的内层实现，`now` 显式传入以便测试注入时间。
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

        // 校验并更新权威状态（借用 scene 可变）。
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
            let elapsed_ms = now
                .saturating_duration_since(player.last_report_at)
                .as_millis()
                .min(MAX_TICK_DELTA_MS as u128) as u64;
            let elapsed_s = elapsed_ms as f32 / 1000.0;
            let gain = self.config.budget_rate_px_per_s() * elapsed_s;
            player.move_budget_px = (player.move_budget_px + gain).min(self.config.budget_cap_px());

            let validate = validate_movement(
                &player.movement,
                &reported,
                &mut player.move_budget_px,
                &self.config,
            );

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
        player.appearance = req.appearance.unwrap_or_default();

        let appearance = player.appearance.clone();
        for (_, other) in scene.interested_players(player_id) {
            pushes.appearance(other, player_id, appearance.clone());
        }
        pushes
    }

    /// 服务端广播 tick：把「发生变化」的玩家批量下发给同场景（AOI 内）其他客户端。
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
        self.session_enter_attempts.clear();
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

    fn update_player_in_scene(
        &mut self,
        instance_id: u32,
        game_instance_id: u32,
        scene_id: u64,
        session_id: u32,
        player_id: i64,
        enter_id: u64,
        appearance: TownAppearance,
        movement: AcceptedMovement,
        mut pushes: PushBatch,
    ) -> EnterSceneResult {
        let scene = self
            .scenes
            .get_mut(&scene_id)
            .expect("scene must exist for player_scenes entry");
        let player = scene
            .players
            .get_mut(&player_id)
            .expect("player must exist for re-entry");
        let old_neighbors = player.neighbors.clone();
        self.session_players.remove(&player.session_id);
        if let Some(grid) = &mut scene.grid {
            grid.move_player(player_id, &player.movement.pos, &movement.pos);
        }
        player.session_id = session_id;
        player.enter_id = enter_id;
        player.game_instance_id = game_instance_id;
        player.appearance = appearance;
        player.movement = movement;
        player.dirty = true;
        player.last_report_at = Instant::now();
        player.move_budget_px = self.config.budget_cap_px();
        player.pending_correction_seq = None;
        self.session_players.insert(session_id, player_id);
        if let Some(aoi) = self.aoi {
            scene.refresh_interest(player_id, aoi, false, &mut pushes);
        }
        // 新邻居已收到完整进入快照；保留的邻居还需获知重新进入时更新的外观。
        let appearance = scene.players[&player_id].appearance.clone();
        for (other_id, other) in scene.interested_players(player_id) {
            if self.aoi.is_none() || old_neighbors.contains(&other_id) {
                pushes.appearance(other, player_id, appearance.clone());
            }
        }

        EnterSceneResult {
            response: self.enter_response(instance_id, scene_id, player_id),
            pushes,
        }
    }

    fn remove_player(&mut self, player_id: i64, pushes: &mut PushBatch) {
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
        if let Some(grid) = &mut scene.grid {
            grid.remove(player_id, &player.movement.pos);
            for other_id in &player.neighbors {
                let other = scene
                    .players
                    .get_mut(other_id)
                    .expect("neighbor must exist");
                other.neighbors.remove(&player_id);
                pushes.leave(other, player_id);
            }
        } else {
            for other in scene.players.values() {
                pushes.leave(other, player_id);
            }
        }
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
            // 启动固定频率广播 tick。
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

/// 返回当前 Unix 毫秒时间戳。
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 启动固定频率广播 tick 任务。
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tables() -> Arc<TownTables> {
        Arc::new(TownTables::from_ids([TownMapId(1001), TownMapId(1002)]).unwrap())
    }

    // 测试位置以像素表示，按定点缩放（1/1000 像素）转换为协议定点单位。
    fn px(v: i32) -> i32 {
        v * 1000
    }

    fn vec3(x: i32, y: i32, z: i32) -> TownVec3 {
        TownVec3 {
            x: px(x),
            y: px(y),
            z: px(z),
        }
    }

    fn mov(pos: TownVec3) -> AcceptedMovement {
        AcceptedMovement {
            pos,
            facing: 1,
            moving: false,
            vel: TownVel::default(),
            state: "idle".to_string(),
        }
    }

    fn appearance(class_id: i32, name: &str) -> TownAppearance {
        TownAppearance {
            class_id,
            name: name.to_string(),
            level: 1,
            fashions: vec![],
            pet_id: 0,
            base_skins: vec![],
            armament_id: 0,
        }
    }

    fn enter_map(session_id: u32, player_id: i64, map_id: u32, pos: TownVec3) -> TownEnterSceneReq {
        TownEnterSceneReq {
            enter_id: 1,
            session_id,
            player_id,
            r#type: SceneEnterType::Map as i32,
            map_id,
            owner_uid: 0,
            movement: Some(TownMovement {
                pos: Some(pos),
                facing: 1,
                moving: false,
                vel: Some(TownVel::default()),
                state: "idle".to_string(),
            }),
            appearance: Some(appearance(1, "p")),
        }
    }

    fn scene_players_req(
        session_id: u32,
        player_id: i64,
        subscribed_only: bool,
    ) -> TownScenePlayersReq {
        TownScenePlayersReq {
            session_id,
            player_id,
            subscribed_only,
        }
    }

    fn report(pos: TownVec3, seq: u32) -> TownMoveReport {
        report_with_ack(pos, seq, 0)
    }

    fn report_with_ack(pos: TownVec3, seq: u32, ack_correction_seq: u32) -> TownMoveReport {
        TownMoveReport {
            enter_id: 1,
            client_seq: seq,
            client_time_ms: 0,
            ack_correction_seq,
            movement: Some(TownMovement {
                pos: Some(pos),
                facing: 1,
                moving: true,
                vel: Some(TownVel::default()),
                state: "walk".to_string(),
            }),
        }
    }

    /// 读取玩家当前权威位置（定点）。
    fn player_pos(manager: &SceneManager, player_id: i64) -> TownVec3 {
        let scene_id = *manager.player_scenes.get(&player_id).unwrap();
        let scene = manager.scenes.get(&scene_id).unwrap();
        scene.players.get(&player_id).unwrap().movement.pos.clone()
    }

    /// 覆盖玩家的上次上报时刻（用于注入历史时间）。
    fn set_player_last_report(manager: &mut SceneManager, player_id: i64, at: Instant) {
        let scene_id = *manager.player_scenes.get(&player_id).unwrap();
        let scene = manager.scenes.get_mut(&scene_id).unwrap();
        scene.players.get_mut(&player_id).unwrap().last_report_at = at;
    }

    /// 校验测试用配置：max_speed=1000, tolerance=1.0, burst=0.5 → 预算上限 500px、恢复 1000px/s。
    fn validate_config() -> SyncConfig {
        SyncConfig {
            max_speed: 1000.0,
            tolerance: 1.0,
            burst_seconds: 0.5,
            aoi_radius: 0.0,
            aoi_leave_radius: 0.0,
            tick_ms: 100,
            bounds: None,
        }
    }

    fn aoi_config() -> SyncConfig {
        SyncConfig {
            aoi_radius: 10.0,
            aoi_leave_radius: 12.0,
            ..validate_config()
        }
    }

    fn snapshot_ids(response: &TownEnterSceneResp) -> HashSet<i64> {
        response
            .players
            .iter()
            .map(|player| player.player_id)
            .collect()
    }

    fn enter_pairs(pushes: &PushBatch) -> HashSet<(u32, i64)> {
        pushes
            .player_enter
            .iter()
            .map(|(sid, push)| (*sid, push.player.as_ref().unwrap().player_id))
            .collect()
    }

    fn state_pairs(pushes: &PushBatch) -> HashSet<(u32, i64)> {
        pushes
            .player_states
            .iter()
            .flat_map(|(sid, push)| push.players.iter().map(|entry| (*sid, entry.player_id)))
            .collect()
    }

    fn leave_pairs(pushes: &PushBatch) -> HashSet<(u32, i64)> {
        pushes
            .player_leave
            .iter()
            .map(|(sid, push)| (*sid, push.player_id))
            .collect()
    }

    fn attempt(req: TownEnterSceneReq, enter_id: u64) -> TownEnterSceneReq {
        TownEnterSceneReq { enter_id, ..req }
    }

    fn player_neighbors(manager: &SceneManager, player_id: i64) -> &HashSet<i64> {
        &manager.scenes[&manager.player_scenes[&player_id]].players[&player_id].neighbors
    }

    fn displacement_px(from: &TownVec3, to: &TownVec3) -> f64 {
        let dx = i128::from(to.x) - i128::from(from.x);
        let dy = i128::from(to.y) - i128::from(from.y);
        let dz = i128::from(to.z) - i128::from(from.z);
        ((dx * dx + dy * dy + dz * dz) as f64).sqrt() / f64::from(POSITION_SCALE)
    }

    // ── 校验：预算 clamp 与校正 ──────────────────────────────

    #[test]
    fn validate_clamps_excessive_displacement() {
        let config = validate_config();
        let last = mov(vec3(0, 0, 0));
        // 预算 1000px；上报 2000px 应被 clamp 回 1000px 处，预算清零。
        let reported = mov(vec3(2000, 0, 0));
        let mut budget = 1000.0;
        let result = validate_movement(&last, &reported, &mut budget, &config);
        assert!(result.corrected);
        assert_eq!(result.accepted.pos.x, px(1000));
        assert_eq!(result.accepted.pos.y, 0);
        assert_eq!(budget, 0.0);
    }

    #[test]
    fn validate_accepts_within_budget() {
        let config = validate_config();
        let last = mov(vec3(0, 0, 0));
        let reported = mov(vec3(500, 0, 0));
        let mut budget = 1000.0;
        let result = validate_movement(&last, &reported, &mut budget, &config);
        assert!(!result.corrected);
        assert_eq!(result.accepted.pos.x, px(500));
        assert_eq!(budget, 500.0);
    }

    #[test]
    fn validate_normalizes_bad_facing() {
        let config = SyncConfig::default();
        let last = mov(vec3(0, 0, 0));
        let mut reported = mov(vec3(0, 0, 0));
        reported.facing = 5;
        let mut budget = 100.0;
        let result = validate_movement(&last, &reported, &mut budget, &config);
        assert!(result.corrected);
        assert_eq!(result.accepted.facing, 0);
    }

    #[test]
    fn validate_clamps_to_bounds() {
        let config = SyncConfig {
            bounds: Some(SceneBounds {
                min_x: px(0),
                min_y: px(0),
                min_z: px(0),
                max_x: px(100),
                max_y: px(100),
                max_z: px(100),
            }),
            ..SyncConfig::default()
        };
        let last = mov(vec3(0, 0, 0));
        let reported = mov(vec3(500, 0, 0));
        // 预算充足（1000px）时不触发速度 clamp，但超出 max_x=100px 边界，应被 clamp。
        let mut budget = 1000.0;
        let result = validate_movement(&last, &reported, &mut budget, &config);
        assert!(result.corrected);
        assert_eq!(result.accepted.pos.x, px(100));
    }

    #[test]
    fn validate_extreme_i32_axis_and_diagonal_deltas_stay_finite_and_budget_bounded() {
        // 修复前：先做 i32 相减再拓宽，debug 溢出 panic、release 回绕；各轴平方饱和后再相加仍会溢出。
        let config = validate_config();
        let cap = config.budget_cap_px();
        let extremes = [
            (
                TownVec3 {
                    x: i32::MIN,
                    y: i32::MIN,
                    z: i32::MIN,
                },
                TownVec3 {
                    x: i32::MAX,
                    y: i32::MAX,
                    z: i32::MAX,
                },
            ),
            (
                TownVec3 {
                    x: i32::MAX,
                    y: i32::MAX,
                    z: i32::MAX,
                },
                TownVec3 {
                    x: i32::MIN,
                    y: i32::MIN,
                    z: i32::MIN,
                },
            ),
            (
                TownVec3 {
                    x: i32::MIN,
                    y: i32::MAX,
                    z: i32::MIN,
                },
                TownVec3 {
                    x: i32::MAX,
                    y: i32::MIN,
                    z: i32::MAX,
                },
            ),
            (
                TownVec3 {
                    x: i32::MIN,
                    y: 0,
                    z: 0,
                },
                TownVec3 {
                    x: i32::MAX,
                    y: 0,
                    z: 0,
                },
            ),
            (
                TownVec3 {
                    x: i32::MAX,
                    y: 0,
                    z: 0,
                },
                TownVec3 {
                    x: i32::MIN,
                    y: 0,
                    z: 0,
                },
            ),
            (
                TownVec3 {
                    x: 0,
                    y: i32::MIN,
                    z: 0,
                },
                TownVec3 {
                    x: 0,
                    y: i32::MAX,
                    z: 0,
                },
            ),
            (
                TownVec3 {
                    x: 0,
                    y: 0,
                    z: i32::MAX,
                },
                TownVec3 {
                    x: 0,
                    y: 0,
                    z: i32::MIN,
                },
            ),
        ];
        for (from, to) in extremes {
            let last = mov(from.clone());
            let reported = mov(to);
            let mut budget = cap;
            let result = validate_movement(&last, &reported, &mut budget, &config);
            assert!(result.corrected);
            assert_eq!(budget, 0.0);
            let dist = displacement_px(&last.pos, &result.accepted.pos);
            assert!(dist.is_finite());
            assert!(dist <= f64::from(cap) + 0.01);
        }

        let last = mov(TownVec3 {
            x: i32::MAX - px(10),
            y: i32::MIN + px(10),
            z: 0,
        });
        let reported = mov(TownVec3 {
            x: i32::MAX - px(5),
            y: i32::MIN + px(15),
            z: 0,
        });
        let mut budget = cap;
        let result = validate_movement(&last, &reported, &mut budget, &config);
        assert!(!result.corrected);
        assert_eq!(result.accepted.pos, reported.pos);
        assert!(budget < cap);
        assert!(budget > 0.0);
    }

    #[test]
    fn move_report_extreme_i32_delta_clamps_without_wrap_and_keeps_aoi() {
        // 修复前：完整 i32 端点差在校正重建时收窄，AOI 刷新也会踩到溢出路径。
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        let origin = TownVec3 {
            x: i32::MIN,
            y: i32::MIN,
            z: i32::MIN,
        };
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, origin.clone()));
        manager.enter_scene(
            7,
            1,
            enter_map(
                11,
                101,
                1001,
                TownVec3 {
                    x: i32::MIN + px(1),
                    y: i32::MIN,
                    z: i32::MIN,
                },
            ),
        );
        let result = manager.move_report(
            10,
            report(
                TownVec3 {
                    x: i32::MAX,
                    y: i32::MAX,
                    z: i32::MAX,
                },
                1,
            ),
        );
        assert!(result.correction.is_some());
        let pos = player_pos(&manager, 100);
        let dist = displacement_px(&origin, &pos);
        assert!(dist.is_finite());
        assert!(dist <= f64::from(validate_config().budget_cap_px()) + 0.01);
        assert!(manager.player_scenes.contains_key(&100));
        assert!(manager.player_scenes.contains_key(&101));
    }

    // ── 移动上报：位移预算（token bucket） ───────────────────

    #[test]
    fn move_report_burst_absorbs_bunched_reports() {
        let mut manager = SceneManager::new(validate_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

        let base = Instant::now();
        // 注入 1 秒历史时间，使预算累积到上限（500px）。
        set_player_last_report(&mut manager, 100, base - std::time::Duration::from_secs(1));

        // 两次诚实上报几乎同时到达（~0 间隔）：预算吸收突发，均不应校正。
        let r1 = manager.move_report_at(10, report(vec3(55, 0, 0), 1), base);
        assert!(r1.correction.is_none());
        let r2 = manager.move_report_at(
            10,
            report(vec3(110, 0, 0), 2),
            base + std::time::Duration::from_millis(1),
        );
        assert!(r2.correction.is_none());
        assert_eq!(player_pos(&manager, 100), vec3(110, 0, 0));
    }

    #[test]
    fn move_report_clamps_teleport_jump_to_budget() {
        let mut manager = SceneManager::new(validate_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

        // 进入场景预算置满（500px）；传送级跳跃应被 clamp 到预算上限并校正。
        let result = manager.move_report(10, report(vec3(10000, 0, 0), 1));
        assert!(result.correction.is_some());
        let correction = result.correction.unwrap();
        assert_eq!(correction.client_seq, 1);
        assert_eq!(correction.pos, Some(vec3(500, 0, 0)));
        assert_eq!(player_pos(&manager, 100), vec3(500, 0, 0));
    }

    // ── 校正确认：丢弃在途上报 ───────────────────────────────

    #[test]
    fn move_report_drops_stale_ack_and_processes_acked() {
        let mut manager = SceneManager::new(validate_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

        let base = Instant::now();
        // 传送级跳跃 → 校正到预算上限（500px），pending = seq 1。
        let r1 = manager.move_report_at(10, report(vec3(10000, 0, 0), 1), base);
        assert!(r1.correction.is_some());
        assert_eq!(player_pos(&manager, 100), vec3(500, 0, 0));

        // 在途报告（ack=0 < pending=1）应被丢弃：位置不变、无新校正、预算时间不推进。
        let r2 = manager.move_report_at(
            10,
            report(vec3(9000, 0, 0), 2),
            base + std::time::Duration::from_millis(10),
        );
        assert!(r2.correction.is_none());
        assert_eq!(player_pos(&manager, 100), vec3(500, 0, 0));

        // 1 秒后 ack>=pending 的报告被正常处理（预算已恢复，小位移直接接受）。
        let r3 = manager.move_report_at(
            10,
            report_with_ack(vec3(600, 0, 0), 3, 1),
            base + std::time::Duration::from_secs(1),
        );
        assert!(r3.correction.is_none());
        assert_eq!(player_pos(&manager, 100), vec3(600, 0, 0));
    }

    // ── send-on-change 批处理 ───────────────────────────────

    #[test]
    fn tick_batches_only_changed_players() {
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));

        // 首次 tick：两者都刚进入（dirty），应各自广播给对方。
        let pushes = manager.tick(1_000);
        // 玩家 100 与 101 各自收到一条 states 批次。
        assert_eq!(pushes.player_states.len(), 2);

        // 第二次 tick：无人变化，无广播。
        let pushes = manager.tick(2_000);
        assert!(pushes.player_states.is_empty());
    }

    // ── AOI 进入/离开 ───────────────────────────────────────

    #[test]
    fn batches_capture_recipient_entry_ids_and_keep_them_after_same_session_retry() {
        let session = BackendSession::new(backend_framework::service_id::SERVICE_ID_TOWN, 7);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        session.set_gateway_tx(sender);
        let shared = TownShared {
            session,
            instance_id: 7,
            manager: Mutex::new(SceneManager::new(aoi_config(), test_tables())),
        };
        let mut manager = shared.manager.lock().unwrap();
        let initial =
            manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 10));
        assert_eq!(initial.response.enter_id, 10);
        let second =
            manager.enter_scene(7, 1, attempt(enter_map(11, 101, 1001, vec3(1, 0, 0)), 20));
        assert_eq!(second.response.enter_id, 20);
        assert_eq!(second.pushes.player_enter[0].1.enter_id, 10);
        let mut batches = vec![second.pushes, manager.tick(1)];
        for (session_id, player_id) in [(10, 100), (11, 101)] {
            batches.push(manager.update_appearance(1, TownUpdateAppearanceReq {
                session_id,
                player_id,
                appearance: Some(appearance(2, "updated")),
            }));
        }
        let leaving = manager.move_report(
            11,
            TownMoveReport {
                enter_id: 20,
                ..report(vec3(20, 0, 0), 1)
            },
        );
        assert_eq!(leaving.pushes.player_leave.len(), 2);
        batches.push(leaving.pushes);
        batches.push(
            manager
                .move_report(
                    11,
                    TownMoveReport {
                        enter_id: 20,
                        ..report(vec3(1, 0, 0), 2)
                    },
                )
                .pushes,
        );
        let retry = manager.enter_scene(7, 1, attempt(enter_map(11, 101, 1001, vec3(1, 0, 0)), 21));
        assert_eq!(retry.response.enter_id, 21);
        assert_eq!(
            manager.scenes[&manager.player_scenes[&101]].players[&101].enter_id,
            21
        );
        drop(manager);

        // 故意在重入后才发送之前生成的四类批次，旧离开通知也必须保持旧编号。
        for batch in batches {
            shared.send_pushes(batch);
        }
        let mut kinds = HashSet::new();
        while let Ok(data) = receiver.try_recv() {
            let mut bytes = data.as_ref().into();
            let frame = backend_framework::codec::try_extract_frame(&mut bytes)
                .unwrap()
                .unwrap();
            let (enter_id, kind) = match protocol::message_map::decode_message(
                u32::from(frame.msg_id),
                &frame.payload,
            )
            .unwrap()
            {
                MessageType::TownScenePlayerEnterPush(push) => (push.enter_id, "enter"),
                MessageType::TownScenePlayerLeavePush(push) => (push.enter_id, "leave"),
                MessageType::TownScenePlayerAppearancePush(push) => (push.enter_id, "appearance"),
                MessageType::TownScenePlayerStatesPush(push) => (push.enter_id, "states"),
                _ => panic!("unexpected town push"),
            };
            assert_eq!(enter_id, if frame.session_id == 10 { 10 } else { 20 });
            kinds.insert((frame.session_id, kind));
        }
        assert_eq!(
            kinds,
            HashSet::from([
                (10, "enter"),
                (10, "leave"),
                (10, "appearance"),
                (10, "states"),
                (11, "enter"),
                (11, "leave"),
                (11, "appearance"),
                (11, "states"),
            ])
        );

        // 响应尚未交给客户端时，后续增量也能用同一新编号归属到这份快照。
        shared.move_report(
            11,
            TownMoveReport {
                enter_id: 21,
                ..report(vec3(2, 0, 0), 1)
            },
        );
        shared.move_report(
            10,
            TownMoveReport {
                enter_id: 10,
                ..report(vec3(1, 0, 0), 1)
            },
        );
        shared.tick();
        let mut saw_current = false;
        while let Ok(data) = receiver.try_recv() {
            let mut bytes = data.as_ref().into();
            let frame = backend_framework::codec::try_extract_frame(&mut bytes)
                .unwrap()
                .unwrap();
            if frame.session_id == 11 {
                let MessageType::TownScenePlayerStatesPush(push) =
                    protocol::message_map::decode_message(u32::from(frame.msg_id), &frame.payload)
                        .unwrap()
                else {
                    panic!("expected current state batch");
                };
                assert_eq!(push.enter_id, retry.response.enter_id);
                saw_current = true;
            }
        }
        assert!(saw_current);
    }

    #[test]
    fn same_scene_retry_rejects_old_moves_before_budget_ack_or_state_changes() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        let old_correction = manager
            .move_report(10, report(vec3(10_000, 0, 0), 1))
            .correction
            .unwrap();
        assert_eq!(old_correction.enter_id, 1);
        let retry = manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 2));
        assert_eq!(retry.response.enter_id, 2);
        manager.tick(1);
        let scene_id = manager.player_scenes[&100];
        let before = manager.scenes[&scene_id].players[&100].clone();
        let future = before.last_report_at + std::time::Duration::from_secs(2);
        for enter_id in [0, 1, 3] {
            let result = manager.move_report_at(
                10,
                TownMoveReport {
                    enter_id,
                    ..report_with_ack(vec3(10_000, 0, 0), 100, u32::MAX)
                },
                future,
            );
            assert!(result.correction.is_none());
            assert!(result.pushes.player_enter.is_empty() && result.pushes.player_leave.is_empty());
            let after = &manager.scenes[&scene_id].players[&100];
            assert_eq!(after.movement.to_proto(), before.movement.to_proto());
            assert_eq!(after.last_report_at, before.last_report_at);
            assert_eq!(after.move_budget_px, before.move_budget_px);
            assert_eq!(after.pending_correction_seq, before.pending_correction_seq);
            assert!(!after.dirty);
        }
        let current = manager
            .move_report_at(
                10,
                TownMoveReport {
                    enter_id: 2,
                    ..report(vec3(10_000, 0, 0), 2)
                },
                future,
            )
            .correction
            .unwrap();
        assert_eq!((old_correction.enter_id, current.enter_id), (1, 2));
        let before = manager.scenes[&scene_id].players[&100].clone();
        manager.move_report_at(
            10,
            TownMoveReport {
                enter_id: 1,
                ..report_with_ack(vec3(0, 0, 0), 3, current.client_seq)
            },
            future + std::time::Duration::from_secs(2),
        );
        let after = &manager.scenes[&scene_id].players[&100];
        assert_eq!(after.pending_correction_seq, Some(current.client_seq));
        assert_eq!(after.move_budget_px, before.move_budget_px);
        assert_eq!(after.last_report_at, before.last_report_at);
    }

    #[test]
    fn stale_enter_attempts_cannot_replace_a_newer_scene_even_after_explicit_leave() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1002, vec3(10, 0, 0)), 2));
        for enter_id in [0, 1, 2] {
            let result = manager.enter_scene(
                7,
                1,
                attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), enter_id),
            );
            assert_eq!(result.response.enter_id, enter_id);
            assert_eq!(result.response.code, if enter_id == 0 { 400 } else { 409 });
            assert!(result.pushes.player_enter.is_empty() && result.pushes.player_leave.is_empty());
            assert_eq!(player_pos(&manager, 100), vec3(10, 0, 0));
            assert!(manager.scenes_by_key.contains_key(&SceneKey::Map(1002)));
        }
        manager.leave_scene(1, TownLeaveSceneReq {
            session_id: 10,
            player_id: 100,
        });
        assert!(manager.scenes.is_empty());
        assert_eq!(manager.session_enter_attempts.len(), 1);
        let result = manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        assert_eq!((result.response.code, result.response.enter_id), (409, 1));
        assert!(manager.scenes.is_empty());

        // 失败尝试同样只占该会话的一条记录，不能让更旧请求随后复活。
        for enter_id in 3..=100 {
            let result = manager.enter_scene(
                7,
                1,
                attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), enter_id),
            );
            assert_eq!(
                (result.response.code, result.response.enter_id),
                (400, enter_id)
            );
            assert_eq!(manager.session_enter_attempts.len(), 1);
        }
        manager.leave_session(10);
        assert!(manager.session_enter_attempts.is_empty());
        assert_eq!(
            manager
                .enter_scene(7, 2, enter_map(10, 100, 1001, vec3(0, 0, 0)))
                .response
                .code,
            0
        );
        manager.leave_game_instance(2);
        assert!(manager.session_enter_attempts.is_empty());
        assert!(manager.scenes.is_empty());
    }

    #[test]
    fn concurrent_moves_appearance_and_ticks_preserve_subscription_order_on_the_wire() {
        let session = BackendSession::new(backend_framework::service_id::SERVICE_ID_TOWN, 7);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        session.set_gateway_tx(sender);
        let shared = TownShared {
            session,
            instance_id: 7,
            manager: Mutex::new(SceneManager::new(
                SyncConfig {
                    burst_seconds: 100.0,
                    ..aoi_config()
                },
                test_tables(),
            )),
        };
        shared.enter_scene(1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        shared.enter_scene(1, enter_map(11, 101, 1001, vec3(30, 0, 0)));
        assert!(receiver.try_recv().is_err());

        let start = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for (session_id, player_id, offset) in [(10, 100, 0), (11, 101, 1)] {
                let shared = &shared;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for seq in 1..=256 {
                        let x = if seq % 2 == 0 { 0 } else { 20 } + offset;
                        shared.move_report(session_id, report(vec3(x, 0, 0), seq));
                        if seq % 8 == 0 {
                            shared.update_appearance(1, TownUpdateAppearanceReq {
                                session_id,
                                player_id,
                                appearance: Some(appearance(1, "updated")),
                            });
                        }
                    }
                });
            }
            let shared = &shared;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for _ in 0..64 {
                    shared.tick();
                }
            });
        });

        let mut visible = HashMap::from([(10, HashSet::new()), (11, HashSet::new())]);
        let mut crossings = 0;
        while let Ok(data) = receiver.try_recv() {
            let mut bytes = data.as_ref().into();
            let frame = backend_framework::codec::try_extract_frame(&mut bytes)
                .unwrap()
                .unwrap();
            let known = visible.get_mut(&frame.session_id).unwrap();
            match protocol::message_map::decode_message(u32::from(frame.msg_id), &frame.payload)
                .unwrap()
            {
                MessageType::TownScenePlayerEnterPush(push) => {
                    let info = push.player.unwrap();
                    assert!(info.appearance.is_some() && info.movement.is_some());
                    assert!(
                        known.insert(info.player_id),
                        "duplicate enter without leave"
                    );
                    crossings += 1;
                }
                MessageType::TownScenePlayerLeavePush(push) => {
                    assert!(
                        known.remove(&push.player_id),
                        "leave without a matching enter"
                    );
                    crossings += 1;
                }
                MessageType::TownScenePlayerAppearancePush(push) => {
                    assert!(
                        known.contains(&push.player_id),
                        "appearance outside subscription"
                    );
                }
                MessageType::TownScenePlayerStatesPush(push) => {
                    for entry in push.players {
                        assert!(
                            known.contains(&entry.player_id),
                            "state outside subscription"
                        );
                    }
                }
                _ => panic!("unexpected town push"),
            }
        }
        assert!(crossings > 0);
        let manager = shared.manager.lock().unwrap();
        assert_eq!(visible[&10], *player_neighbors(&manager, 100));
        assert_eq!(visible[&11], *player_neighbors(&manager, 101));
    }

    #[test]
    fn aoi_snapshot_contains_self_and_only_subscribed_ground_neighbors() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(6, 1000, 8)));
        manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(0, 0, 11)));
        let result = manager.enter_scene(7, 1, enter_map(13, 103, 1001, vec3(0, 500, 0)));

        assert_eq!(
            snapshot_ids(&result.response),
            HashSet::from([100, 101, 103])
        );
        assert_eq!(
            enter_pairs(&result.pushes),
            HashSet::from([(10, 103), (11, 103)])
        );
        assert_eq!(result.pushes.player_enter.len(), 2);
        let neighbor = result
            .response
            .players
            .iter()
            .find(|p| p.player_id == 101)
            .unwrap();
        assert_eq!(
            neighbor.movement.as_ref().unwrap().pos,
            Some(vec3(6, 1000, 8))
        );
        assert_eq!(neighbor.appearance, Some(appearance(1, "p")));
        assert_eq!(player_neighbors(&manager, 103), &HashSet::from([100, 101]));
        assert!(player_neighbors(&manager, 100).contains(&103));
        assert!(player_neighbors(&manager, 101).contains(&103));
        assert!(!player_neighbors(&manager, 102).contains(&103));
    }

    #[test]
    fn scene_players_filters_only_subscribed_queries_and_keeps_sorted_rows_aligned() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        for (session_id, player_id, x, enter_id) in
            [(10, 102, 0, 4), (11, 100, 9, 7), (12, 101, 50, 2)]
        {
            let req = attempt(enter_map(session_id, player_id, 1001, vec3(x, 0, 0)), enter_id);
            assert_eq!(manager.enter_scene(7, 1, req).response.code, 0);
        }
        // 近邻的最新尝试和当前入场编号不同，远处玩家的 id 排在近邻与请求者之间。
        let rejected = attempt(enter_map(11, 100, 4242, vec3(0, 0, 0)), 8);
        assert_eq!(manager.enter_scene(7, 1, rejected).response.code, 400);

        let query = |session_id, player_id, subscribed_only| {
            let req = scene_players_req(session_id, player_id, subscribed_only);
            let snapshot = manager.scene_players(1, req);
            assert_eq!(snapshot.code, 0);
            assert_eq!(snapshot.players.len(), snapshot.player_ids.len());
            for (info, &id) in snapshot.players.iter().zip(&snapshot.player_ids) {
                assert_eq!(info.player_id, id);
                assert_eq!(
                    info.movement.as_ref().unwrap().pos,
                    Some(player_pos(&manager, id))
                );
            }
            snapshot
        };
        let all = query(10, 102, false);
        assert_eq!(all.player_ids, [100, 101, 102]);
        assert_eq!(all.enter_ids, [8, 2, 4]);
        assert_eq!(all.accepted_enter_ids, [7, 2, 4]);
        assert_eq!(query(12, 101, false), all);

        let visible = query(10, 102, true);
        assert_eq!(visible.player_ids, [100, 102]);
        assert_eq!(visible.enter_ids, [8, 4]);
        assert_eq!(visible.accepted_enter_ids, [7, 4]);
        assert_eq!(query(11, 100, true), visible);
        let isolated = query(12, 101, true);
        assert_eq!(isolated.player_ids, [101]);
        assert_eq!(isolated.enter_ids, [2]);
        assert_eq!(isolated.accepted_enter_ids, [2]);
    }

    #[test]
    fn scene_players_uses_live_subscriptions_across_aoi_hysteresis() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(9, 0, 0)));

        // 同为 11px，从近处移出时仍订阅，从退出半径外返回时尚未重新订阅。
        for (seq, x, subscribed) in [
            (1, 11, true),
            (2, 12, true),
            (3, 13, false),
            (4, 11, false),
            (5, 10, true),
        ] {
            let result = manager.move_report(11, report(vec3(x, 0, 0), seq));
            assert!(result.correction.is_none());
            let all = manager.scene_players(1, scene_players_req(10, 100, false));
            assert_eq!(all.player_ids, [100, 101]);
            let visible = manager.scene_players(1, scene_players_req(10, 100, true));
            if subscribed {
                assert_eq!(visible, all);
            } else {
                assert_eq!(visible.player_ids, [100]);
            }
        }
    }

    #[test]
    fn scene_players_without_aoi_returns_the_whole_scene_for_both_scopes() {
        let mut manager = SceneManager::new(validate_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1000, 0, 0)));
        manager.enter_scene(7, 1, enter_map(12, 102, 1002, vec3(0, 0, 0)));

        let all = manager.scene_players(1, scene_players_req(11, 101, false));
        assert_eq!(all.code, 0);
        assert_eq!(all.player_ids, [100, 101]);
        let visible = manager.scene_players(1, scene_players_req(11, 101, true));
        assert_eq!(visible, all);
    }

    #[test]
    fn moving_player_discovers_stationary_neighbor_and_both_receive_complete_crossings() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(25, 0, 25)));
        manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(100, 0, 100)));
        manager.tick(1);

        let result = manager.move_report(11, report(vec3(0, 0, 10), 1));
        assert!(result.correction.is_none());
        assert_eq!(
            enter_pairs(&result.pushes),
            HashSet::from([(10, 101), (11, 100)])
        );
        assert_eq!(result.pushes.player_enter.len(), 2);
        for (sid, push) in &result.pushes.player_enter {
            let info = push.player.as_ref().unwrap();
            assert_eq!(info.appearance, Some(appearance(1, "p")));
            assert_eq!(
                info.movement,
                Some(if *sid == 10 {
                    report(vec3(0, 0, 10), 1).movement.unwrap()
                } else {
                    mov(vec3(0, 0, 0)).to_proto()
                })
            );
        }
        assert_eq!(state_pairs(&manager.tick(2)), HashSet::from([(10, 101)]));
        assert_eq!(player_neighbors(&manager, 100), &HashSet::from([101]));
        assert_eq!(player_neighbors(&manager, 101), &HashSet::from([100]));

        let result = manager.move_report(11, report(vec3(0, 0, 13), 2));
        assert!(result.correction.is_none());
        assert_eq!(
            leave_pairs(&result.pushes),
            HashSet::from([(10, 101), (11, 100)])
        );
        assert!(result.pushes.player_enter.is_empty());
        assert!(player_neighbors(&manager, 100).is_empty());
        assert!(player_neighbors(&manager, 101).is_empty());
        assert!(manager.tick(3).player_states.is_empty());
    }

    #[test]
    fn aoi_hysteresis_preserves_subscriptions_until_exit_and_requires_enter_to_resubscribe() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 9)));

        for (seq, z) in [10, 11, 12, 11, 10, 12].into_iter().enumerate() {
            let result = manager.move_report(11, report(vec3(0, 0, z), seq as u32 + 1));
            assert!(result.correction.is_none());
            assert!(result.pushes.player_enter.is_empty());
            assert!(result.pushes.player_leave.is_empty());
            assert_eq!(player_neighbors(&manager, 100), &HashSet::from([101]));
            assert_eq!(player_neighbors(&manager, 101), &HashSet::from([100]));
        }
        let result = manager.move_report(11, report(vec3(0, 0, 13), 7));
        assert_eq!(
            leave_pairs(&result.pushes),
            HashSet::from([(10, 101), (11, 100)])
        );
        let result = manager.move_report(11, report(vec3(0, 0, 11), 8));
        assert!(result.pushes.player_enter.is_empty());
        assert!(player_neighbors(&manager, 100).is_empty());
        let result = manager.move_report(11, report(vec3(0, 0, 10), 9));
        assert_eq!(
            enter_pairs(&result.pushes),
            HashSet::from([(10, 101), (11, 100)])
        );
    }

    #[test]
    fn appearance_and_tick_use_the_same_interest_including_hysteresis() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 9)));
        manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(0, 0, 100)));
        manager.enter_scene(7, 1, enter_map(13, 103, 1002, vec3(0, 0, 0)));
        assert_eq!(
            state_pairs(&manager.tick(1)),
            HashSet::from([(10, 101), (11, 100)])
        );

        manager.move_report(11, report(vec3(0, 0, 11), 1));
        let updated = appearance(2, "updated");
        let pushes = manager.update_appearance(1, TownUpdateAppearanceReq {
            session_id: 11,
            player_id: 101,
            appearance: Some(updated.clone()),
        });
        assert_eq!(
            pushes.player_appearance,
            vec![(
                10,
                ScenePlayerAppearancePush {
                    enter_id: 1,
                    player_id: 101,
                    appearance: Some(updated.clone()),
                }
            )]
        );
        assert_eq!(state_pairs(&manager.tick(2)), HashSet::from([(10, 101)]));

        manager.move_report(11, report(vec3(0, 0, 13), 2));
        assert!(manager.tick(3).player_states.is_empty());
        assert!(
            manager
                .update_appearance(1, TownUpdateAppearanceReq {
                    session_id: 11,
                    player_id: 101,
                    appearance: Some(updated.clone()),
                })
                .player_appearance
                .is_empty()
        );

        // 未订阅期间的外观也必须出现在下一次进入快照里。
        let result = manager.move_report(11, report(vec3(0, 0, 10), 3));
        assert_eq!(
            result
                .pushes
                .player_enter
                .iter()
                .find(|(sid, _)| *sid == 10)
                .unwrap()
                .1
                .player
                .as_ref()
                .unwrap()
                .appearance,
            Some(updated)
        );
    }

    #[test]
    fn aoi_movement_across_negative_grid_cells_updates_both_sides() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(-15, 0, -15)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(6, 0, 6)));
        let result = manager.move_report(11, report(vec3(-9, 0, -9), 1));
        assert!(result.correction.is_none());
        assert_eq!(
            enter_pairs(&result.pushes),
            HashSet::from([(10, 101), (11, 100)])
        );
        let result = manager.move_report(11, report(vec3(-30, 0, -30), 2));
        assert_eq!(
            leave_pairs(&result.pushes),
            HashSet::from([(10, 101), (11, 100)])
        );
        let result = manager.move_report(11, report(vec3(-18, 0, -18), 3));
        assert_eq!(
            enter_pairs(&result.pushes),
            HashSet::from([(10, 101), (11, 100)])
        );
    }

    #[test]
    fn aoi_enter_handles_full_protocol_coordinate_range() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(
            7,
            1,
            enter_map(
                10,
                100,
                1001,
                TownVec3 {
                    x: i32::MIN,
                    y: 0,
                    z: i32::MIN,
                },
            ),
        );
        let result = manager.enter_scene(
            7,
            1,
            enter_map(
                11,
                101,
                1001,
                TownVec3 {
                    x: i32::MAX,
                    y: 0,
                    z: i32::MAX,
                },
            ),
        );
        assert_eq!(snapshot_ids(&result.response), HashSet::from([101]));
        assert!(result.pushes.player_enter.is_empty());
    }

    #[test]
    fn aoi_reentry_moves_subscriptions_and_disconnect_removes_grid_membership() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 1)));
        manager.enter_scene(7, 3, enter_map(12, 102, 1001, vec3(0, 0, 100)));
        let mut req = enter_map(21, 101, 1001, vec3(0, 0, 99));
        req.appearance = Some(appearance(2, "reentered"));
        let result = manager.enter_scene(7, 2, req);
        assert_eq!(snapshot_ids(&result.response), HashSet::from([101, 102]));
        assert_eq!(leave_pairs(&result.pushes), HashSet::from([(10, 101)]));
        assert_eq!(enter_pairs(&result.pushes), HashSet::from([(12, 101)]));
        assert_eq!(
            result.pushes.player_enter[0]
                .1
                .player
                .as_ref()
                .unwrap()
                .appearance,
            Some(appearance(2, "reentered"))
        );
        assert!(player_neighbors(&manager, 100).is_empty());
        assert_eq!(player_neighbors(&manager, 102), &HashSet::from([101]));
        assert!(!manager.session_players.contains_key(&11));
        assert_eq!(manager.session_players.get(&21), Some(&101));
        assert!(manager.leave_session(11).player_leave.is_empty());
        manager.leave_game_instance(1);
        assert!(manager.player_scenes.contains_key(&101));
        assert_eq!(
            leave_pairs(&manager.leave_session(21)),
            HashSet::from([(12, 101)])
        );
        assert!(player_neighbors(&manager, 102).is_empty());

        let result = manager.enter_scene(7, 3, enter_map(13, 103, 1001, vec3(0, 0, 99)));
        assert_eq!(snapshot_ids(&result.response), HashSet::from([102, 103]));
        assert_eq!(enter_pairs(&result.pushes), HashSet::from([(12, 103)]));
        assert_eq!(
            leave_pairs(&manager.leave_session(12)),
            HashSet::from([(13, 102)])
        );
        manager.leave_session(13);
        assert!(manager.scenes.is_empty());
        assert!(manager.scenes_by_key.is_empty());
        assert!(manager.session_players.is_empty());
        assert!(manager.player_scenes.is_empty());
    }

    #[test]
    fn aoi_reentry_keeps_hysteresis_and_refreshes_retained_neighbors_appearance() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 5)));
        let mut req = enter_map(20, 100, 1001, vec3(0, 0, -6));
        req.appearance = Some(appearance(3, "new appearance"));
        let result = manager.enter_scene(7, 2, req);
        assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 101]));
        assert!(result.pushes.player_enter.is_empty());
        assert!(result.pushes.player_leave.is_empty());
        assert_eq!(
            result.pushes.player_appearance,
            vec![(
                11,
                ScenePlayerAppearancePush {
                    enter_id: 1,
                    player_id: 100,
                    appearance: Some(appearance(3, "new appearance")),
                }
            )]
        );
        assert!(manager.leave_session(10).player_leave.is_empty());
        assert_eq!(
            state_pairs(&manager.tick(1)),
            HashSet::from([(20, 101), (11, 100)])
        );
    }

    #[test]
    fn reentry_on_another_players_session_removes_the_old_player_symmetrically() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1, 0, 0)));
        manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(2, 0, 0)));
        let result = manager.enter_scene(7, 2, attempt(enter_map(11, 100, 1001, vec3(0, 0, 0)), 2));
        assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 102]));
        assert_eq!(
            leave_pairs(&result.pushes),
            HashSet::from([(10, 101), (12, 101)])
        );
        assert_eq!(
            manager.session_players,
            HashMap::from([(11, 100), (12, 102)])
        );
        assert!(!manager.player_scenes.contains_key(&101));
        assert_eq!(player_neighbors(&manager, 100), &HashSet::from([102]));
        assert_eq!(player_neighbors(&manager, 102), &HashSet::from([100]));
        assert_eq!(
            leave_pairs(&manager.leave_session(11)),
            HashSet::from([(12, 100)])
        );
    }

    #[test]
    fn aoi_scene_change_notifies_only_old_and_new_subscribers() {
        let mut manager = SceneManager::new(aoi_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1, 0, 0)));
        manager.enter_scene(7, 1, enter_map(12, 102, 1002, vec3(100, 0, 0)));
        let result =
            manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1002, vec3(101, 0, 0)), 2));
        assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 102]));
        assert_eq!(leave_pairs(&result.pushes), HashSet::from([(11, 100)]));
        assert_eq!(enter_pairs(&result.pushes), HashSet::from([(12, 100)]));
        assert!(player_neighbors(&manager, 101).is_empty());
        assert_eq!(player_neighbors(&manager, 102), &HashSet::from([100]));
        let result = manager.leave_scene(1, TownLeaveSceneReq {
            session_id: 10,
            player_id: 100,
        });
        assert_eq!(result.response.code, 0);
        assert_eq!(leave_pairs(&result.pushes), HashSet::from([(12, 100)]));
        assert!(player_neighbors(&manager, 102).is_empty());
        manager.leave_game_instance(1);
        assert!(manager.scenes.is_empty());
    }

    #[test]
    fn disabled_aoi_preserves_scene_broadcasts_without_grid_or_neighbor_storage() {
        let mut manager = SceneManager::new(validate_config(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(-1000, 0, -1000)));
        let result = manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));
        assert_eq!(snapshot_ids(&result.response), HashSet::from([100, 101]));
        assert_eq!(enter_pairs(&result.pushes), HashSet::from([(10, 101)]));
        let result = manager.enter_scene(7, 1, enter_map(12, 102, 1001, vec3(1000, 0, 1000)));
        assert_eq!(
            snapshot_ids(&result.response),
            HashSet::from([100, 101, 102])
        );
        assert_eq!(
            enter_pairs(&result.pushes),
            HashSet::from([(10, 102), (11, 102)])
        );
        manager.enter_scene(7, 1, enter_map(13, 103, 1002, vec3(0, 0, 0)));
        assert_eq!(
            state_pairs(&manager.tick(1)),
            HashSet::from([
                (10, 101),
                (10, 102),
                (11, 100),
                (11, 102),
                (12, 100),
                (12, 101),
            ])
        );
        let result = manager.move_report(10, report(vec3(-999, 0, -1000), 1));
        assert!(result.correction.is_none());
        assert!(result.pushes.player_enter.is_empty());
        assert!(result.pushes.player_leave.is_empty());
        assert_eq!(
            state_pairs(&manager.tick(2)),
            HashSet::from([(11, 100), (12, 100)])
        );
        let pushes = manager.update_appearance(1, TownUpdateAppearanceReq {
            session_id: 11,
            player_id: 101,
            appearance: Some(appearance(2, "updated")),
        });
        assert_eq!(
            pushes
                .player_appearance
                .iter()
                .map(|(sid, _)| *sid)
                .collect::<HashSet<_>>(),
            HashSet::from([10, 12])
        );
        let pushes = manager.leave_session(11);
        assert_eq!(leave_pairs(&pushes), HashSet::from([(10, 101), (12, 101)]));
        for scene in manager.scenes.values() {
            assert!(scene.grid.is_none());
            for player in scene.players.values() {
                assert!(player.neighbors.is_empty());
                assert_eq!(player.neighbors.capacity(), 0);
            }
        }
        manager.leave_game_instance(1);
        assert!(manager.scenes.is_empty());
    }

    #[test]
    fn aoi_move_into_radius_sends_enter_push() {
        let mut manager = SceneManager::new(
            SyncConfig {
                aoi_radius: 10.0,
                aoi_leave_radius: 12.0,
                ..SyncConfig::default()
            },
            test_tables(),
        );
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        // 101 出生在 20px 外（>10px），初始不在 100 的 AOI 内。
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(20, 0, 0)));

        let result = manager.move_report(11, report(vec3(1, 0, 0), 2));
        assert!(
            result.correction.is_none(),
            "move should be within speed limit"
        );
        // 101 进入 100 的 AOI：100 收到 101 的进入推送。
        assert!(result.pushes.player_enter.iter().any(|(sid, _)| *sid == 10));
    }

    #[test]
    fn aoi_move_out_of_radius_sends_leave_push() {
        let mut manager = SceneManager::new(
            SyncConfig {
                aoi_radius: 10.0,
                aoi_leave_radius: 12.0,
                ..SyncConfig::default()
            },
            test_tables(),
        );
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        // 101 出生在 100 附近（AOI 内）。
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(1, 0, 0)));

        let result = manager.move_report(11, report(vec3(20, 0, 0), 2));
        // 101 离开 100 的 AOI：100 收到 101 的离开推送。
        assert!(
            result
                .pushes
                .player_leave
                .iter()
                .any(|(sid, push)| *sid == 10 && push.player_id == 101)
        );
    }

    // ── 传送门换图：进入新场景重置校验基线 ────────────────────

    #[test]
    fn enter_scene_teleport_resets_validation_baseline() {
        let mut manager = SceneManager::new(validate_config(), test_tables());
        // 玩家先进入场景 A，出生在原点。
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));

        // 传送到场景 B，出生点远在 (10000, 0, 0)。
        let result = manager.enter_scene(
            7,
            1,
            attempt(enter_map(10, 100, 1002, vec3(10000, 0, 0)), 2),
        );
        assert_eq!(result.response.code, 0);
        assert_eq!(result.response.scene.as_ref().map(|s| s.map_id), Some(1002));

        // 上报出生点附近的位置：若基线未重置到出生点（仍停留在旧场景原点），10500px
        // 会因超预算被校正；重置后预算置满（500px），500px 位移在预算内，不应校正。
        let move_result = manager.move_report(
            10,
            TownMoveReport {
                enter_id: 2,
                ..report(vec3(10500, 0, 0), 1)
            },
        );
        assert!(
            move_result.correction.is_none(),
            "teleport must reset the validation baseline so nearby movement is accepted"
        );

        // 场景 A 已移除该玩家。
        if let Some(scene_a_id) = manager.scenes_by_key.get(&SceneKey::Map(1001)).copied() {
            assert!(
                !manager
                    .scenes
                    .get(&scene_a_id)
                    .unwrap()
                    .players
                    .contains_key(&100)
            );
        }
    }

    // ── 进入校验与场景回收 ───────────────────────────────────

    #[test]
    fn game_offline_removes_only_its_players_and_reclaims_empty_scenes() {
        let mut manager = SceneManager::new(
            SyncConfig {
                aoi_radius: 10.0,
                aoi_leave_radius: 12.0,
                ..SyncConfig::default()
            },
            test_tables(),
        );
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 2, enter_map(11, 101, 1001, vec3(1, 0, 0)));
        manager.enter_scene(7, 2, enter_map(12, 102, 1001, vec3(100, 0, 0)));
        manager.enter_scene(7, 1, enter_map(13, 103, 1002, vec3(0, 0, 0)));

        let pushes = manager.leave_game_instance(1);

        assert_eq!(leave_pairs(&pushes), HashSet::from([(11, 100)]));
        assert!(!manager.player_scenes.contains_key(&100));
        assert!(!manager.player_scenes.contains_key(&103));
        assert!(!manager.session_players.contains_key(&10));
        assert!(!manager.session_players.contains_key(&13));
        assert_eq!(manager.session_players.len(), 2);
        assert_eq!(manager.scenes.len(), 1);
        assert!(!manager.scenes_by_key.contains_key(&SceneKey::Map(1002)));
        let scene = manager.scenes.values().next().unwrap();
        assert_eq!(scene.players.len(), 2);
        assert!(scene.players.values().all(|p| !p.neighbors.contains(&100)));
        assert!(manager.leave_game_instance(1).player_leave.is_empty());

        manager.leave_game_instance(2);
        assert!(manager.scenes.is_empty());
        assert!(manager.scenes_by_key.is_empty());
        assert!(manager.player_scenes.is_empty());
        assert!(manager.session_players.is_empty());
    }

    #[test]
    fn reenter_updates_game_owner_in_same_scene_and_after_scene_change() {
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 2, enter_map(11, 100, 1001, vec3(1, 0, 0)));
        manager.leave_game_instance(1);
        assert!(manager.player_scenes.contains_key(&100));
        assert_eq!(manager.session_players.get(&11), Some(&100));
        assert!(!manager.session_players.contains_key(&10));

        manager.enter_scene(7, 3, enter_map(12, 100, 1002, vec3(0, 0, 0)));
        manager.leave_game_instance(2);
        assert!(manager.player_scenes.contains_key(&100));
        manager.leave_game_instance(3);
        assert!(manager.scenes.is_empty());
    }

    #[test]
    fn enter_unknown_map_is_rejected() {
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        let result = manager.enter_scene(7, 1, enter_map(10, 100, 4242, vec3(0, 0, 0)));
        assert_eq!(result.response.code, 400);
        assert!(manager.scenes.is_empty());
        assert_eq!(manager.session_enter_attempts[&10].enter_id, 1);
        assert_eq!(manager.session_enter_attempts[&10].game_instance_id, 1);
    }

    #[test]
    fn rejected_enter_consumes_high_water_without_transferring_presence_owner() {
        // 修复前：sid10/player100/game1/id1 成功后，game2/id2 无效地图仍改写 attempt 所有者；
        // game2 下线清掉高水位却留下 game1 玩家，scene_players 按 session 索引 attempt 会 panic。
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        assert_eq!(
            manager
                .enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)))
                .response
                .code,
            0
        );
        let snap = manager.scene_players(1, scene_players_req(10, 100, false));
        assert_eq!(snap.code, 0);
        assert_eq!(snap.enter_ids, vec![1]);
        assert_eq!(snap.accepted_enter_ids, vec![1]);

        let rejected = manager.enter_scene(
            7,
            2,
            attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), 2),
        );
        assert_eq!(rejected.response.code, 400);
        let snap = manager.scene_players(1, scene_players_req(10, 100, false));
        assert_eq!(snap.code, 0);
        assert_eq!(snap.enter_ids, vec![2]);
        assert_eq!(snap.accepted_enter_ids, vec![1]);
        assert_eq!(snap.player_ids, vec![100]);
        for subscribed_only in [false, true] {
            let foreign = manager.scene_players(2, scene_players_req(10, 100, subscribed_only));
            assert_eq!(foreign.code, 403);
        }

        let rejected_person = manager.enter_scene(
            7,
            2,
            attempt(enter_map(10, 101, 4242, vec3(0, 0, 0)), 3),
        );
        assert_eq!(rejected_person.response.code, 400);
        assert_eq!(manager.session_players.get(&10), Some(&100));
        let snap = manager.scene_players(1, scene_players_req(10, 100, false));
        assert_eq!(snap.enter_ids, vec![3]);
        assert_eq!(snap.accepted_enter_ids, vec![1]);

        manager.leave_game_instance(2);
        assert!(manager.player_scenes.contains_key(&100));
        let snap = manager.scene_players(1, scene_players_req(10, 100, false));
        assert_eq!(snap.code, 0);
        assert_eq!(snap.enter_ids, vec![3]);
        assert_eq!(snap.accepted_enter_ids, vec![1]);

        assert_eq!(
            manager
                .enter_scene(
                    7,
                    2,
                    attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 4),
                )
                .response
                .code,
            0
        );
        manager.leave_game_instance(1);
        assert!(manager.player_scenes.contains_key(&100));
        let snap = manager.scene_players(2, scene_players_req(10, 100, false));
        assert_eq!(snap.code, 0);
        assert_eq!(snap.enter_ids, vec![4]);
        assert_eq!(snap.accepted_enter_ids, vec![4]);
        manager.leave_game_instance(2);
        assert!(manager.scenes.is_empty());
        assert!(manager.session_enter_attempts.is_empty());

        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(
            7,
            2,
            attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), 2),
        );
        manager.leave_game_instance(1);
        assert!(!manager.player_scenes.contains_key(&100));
        assert!(manager.session_enter_attempts.is_empty());
        let absent = manager.scene_players(1, scene_players_req(10, 100, false));
        assert_eq!(absent.code, 0);
        assert!(absent.scene.is_none());
        assert_eq!(absent.enter_ids, vec![0]);
        assert_eq!(absent.accepted_enter_ids, vec![0]);
        let absent = manager.scene_players(2, scene_players_req(10, 100, false));
        assert_eq!(absent.code, 0);
        assert!(absent.scene.is_none());
        assert_eq!(absent.enter_ids, vec![0]);
        assert_eq!(absent.accepted_enter_ids, vec![0]);
    }

    #[test]
    fn rejected_enter_without_presence_keeps_previous_attempt_owner() {
        // 无在场时拒绝尝试仍消耗编号，但保留上次尝试来源；首次无效记录请求来源。
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        assert_eq!(
            manager
                .enter_scene(7, 2, enter_map(10, 100, 4242, vec3(0, 0, 0)))
                .response
                .code,
            400
        );
        assert_eq!(manager.session_enter_attempts[&10].enter_id, 1);
        assert_eq!(manager.session_enter_attempts[&10].game_instance_id, 2);

        assert_eq!(
            manager
                .enter_scene(
                    7,
                    2,
                    attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 2),
                )
                .response
                .code,
            0
        );
        assert_eq!(
            manager
                .leave_scene(
                    2,
                    TownLeaveSceneReq {
                        session_id: 10,
                        player_id: 100,
                    },
                )
                .response
                .code,
            0
        );
        assert!(!manager.player_scenes.contains_key(&100));
        assert_eq!(manager.session_enter_attempts[&10].game_instance_id, 2);

        assert_eq!(
            manager
                .enter_scene(
                    7,
                    1,
                    attempt(enter_map(10, 100, 4242, vec3(0, 0, 0)), 3),
                )
                .response
                .code,
            400
        );
        assert_eq!(manager.session_enter_attempts[&10].enter_id, 3);
        assert_eq!(manager.session_enter_attempts[&10].game_instance_id, 2);
        for subscribed_only in [false, true] {
            let req = scene_players_req(10, 100, subscribed_only);
            assert_eq!(manager.scene_players(1, req.clone()).code, 403);
            let absent = manager.scene_players(2, req);
            assert_eq!(absent.code, 0);
            assert!(absent.scene.is_none());
            assert!(absent.players.is_empty());
            assert_eq!(absent.player_ids, [100]);
            assert_eq!(absent.enter_ids, [3]);
            assert_eq!(absent.accepted_enter_ids, [0]);
        }
        manager.leave_game_instance(1);
        assert_eq!(manager.session_enter_attempts[&10].game_instance_id, 2);
        manager.leave_game_instance(2);
        assert!(manager.session_enter_attempts.is_empty());
    }

    #[test]
    fn leave_and_appearance_require_owning_game_instance() {
        // 修复前：leave/appearance 不校验 game instance，外源可移除或改写另一实例的在场。
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));

        let result = manager.leave_scene(
            2,
            TownLeaveSceneReq {
                session_id: 10,
                player_id: 100,
            },
        );
        assert_eq!(result.response.code, 403);
        assert!(result.pushes.player_leave.is_empty());
        assert!(manager.player_scenes.contains_key(&100));

        let pushes = manager.update_appearance(
            2,
            TownUpdateAppearanceReq {
                session_id: 10,
                player_id: 100,
                appearance: Some(appearance(9, "hijack")),
            },
        );
        assert!(pushes.player_appearance.is_empty());
        assert_eq!(
            manager.scenes[&manager.player_scenes[&100]].players[&100].appearance,
            appearance(1, "p")
        );

        let pushes = manager.update_appearance(
            1,
            TownUpdateAppearanceReq {
                session_id: 10,
                player_id: 100,
                appearance: Some(appearance(2, "updated")),
            },
        );
        assert_eq!(pushes.player_appearance.len(), 1);
        assert_eq!(
            manager.scenes[&manager.player_scenes[&100]].players[&100].appearance,
            appearance(2, "updated")
        );

        let absent = manager.leave_scene(
            2,
            TownLeaveSceneReq {
                session_id: 99,
                player_id: 999,
            },
        );
        assert_eq!(absent.response.code, 0);
        assert!(absent.pushes.player_leave.is_empty());

        let result = manager.leave_scene(
            1,
            TownLeaveSceneReq {
                session_id: 10,
                player_id: 100,
            },
        );
        assert_eq!(result.response.code, 0);
        assert!(!manager.player_scenes.contains_key(&100));
        assert!(manager.player_scenes.contains_key(&101));
        assert_eq!(
            manager
                .leave_scene(
                    1,
                    TownLeaveSceneReq {
                        session_id: 10,
                        player_id: 100,
                    },
                )
                .response
                .code,
            0
        );
    }

    #[test]
    fn enter_home_only_for_owner() {
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        let mut req = enter_map(10, 100, 0, vec3(0, 0, 0));
        req.r#type = SceneEnterType::Home as i32;
        req.owner_uid = 200;
        assert_eq!(manager.enter_scene(7, 1, req.clone()).response.code, 400);

        req.owner_uid = 100;
        req.enter_id = 2;
        assert_eq!(manager.enter_scene(7, 1, req).response.code, 0);
    }

    #[test]
    fn empty_scenes_are_removed() {
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        manager.enter_scene(7, 1, enter_map(11, 101, 1001, vec3(0, 0, 0)));
        // 100 换图：1001 仍有 101，不回收。
        manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1002, vec3(0, 0, 0)), 2));
        assert_eq!(manager.scenes.len(), 2);

        manager.leave_session(11);
        assert_eq!(manager.scenes.len(), 1);
        assert!(!manager.scenes_by_key.contains_key(&SceneKey::Map(1001)));

        manager.leave_session(10);
        assert!(manager.scenes.is_empty());
        assert!(manager.scenes_by_key.is_empty());
    }

    #[test]
    fn session_switching_player_into_same_scene_keeps_scene() {
        let mut manager = SceneManager::new(SyncConfig::default(), test_tables());
        manager.enter_scene(7, 1, enter_map(10, 100, 1001, vec3(0, 0, 0)));
        // 同一 session 换成另一玩家进入同一地图：旧玩家移除会让场景变空，目标场景须重新创建。
        let result = manager.enter_scene(7, 1, attempt(enter_map(10, 101, 1001, vec3(0, 0, 0)), 2));
        assert_eq!(result.response.code, 0);
        assert_eq!(result.response.players.len(), 1);
    }

    #[test]
    fn oversized_state_or_bad_velocity_is_rejected() {
        let mut manager = SceneManager::new(validate_config(), test_tables());
        let mut req = enter_map(10, 100, 1001, vec3(0, 0, 0));
        req.movement.as_mut().unwrap().state = "x".repeat(MAX_STATE_BYTES + 1);
        assert_eq!(manager.enter_scene(7, 1, req).response.code, 400);

        manager.enter_scene(7, 1, attempt(enter_map(10, 100, 1001, vec3(0, 0, 0)), 2));
        let mut r = report(vec3(10, 0, 0), 1);
        r.enter_id = 2;
        r.movement.as_mut().unwrap().vel = Some(TownVel {
            x: f32::NAN,
            y: 0.0,
            z: 0.0,
        });
        manager.move_report(10, r);
        assert_eq!(player_pos(&manager, 100), vec3(0, 0, 0));

        let mut r = report(vec3(10, 0, 0), 2);
        r.enter_id = 2;
        r.movement.as_mut().unwrap().vel = Some(TownVel {
            x: 1.0e6,
            y: 0.0,
            z: 0.0,
        });
        manager.move_report(10, r);
        assert_eq!(player_pos(&manager, 100), vec3(0, 0, 0));

        let mut r = report(vec3(10, 0, 0), 3);
        r.enter_id = 2;
        r.movement.as_mut().unwrap().state = "x".repeat(MAX_STATE_BYTES + 1);
        manager.move_report(10, r);
        assert_eq!(player_pos(&manager, 100), vec3(0, 0, 0));

        manager.move_report(
            10,
            TownMoveReport {
                enter_id: 2,
                ..report(vec3(10, 0, 0), 4)
            },
        );
        assert_eq!(player_pos(&manager, 100), vec3(10, 0, 0));
    }
}
