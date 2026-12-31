use protocol::types::TownVec3;

use crate::rules::POSITION_SCALE;

use super::{TownMapId, TownNpcId, TownNpcPlacement, TownNpcSlot};

#[derive(Debug, Clone, Copy)]
pub(crate) struct NpcPresenceQuery {
    pub session_id: u32,
    pub player_id: i64,
    /// 当前已接受的入场编号，不是最近一次尝试编号。
    pub accepted_enter_id: u64,
    pub map_id: TownMapId,
    pub slot: TownNpcSlot,
    pub npc_id: TownNpcId,
}

/// 由服务端调用者提供的 X/Z 半宽，单位为像素；不得由请求载荷指定。
#[derive(Debug, Clone, Copy)]
pub(crate) struct NpcInteractionBounds {
    pub half_x_px: u32,
    pub half_z_px: u32,
}

impl NpcInteractionBounds {
    pub(crate) fn contains(self, placement: &TownNpcPlacement, pos: &TownVec3) -> bool {
        // 先按协议尺度放大配置值，再做宽整数差，避免精度退化和 i32 溢出。
        let scale = POSITION_SCALE as i64;
        let dx = i64::from(pos.x) - i64::from(placement.x_px) * scale;
        let dz = i64::from(pos.z) - i64::from(placement.z_px) * scale;
        dx.abs() <= i64::from(self.half_x_px) * scale
            && dz.abs() <= i64::from(self.half_z_px) * scale
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NpcPresenceError {
    UnauthorizedGame,
    StaleGameSource,
    NotInTown,
    SessionPlayerMismatch,
    WrongGameInstance,
    StaleEntry,
    WrongScene,
    NpcPlacementMismatch,
    UnverifiedPosition,
    InvalidRequest,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangle_includes_both_edges_and_ignores_height() {
        let bounds = NpcInteractionBounds {
            half_x_px: 100,
            half_z_px: 40,
        };
        let placement = TownNpcPlacement {
            npc_id: TownNpcId(1),
            x_px: -500,
            z_px: 100,
        };
        for (x, z, inside) in [
            (-600_000, 60_000, true),
            (-400_000, 140_000, true),
            (-600_001, 100_000, false),
            (-399_999, 100_000, false),
            (-500_000, 59_999, false),
            (-500_000, 140_001, false),
        ] {
            assert_eq!(
                bounds.contains(&placement, &TownVec3 { x, y: i32::MAX, z }),
                inside
            );
        }
        let distant_placement = TownNpcPlacement {
            x_px: i32::MIN,
            ..placement
        };
        assert!(!bounds.contains(&distant_placement, &TownVec3::default()));
    }
}
