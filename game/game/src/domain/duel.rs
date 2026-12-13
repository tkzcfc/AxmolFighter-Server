use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 决斗邀请有效期：超时后邀请作废，目标不能再接受。
pub(crate) const DUEL_INVITE_TTL: Duration = Duration::from_secs(30);

/// 待定决斗：挑战者已发出邀请，等待目标回应。
#[derive(Clone, Copy)]
pub(crate) struct PendingDuel {
    pub challenger_session: u32,
    pub challenger_player_id: i64,
    pub target_session: u32,
    pub target_player_id: i64,
    pub created_at: Instant,
}

impl PendingDuel {
    pub(crate) fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) >= DUEL_INVITE_TTL
    }
}

#[derive(Default)]
pub(crate) struct DuelState {
    pub(crate) pending_duels: Mutex<HashMap<u32, PendingDuel>>,
    pub(crate) preparing_duels: Mutex<HashSet<u32>>,
}

impl DuelState {
    pub(crate) fn add_pending_duel(&self, pending: PendingDuel) {
        self.pending_duels
            .lock()
            .unwrap()
            .insert(pending.challenger_session, pending);
    }

    pub(crate) fn find_pending_duel_for_target(&self, target_session: u32) -> Option<PendingDuel> {
        self.pending_duels
            .lock()
            .unwrap()
            .values()
            .find(|p| p.target_session == target_session)
            .copied()
    }

    /// 移除并返回所有已过期的邀请，由调用方通知挑战者。
    pub(crate) fn take_expired_duels(&self, now: Instant) -> Vec<PendingDuel> {
        let mut duels = self.pending_duels.lock().unwrap();
        let expired: Vec<PendingDuel> = duels
            .values()
            .filter(|p| p.is_expired(now))
            .copied()
            .collect();
        for p in &expired {
            duels.remove(&p.challenger_session);
        }
        expired
    }

    pub(crate) fn has_pending_duel_from(&self, challenger_session: u32) -> bool {
        self.pending_duels
            .lock()
            .unwrap()
            .contains_key(&challenger_session)
    }

    pub(crate) fn remove_pending_duel(&self, challenger_session: u32) -> Option<PendingDuel> {
        self.pending_duels
            .lock()
            .unwrap()
            .remove(&challenger_session)
    }

    pub(crate) fn remove_pending_duels_for_session(&self, session_id: u32) {
        let mut duels = self.pending_duels.lock().unwrap();
        duels.retain(|_, p| p.challenger_session != session_id && p.target_session != session_id);
    }
}
