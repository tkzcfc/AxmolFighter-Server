use super::SceneManager;
use std::collections::HashMap;

pub(super) struct EnterAttempt {
    pub(super) enter_id: u64,
    // 无在场玩家时仍需按来源授权查询、回收高水位。
    pub(super) game_instance_id: u32,
}

#[derive(Default)]
pub(super) struct EntryAttempts {
    by_session: HashMap<u32, EnterAttempt>,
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
        self.attempts.by_session.insert(
            session_id,
            EnterAttempt {
                enter_id,
                game_instance_id: source,
            },
        );
        Ok(())
    }
}

impl EntryAttempts {
    pub(super) fn accept(&mut self, session_id: u32, game_instance_id: u32) {
        self.by_session
            .get_mut(&session_id)
            .expect("enter attempt recorded before validation")
            .game_instance_id = game_instance_id;
    }

    pub(super) fn latest(&self, session_id: u32) -> Option<&EnterAttempt> {
        self.by_session.get(&session_id)
    }

    pub(super) fn disconnect(&mut self, session_id: u32) {
        self.by_session.remove(&session_id);
    }

    pub(super) fn disconnect_game(&mut self, game_instance_id: u32) {
        self.by_session
            .retain(|_, attempt| attempt.game_instance_id != game_instance_id);
    }

    pub(super) fn clear(&mut self) {
        self.by_session.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.by_session.len()
    }
}
