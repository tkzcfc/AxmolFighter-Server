use protocol::game::BattleRejoinInfo;

use super::battle::ActivePlayerBattle;

/// 重连尝试的结果。
pub(crate) enum RejoinOutcome {
    /// 已接回战斗，客户端应直接进入战斗界面而不是城镇。
    Rejoined(BattleRejoinInfo),
    /// 权威终局（战斗不存在 / 已结束 / 本玩家不可恢复）：已清本玩家该场次，可正常选角进城镇。
    Stale,
    /// 非终局（通信失败 / 非法调用 / 解析错误 / 过期回复）：战斗保留，选角必须失败以便重试。
    Unavailable,
}

#[cfg(test)]
impl RejoinOutcome {
    pub(crate) fn rejoined(self) -> Option<BattleRejoinInfo> {
        match self {
            Self::Rejoined(info) => Some(info),
            Self::Stale | Self::Unavailable => None,
        }
    }

    pub(crate) fn is_stale(&self) -> bool {
        matches!(self, Self::Stale)
    }

    pub(crate) fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable)
    }
}

/// 选角只在权威终局后才能成功进城；暂不可用必须带着可重试的战斗错误返回。
pub(crate) fn select_rejoin_payload(
    outcome: RejoinOutcome,
) -> Result<Option<BattleRejoinInfo>, (i32, &'static str)> {
    match outcome {
        RejoinOutcome::Rejoined(info) => Ok(Some(info)),
        RejoinOutcome::Stale => Ok(None),
        RejoinOutcome::Unavailable => Err((405, "player is in battle")),
    }
}

/// 选角时的重连决定：账号有进行中的战斗则必须选回参战角色并重连（忽略请求的角色），
/// 否则按请求选角。返回最终角色 id 与需要重连的战斗。
pub(crate) fn resolve_select_character(
    requested_character_id: i64,
    active: Option<ActivePlayerBattle>,
) -> (i64, Option<ActivePlayerBattle>) {
    match active {
        Some(battle) => (battle.character_id, Some(battle)),
        None => (requested_character_id, None),
    }
}
