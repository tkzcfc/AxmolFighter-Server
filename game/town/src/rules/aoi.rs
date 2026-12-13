use std::collections::HashSet;

use protocol::types::TownVec3;

use super::{POSITION_SCALE, SyncConfig};

#[derive(Clone, Copy, Debug)]
pub(crate) struct AoiConfig {
    pub(crate) enter_radius: i64,
    leave_radius: i64,
}

fn fixed_radius(radius: f32) -> f64 {
    (f64::from(radius) * f64::from(POSITION_SCALE)).ceil()
}

impl SyncConfig {
    pub(super) fn validate_aoi(&self) -> Result<(), &'static str> {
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
        let enter = fixed_radius(self.aoi_radius);
        let leave = fixed_radius(self.aoi_leave_radius);
        if leave >= (i64::MAX / 4) as f64 {
            return Err("sync AOI radii exceed the supported fixed-point range");
        }
        if leave <= enter {
            return Err("sync AOI hysteresis must span at least one fixed-point unit");
        }
        Ok(())
    }

    pub(crate) fn aoi(&self) -> Option<AoiConfig> {
        (self.aoi_radius > 0.0).then(|| AoiConfig {
            enter_radius: fixed_radius(self.aoi_radius) as i64,
            leave_radius: fixed_radius(self.aoi_leave_radius) as i64,
        })
    }
}

impl AoiConfig {
    /// 旧邻居可能已经离开候选网格，仍须按退出半径单独判断。
    pub(crate) fn neighbors<'a>(
        self,
        player_id: i64,
        position: &TownVec3,
        candidates: impl Iterator<Item = i64>,
        previous: &HashSet<i64>,
        position_of: impl Fn(i64) -> &'a TownVec3,
    ) -> HashSet<i64> {
        candidates
            .filter(|id| *id != player_id)
            .filter(|id| within_ground_radius(position, position_of(*id), self.enter_radius))
            .chain(
                previous.iter().copied().filter(|id| {
                    within_ground_radius(position, position_of(*id), self.leave_radius)
                }),
            )
            .collect()
    }
}

/// 地面订阅忽略高度，先拓宽再相减以覆盖完整协议坐标范围。
fn within_ground_radius(a: &TownVec3, b: &TownVec3, radius: i64) -> bool {
    let dx = i128::from(a.x) - i128::from(b.x);
    let dz = i128::from(a.z) - i128::from(b.z);
    dx * dx + dz * dz <= i128::from(radius) * i128::from(radius)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbors_keep_previous_members_outside_grid_until_leave_radius() {
        let aoi = AoiConfig {
            enter_radius: 10,
            leave_radius: 12,
        };
        let positions = [0, 10, 11, 12, 13].map(|x| TownVec3 { x, y: 0, z: 0 });
        let neighbors = aoi.neighbors(
            0,
            &positions[0],
            [0, 1, 2].into_iter(),
            &HashSet::from([3, 4]),
            |id| &positions[id as usize],
        );
        assert_eq!(neighbors, HashSet::from([1, 3]));
    }

    #[test]
    fn ground_radius_ignores_height_and_widens_before_subtraction() {
        let a = TownVec3 {
            x: i32::MIN,
            y: i32::MIN,
            z: i32::MAX,
        };
        let b = TownVec3 {
            x: i32::MIN,
            y: i32::MAX,
            z: i32::MAX,
        };
        assert!(within_ground_radius(&a, &b, 0));
        let c = TownVec3 {
            x: i32::MAX,
            y: 0,
            z: i32::MAX,
        };
        assert!(!within_ground_radius(&a, &c, i64::from(i32::MAX)));
    }

    #[test]
    fn aoi_validation_preserves_error_precedence_and_fixed_point_rounding() {
        for (enter, leave, expected) in [
            (-1.0, 0.0, "sync AOI radii must be finite and non-negative"),
            (
                10.0,
                9.0,
                "sync AOI requires aoi_radius >= 0.001 and aoi_leave_radius > aoi_radius",
            ),
            (
                10.0,
                10.0,
                "sync AOI requires aoi_radius >= 0.001 and aoi_leave_radius > aoi_radius",
            ),
            (
                0.0011,
                0.0012,
                "sync AOI hysteresis must span at least one fixed-point unit",
            ),
        ] {
            let config = SyncConfig {
                aoi_radius: enter,
                aoi_leave_radius: leave,
                ..Default::default()
            };
            assert_eq!(config.validate(), Err(expected));
        }
        let config = SyncConfig {
            aoi_radius: 10.0,
            aoi_leave_radius: 12.0,
            ..Default::default()
        };
        assert_eq!(config.aoi().unwrap().enter_radius, 10_000);
        assert_eq!(config.aoi().unwrap().leave_radius, 12_000);
    }
}
