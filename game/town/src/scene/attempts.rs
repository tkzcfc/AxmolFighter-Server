use super::{ReturnAnchor, SceneManager};
use std::collections::HashMap;

pub(super) struct EnterAttempt {
    pub(super) enter_id: u64,
    // 无在场玩家时仍需按来源授权查询、回收高水位。
    pub(super) game_instance_id: u32,
    // 离场后仅保留本会话最近离开的角色水位，供返城延续序号；随会话一起回收。
    departed_motion: Option<(i64, u64)>,
}

#[derive(Default)]
pub(super) struct EntryAttempts {
    by_session: HashMap<u32, EnterAttempt>,
    return_anchors: HashMap<i64, ReturnAnchor>,
}

impl SceneManager {
    pub(super) fn consume_attempt(
        &mut self,
        session_id: u32,
        enter_id: u64,
        game_instance_id: u32,
    ) -> Result<(), (i32, &'static str)> {
        if enter_id == 0 {
            return Err((400, "enter_id must be greater than 0"));
        }
        let previous = self.attempts.latest(session_id);
        if previous.is_some_and(|attempt| enter_id <= attempt.enter_id) {
            return Err((409, "stale enter_id"));
        }
        // 地图或移动校验失败也消耗编号，但不能让拒绝的请求接管已有来源。
        let source = self
            .session_presence_game_instance(session_id)
            .or_else(|| previous.map(|attempt| attempt.game_instance_id))
            .unwrap_or(game_instance_id);
        let departed_motion = previous.and_then(|attempt| attempt.departed_motion);
        self.attempts.by_session.insert(
            session_id,
            EnterAttempt {
                enter_id,
                game_instance_id: source,
                departed_motion,
            },
        );
        Ok(())
    }
}

impl EntryAttempts {
    pub(super) fn record_departure(&mut self, session_id: u32, player_id: i64, seq: u64) {
        if let Some(attempt) = self.by_session.get_mut(&session_id) {
            attempt.departed_motion = Some((player_id, seq));
        }
    }

    pub(super) fn departed_seq(&self, session_id: u32, player_id: i64) -> u64 {
        self.latest(session_id)
            .and_then(|attempt| attempt.departed_motion)
            .filter(|(id, _)| *id == player_id)
            .map_or(0, |(_, seq)| seq)
    }

    pub(super) fn accept(&mut self, session_id: u32, player_id: i64, game_instance_id: u32) {
        self.clear_return_for_session(session_id);
        // 另一会话成功接管玩家后，旧关联不能在新会话离场后再复活。
        self.return_anchors.remove(&player_id);
        self.by_session
            .get_mut(&session_id)
            .expect("enter attempt recorded before validation")
            .game_instance_id = game_instance_id;
    }

    pub(super) fn set_return_anchor(&mut self, player_id: i64, anchor: Option<ReturnAnchor>) {
        if let Some(anchor) = anchor {
            self.return_anchors.insert(player_id, anchor);
        } else {
            self.return_anchors.remove(&player_id);
        }
    }

    pub(super) fn return_anchor(&self, player_id: i64) -> Option<&ReturnAnchor> {
        self.return_anchors.get(&player_id)
    }

    fn clear_return_for_session(&mut self, session_id: u32) {
        let Some((player_id, _)) = self.latest(session_id).and_then(|a| a.departed_motion) else {
            return;
        };
        if self.return_anchors.get(&player_id).is_some_and(|a| a.session_id == session_id) {
            self.return_anchors.remove(&player_id);
        }
    }

    pub(super) fn latest(&self, session_id: u32) -> Option<&EnterAttempt> {
        self.by_session.get(&session_id)
    }

    pub(super) fn disconnect(&mut self, session_id: u32) {
        self.clear_return_for_session(session_id);
        self.by_session.remove(&session_id);
    }

    pub(super) fn disconnect_game(&mut self, game_instance_id: u32) {
        self.by_session
            .retain(|_, attempt| attempt.game_instance_id != game_instance_id);
        self.return_anchors
            .retain(|_, anchor| anchor.game_instance_id != game_instance_id);
    }

    pub(super) fn clear(&mut self) {
        self.by_session.clear();
        self.return_anchors.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.by_session.len()
    }
}
