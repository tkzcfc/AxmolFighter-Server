use protocol::game::{ReadSelectedCharacterReq, ReadSelectedCharacterResp};
use tracing::warn;

use super::{PlayerSessionDelegate, response_fits};
use crate::game_shared::SnapshotLoad;

fn error(code: i32, message: &str) -> ReadSelectedCharacterResp {
    ReadSelectedCharacterResp {
        code,
        message: message.into(),
        snapshot: None,
    }
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_read_selected_character(
        &self,
        req: ReadSelectedCharacterReq,
    ) -> ReadSelectedCharacterResp {
        let Some(player_id) = self
            .account_id()
            .filter(|&id| self.live_on_this_session(id))
        else {
            return error(401, "session is no longer active");
        };
        let account = &self.shared.account;
        let Some(expected) = account.ready_selection_ref_for_session(self.session_id) else {
            return error(409, "selected character is not ready");
        };
        if expected.player_id != player_id || expected.character_id != req.character_id {
            return error(409, "selected character mismatch");
        }
        // 账号许可覆盖整个读取。主库父行锁等待前序写入结束，不补档、不更新缓存。
        let loaded = self
            .shared
            .load_character_snapshot(player_id, req.character_id, SnapshotLoad::ReadOnly)
            .await;
        let sessions = account.account_sessions.lock().unwrap();
        if !self.identity.is_active()
            || self.account_id() != Some(player_id)
            || sessions.get(&player_id) != Some(&self.session_id)
        {
            return error(401, "session is no longer active");
        }
        if account.ready_selection_ref_for_session(self.session_id) != Some(expected) {
            return error(409, "selected character changed");
        }
        drop(sessions);
        let snapshot = match loaded {
            Ok(Some(snapshot))
                if snapshot.player_id == player_id
                    && snapshot
                        .character
                        .as_ref()
                        .is_some_and(|c| c.character_id == expected.character_id)
                    && snapshot.inventory.is_some() =>
            {
                snapshot
            }
            Ok(_) => return error(409, "selected character unavailable"),
            Err(err) => {
                warn!("read selected character failed: {}", err);
                return error(-1, "internal server error");
            }
        };
        let response = ReadSelectedCharacterResp {
            snapshot: Some(snapshot),
            ..Default::default()
        };
        if !response_fits(&response) {
            return error(-1, "character snapshot exceeds frame size");
        }
        response
    }
}
