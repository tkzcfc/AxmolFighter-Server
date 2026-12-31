use protocol::game::{FinishPrologueReq, FinishPrologueResp};
use protocol::types::CommitStatus;
use tracing::warn;

use super::PlayerSessionDelegate;
use super::prologue::{PrologueFinishError, PrologueMark, PrologueTerminal};

fn failure(character_id: i64, code: i32, message: &str, status: CommitStatus) -> FinishPrologueResp {
    FinishPrologueResp {
        character_id,
        code,
        message: message.into(),
        terminal_reason: None,
        commit_status: status.into(),
    }
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_finish_prologue(&self, req: FinishPrologueReq) -> FinishPrologueResp {
        let reject = |code, message| failure(req.character_id, code, message, CommitStatus::Rejected);
        let (original, selected) = match self.write_selection(req.character_id) {
            Ok(selection) => selection,
            Err((code, message)) => return reject(code, message),
        };
        let Some(reason) = PrologueTerminal::from_wire(req.reason) else {
            return reject(3, "invalid prologue finish reason");
        };
        if self.prologue_battle_active(original.player_id) {
            return reject(405, "player is in battle");
        }

        // 序章终态只是引导标记，不是战斗结果，不调用通关、任务或发奖逻辑。
        let receipt = match self
            .finish_prologue_tx(req.character_id, Some(original), reason)
            .await
        {
            Ok(receipt) => receipt,
            Err(error) => {
                return match error {
                    PrologueFinishError::InactiveSession => {
                        reject(401, "session is no longer active")
                    }
                    PrologueFinishError::CharacterNotOwned => {
                        reject(2, "character not found or not owned")
                    }
                    PrologueFinishError::NotApplicable => {
                        reject(3, "prologue does not apply to this character")
                    }
                    PrologueFinishError::SelectionChanged => reject(409, "selected character changed"),
                    PrologueFinishError::TransitionBusy => reject(409, "scene transition in progress"),
                    PrologueFinishError::ActiveBattle => reject(405, "player is in battle"),
                    PrologueFinishError::Storage(error) => {
                        warn!("prologue write failed before commit: {error}");
                        reject(-1, "internal server error")
                    }
                    PrologueFinishError::CommitFailed { status, error } => {
                        warn!("prologue commit failed: {error}");
                        if status == CommitStatus::Rejected {
                            reject(-1, "prologue transaction rolled back")
                        } else {
                            self.reload_selection(original).await;
                            failure(
                                req.character_id,
                                409,
                                "prologue commit outcome unknown; reload character",
                                status,
                            )
                        }
                    }
                };
            }
        };

        let finished = PrologueMark::Finished(receipt.terminal);
        let confirmed = receipt.commit_status == CommitStatus::Confirmed
            && if selected.prologue == finished {
                self.with_live_selection(original, |records| {
                    records
                        .ready(original.session_id)
                        .is_some_and(|(key, current)| key == original && current.prologue == finished)
                })
            } else if matches!(selected.prologue, PrologueMark::Pending { .. }) {
                self.confirm_selection(original, &selected, |next| next.prologue = finished)
            } else {
                false
            };
        if confirmed {
            FinishPrologueResp {
                code: 0,
                message: String::new(),
                character_id: receipt.character_id,
                terminal_reason: Some(receipt.terminal.wire()),
                commit_status: CommitStatus::Confirmed.into(),
            }
        } else {
            self.reload_selection(original).await;
            let mut response = failure(
                receipt.character_id,
                409,
                "prologue committed; reload character",
                CommitStatus::CommittedNeedsReload,
            );
            response.terminal_reason = Some(receipt.terminal.wire());
            response
        }
    }
}
