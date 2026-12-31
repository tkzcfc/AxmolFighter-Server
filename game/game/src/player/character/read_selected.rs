use protocol::game::{ReadSelectedCharacterReq, ReadSelectedCharacterResp};
use tracing::warn;

use super::prologue::PrologueMark;
use super::{PlayerSessionDelegate, response_fits};
use crate::account::SelectionRef;
use crate::game_shared::SnapshotLoad;

fn error(code: i32, message: &str) -> ReadSelectedCharacterResp {
    ReadSelectedCharacterResp {
        code,
        message: message.into(),
        snapshot: None,
    }
}

impl PlayerSessionDelegate {
    fn selection_for_read(
        &self,
        character_id: i64,
        expected: Option<SelectionRef>,
    ) -> Result<SelectionRef, (i32, &'static str)> {
        let account = &self.shared.account;
        let sessions = account.account_sessions.lock().unwrap();
        let Some(player_id) = self.account_id().filter(|id| {
            self.identity.is_active()
                && sessions.get(id) == Some(&self.session_id)
                && expected.is_none_or(|previous| previous.player_id == *id)
        }) else {
            return Err((401, "session is no longer active"));
        };
        // 先在同一把锁下核对选角代次，再判断是否封存，避免旧读要求新选角重登。
        let selections = account.selections.lock().unwrap();
        let current = selections.identity(self.session_id);
        if expected.is_some() && current != expected {
            return Err((409, "selected character changed"));
        }
        let Some(current) = current else {
            return Err((409, "selected character is not ready"));
        };
        if current.player_id != player_id || current.character_id != character_id {
            return Err((409, "selected character mismatch"));
        }
        if selections.ready(self.session_id).is_none() {
            return Err((
                412,
                "selection expired; sign in again and select a character",
            ));
        }
        Ok(current)
    }

    pub(crate) async fn handle_read_selected_character(
        &self,
        req: ReadSelectedCharacterReq,
    ) -> ReadSelectedCharacterResp {
        let expected = match self.selection_for_read(req.character_id, None) {
            Ok(identity) => identity,
            Err((code, message)) => return error(code, message),
        };
        // 账号许可覆盖整个读取。主库父行锁等待前序写入结束，不补档、不更新缓存。
        let loaded = self
            .shared
            .load_character_snapshot(expected.player_id, req.character_id, SnapshotLoad::ReadOnly)
            .await;
        let publishable = match &loaded {
            Ok(Some(snapshot)) => self.mainline_snapshot_publishable(
                expected.player_id, expected.character_id, snapshot,
            ).await,
            _ => true,
        };
        if let Err((code, message)) = self.selection_for_read(req.character_id, Some(expected)) {
            return error(code, message);
        }
        let snapshot = match loaded {
            Ok(Some(snapshot))
                if snapshot.player_id == expected.player_id
                    && snapshot
                        .character
                        .as_ref()
                        .is_some_and(|c| c.character_id == expected.character_id)
                    && snapshot.inventory.is_some()
                    && snapshot
                        .prologue
                        .as_ref()
                        .and_then(PrologueMark::from_wire)
                        .is_some() =>
            {
                snapshot
            }
            Ok(_) => return error(409, "selected character unavailable"),
            Err(err) => {
                warn!("read selected character failed: {}", err);
                return error(-1, "internal server error");
            }
        };
        if !publishable {
            return error(409, "character progress not confirmed");
        }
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
