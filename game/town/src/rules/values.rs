use protocol::types::{TownMovement, TownVec3, TownVel};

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

#[derive(Clone, Debug, PartialEq)]
pub struct AcceptedMovement {
    pub pos: TownVec3,
    pub facing: i32,
    pub moving: bool,
    pub vel: TownVel,
    pub state: String,
}

impl AcceptedMovement {
    pub(crate) fn to_proto(&self) -> TownMovement {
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
