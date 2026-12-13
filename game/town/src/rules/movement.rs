use std::time::Duration;

use protocol::types::TownMovement;

use super::{AcceptedMovement, MAX_STATE_BYTES, POSITION_SCALE, SceneBounds, SyncConfig};

/// 长时间没有收到上报时，限制单次补充预算的时间跨度。
const MAX_TICK_DELTA_MS: u64 = 10_000;

impl SyncConfig {
    pub(crate) fn check_movement_fields(
        &self,
        movement: &TownMovement,
    ) -> Result<(), &'static str> {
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

    pub(super) fn budget_rate_px_per_s(&self) -> f32 {
        self.max_speed.max(0.0) * self.tolerance
    }

    pub(crate) fn budget_cap_px(&self) -> f32 {
        self.budget_rate_px_per_s() * self.burst_seconds.max(0.0)
    }

    pub(crate) fn replenished_budget_px(&self, budget_px: f32, elapsed: Duration) -> f32 {
        let elapsed_ms = elapsed.as_millis().min(MAX_TICK_DELTA_MS as u128) as u64;
        let elapsed_s = elapsed_ms as f32 / 1000.0;
        let gain = self.budget_rate_px_per_s() * elapsed_s;
        (budget_px + gain).min(self.budget_cap_px())
    }
}

#[derive(Debug)]
pub(crate) struct MovementDecision {
    pub(crate) accepted: AcceptedMovement,
    pub(crate) remaining_budget_px: f32,
    pub(crate) corrected: bool,
}

/// 按三维欧氏距离扣除位移预算（像素），超出时沿方向截断并清零预算，随后校正边界与朝向。
pub(crate) fn validate_movement(
    last: &AcceptedMovement,
    reported: &AcceptedMovement,
    budget_px: f32,
    bounds: Option<SceneBounds>,
) -> MovementDecision {
    let last = &last.pos;
    let reported_pos = &reported.pos;
    let mut accepted = reported.clone();
    let accepted_pos = &mut accepted.pos;
    let mut remaining_budget_px = budget_px;
    let mut corrected = false;

    let dx = i64::from(reported_pos.x) - i64::from(last.x);
    let dy = i64::from(reported_pos.y) - i64::from(last.y);
    let dz = i64::from(reported_pos.z) - i64::from(last.z);
    let dist_sq = i128::from(dx) * i128::from(dx)
        + i128::from(dy) * i128::from(dy)
        + i128::from(dz) * i128::from(dz);
    let dist_px = ((dist_sq as f64).sqrt() / f64::from(POSITION_SCALE)) as f32;

    if dist_px > remaining_budget_px {
        // 沿方向 clamp 到预算上限（dist_sq > 0，因为超过预算必然有位移）。
        let allowed_scaled = (remaining_budget_px as f64) * f64::from(POSITION_SCALE);
        let allowed_sq = (allowed_scaled * allowed_scaled) as i128;
        let scale = scale_to_allowed(allowed_sq, dist_sq);
        accepted_pos.x = apply_scaled_axis(last.x, dx, scale);
        accepted_pos.y = apply_scaled_axis(last.y, dy, scale);
        accepted_pos.z = apply_scaled_axis(last.z, dz, scale);
        remaining_budget_px = 0.0;
        corrected = true;
    } else {
        remaining_budget_px -= dist_px;
    }

    // 边界校正不返还已消耗的位移预算。
    if let Some(bounds) = bounds {
        let clamped_x = accepted_pos.x.clamp(bounds.min_x, bounds.max_x);
        let clamped_y = accepted_pos.y.clamp(bounds.min_y, bounds.max_y);
        let clamped_z = accepted_pos.z.clamp(bounds.min_z, bounds.max_z);
        if clamped_x != accepted_pos.x || clamped_y != accepted_pos.y || clamped_z != accepted_pos.z
        {
            accepted_pos.x = clamped_x;
            accepted_pos.y = clamped_y;
            accepted_pos.z = clamped_z;
            corrected = true;
        }
    }

    if accepted.facing != 0 && accepted.facing != 1 {
        accepted.facing = 0;
        corrected = true;
    }

    MovementDecision {
        accepted,
        remaining_budget_px,
        corrected,
    }
}

/// 给定平方上限与平方距离，返回位移缩放因子（<= 1.0）。
///
/// 零预算 / 零位移返 0 是 clamp 规则本身。`SyncConfig::validate` 已拒绝非有限
/// `max_speed`/`tolerance`/`burst_seconds` 及其乘积（`budget_rate_px_per_s` 与
/// `budget_cap_px`）。本函数只消费该预算与 i32 端点差的 i128 平方，比值开方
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

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::types::{TownVec3, TownVel};

    #[test]
    fn state_byte_limit_precedes_nonfinite_velocity() {
        let config = SyncConfig::default();
        let mut movement = TownMovement {
            state: "x".repeat(65),
            vel: Some(TownVel {
                x: f32::NAN,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            config.check_movement_fields(&movement),
            Err("movement state is too long")
        );
        movement.state.pop();
        assert_eq!(
            config.check_movement_fields(&movement),
            Err("movement velocity is not finite")
        );
    }

    #[test]
    fn refill_truncates_to_milliseconds_before_time_and_burst_caps() {
        let config = SyncConfig {
            max_speed: 1.0,
            tolerance: 1.0,
            burst_seconds: 12.0,
            ..Default::default()
        };
        let refill = |px, elapsed| config.replenished_budget_px(px, elapsed);
        assert_eq!(refill(0.0, Duration::from_micros(1999)), 0.001);
        assert_eq!(refill(0.0, Duration::from_secs(15)), 10.0);
        assert_eq!(refill(3.0, Duration::from_secs(15)), 12.0);
    }

    #[test]
    fn excessive_displacement_is_clamped_before_bounds_and_facing() {
        let reported = TownMovement {
            pos: Some(TownVec3 {
                x: 2_000_000,
                y: 0,
                z: 0,
            }),
            facing: 5,
            ..Default::default()
        };
        let result = validate_movement(
            &TownMovement::default().into(),
            &reported.into(),
            1000.0,
            Some(SceneBounds {
                min_x: 0,
                min_y: 0,
                min_z: 0,
                max_x: 900_000,
                max_y: 0,
                max_z: 0,
            }),
        );
        assert_eq!(result.accepted.pos.x, 900_000);
        assert_eq!(result.accepted.facing, 0);
        assert_eq!(result.remaining_budget_px, 0.0);
        assert!(result.corrected);
    }

    #[test]
    fn within_budget_preserves_coordinates_and_spends_float_distance() {
        let reported: AcceptedMovement = TownMovement {
            pos: Some(TownVec3 {
                x: 300_000,
                y: 400_000,
                z: 0,
            }),
            facing: 1,
            ..Default::default()
        }
        .into();
        let last = TownMovement::default().into();
        let result = validate_movement(&last, &reported, 600.0, None);
        assert_eq!(result.accepted.pos, reported.pos);
        assert_eq!(result.remaining_budget_px, 100.0);
        assert!(!result.corrected);
    }
}
