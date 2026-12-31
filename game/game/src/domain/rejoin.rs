use protocol::game::BattleRejoinInfo;
use protocol::types::{BattlePlayerSpec, FrozenDuelSeat};

use super::battle::{ActivePlayerBattle, BattleRecord};
use crate::repository::skills::valid_authorization_shape;
use crate::tables::GameTables;

/// 仅在一次重入处理中持有，不能跨登录或再次授权。
pub(crate) struct DuelRejoinAttempt {
    pub account_id: i64,
    pub session_id: u32,
    pub active: ActivePlayerBattle,
    pub record: BattleRecord,
    pub lifecycle_epoch: u128,
}

impl ActivePlayerBattle {
    pub(crate) fn rejoin_info(&self) -> BattleRejoinInfo {
        BattleRejoinInfo {
            battle_id: self.battle_id,
            room_id: self.room_id,
            class_ids: self.class_ids.clone(),
            seat: self.duel_seat.clone(),
        }
    }
}

pub(crate) enum RejoinOutcome {
    /// Battle 已确认，仍须在选角提交点核对同场、同账号与队籍。
    Rejoined(DuelRejoinAttempt),
    /// 本场已解除，丢弃参战角色并重新读取请求角色。
    Stale,
    /// 不能证明绑定状态。保留场次，禁止进城。
    Unavailable,
}

#[cfg(test)]
impl RejoinOutcome {
    pub(crate) fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable)
    }
}

/// 此处只决定先读取的候选，终局后必须重查原请求。
pub(crate) fn resolve_select_character(
    requested_character_id: i64,
    active: Option<ActivePlayerBattle>,
) -> (i64, Option<ActivePlayerBattle>) {
    let candidate = active
        .as_ref()
        .map_or(requested_character_id, |battle| battle.character_id);
    (candidate, active)
}

/// 只接收建房已校验的两份 spec。稀疏栏只省略空槽，不得补职业默认装配。
pub(crate) fn freeze_duel_seats(
    tables: &GameTables,
    specs: &[BattlePlayerSpec],
) -> Result<[FrozenDuelSeat; 2], String> {
    let [first, second] = specs else {
        return Err("invalid duel roster".into());
    };
    if first.slot != 0 || second.slot != 1 || first.player_id == second.player_id {
        return Err("invalid duel seats".into());
    }
    let freeze = |spec: &BattlePlayerSpec| -> Result<FrozenDuelSeat, String> {
        let skill_slots = tables.complete_hotbar(&spec.hotbar);
        let authorization = spec.profession_skill_authorization.as_ref()
            .filter(|authorization| valid_authorization_shape(authorization))
            .ok_or("invalid duel skill authorization")?;
        if spec.player_id <= 0
            || spec.character_id <= 0
            || spec.profession_id <= 0
            || spec.current_weapon_id.is_none()
            || spec.appearance.as_ref().is_none_or(|appearance| {
                appearance.current_weapon_id != spec.current_weapon_id
                    || appearance.class_id != spec.class_id
            })
            || skill_slots.iter().filter(|slot| slot.leaf_id != 0).count() != spec.hotbar.len()
        {
            return Err("invalid duel setup".into());
        }
        Ok(FrozenDuelSeat {
            player_id: spec.player_id,
            character_id: spec.character_id,
            slot: Some(spec.slot),
            class_id: spec.class_id,
            profession_id: spec.profession_id,
            current_weapon_id: spec.current_weapon_id,
            skill_slots,
            appearance: spec.appearance.clone(),
            profession_skill_authorization: Some(authorization.clone()),
        })
    };
    Ok([freeze(first)?, freeze(second)?])
}
