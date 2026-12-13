//! 规则只读取输入，场景管理器负责提交移动、预算和订阅变更。

mod aoi;
mod entry;
mod movement;
mod values;

pub(crate) use aoi::AoiConfig;
pub(crate) use entry::SceneKey;
pub(crate) use movement::validate_movement;
pub(crate) use values::{AcceptedMovement, SceneBounds, SyncConfig};

/// 协议定点坐标以千分之一像素为单位。
pub(crate) const POSITION_SCALE: f32 = 1000.0;
/// 状态名会原样广播给订阅者，按字节限制广播开销。
pub(crate) const MAX_STATE_BYTES: usize = 64;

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
        self.validate_aoi()
    }
}
