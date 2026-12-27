use protocol::game::{StoryCompleteReq, StoryCompleteResp};
use protocol::types::CommitStatus;

use super::PlayerSessionDelegate;
use super::progress::{WriteFailure, snapshot_fits};
use crate::repository::story;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_story_complete(&self, req: StoryCompleteReq) -> StoryCompleteResp {
        match self.complete_story(&req).await {
            Ok(()) => StoryCompleteResp {
                story_id: req.story_id,
                character_id: req.character_id,
                commit_status: CommitStatus::Confirmed.into(),
                ..Default::default()
            },
            Err(error) => StoryCompleteResp {
                code: error.code,
                message: error.message.into(),
                story_id: req.story_id,
                character_id: error.character_id(req.character_id),
                commit_status: error.status.into(),
            },
        }
    }

    async fn complete_story(&self, req: &StoryCompleteReq) -> Result<(), WriteFailure> {
        let (expected, selected) = self
            .write_selection(req.character_id)
            .map_err(|(code, message)| WriteFailure::reject(code, message))?;
        if !self.shared.tables.known_story(req.story_id) {
            return Err(WriteFailure::reject(3, "invalid story id"));
        }
        // 剧情不改变开局资料，完成记录与场景切换互不占用。
        let mut tx = self.begin_progress_write(expected).await?;
        let seen = story::complete(&mut tx, expected.character_id, req.story_id).await?;
        if !snapshot_fits(expected, &selected, |next| {
            next.character.story_seen.clone_from(&seen)
        }) {
            return Err(WriteFailure::reject(
                413,
                "story progress exceeds the packet size limit",
            ));
        }
        self.finish_progress_write(expected, &selected, tx.commit().await, |next| {
            next.character.story_seen = seen;
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::progress::tests::delegate;
    use std::sync::Arc;

    #[tokio::test]
    async fn story_rejects_unknown_ids_keeps_request_identity_and_does_not_take_scene_lock() {
        let player = delegate().await;
        let before = player.selected_character().unwrap();
        let _transition = player.shared.account.try_begin_transition(&[42]).unwrap();
        for (id, code) in [(0, 3), (-1, 3), (i64::MAX, 3), (10_001_010_101, -1)] {
            let response = player
                .handle_story_complete(StoryCompleteReq {
                    character_id: 11,
                    story_id: id,
                })
                .await;
            assert_eq!(
                (
                    response.code,
                    response.commit_status(),
                    response.character_id,
                    response.story_id
                ),
                (code, CommitStatus::Rejected, 0, id)
            );
        }
        assert!(Arc::ptr_eq(&before, &player.selected_character().unwrap()));
    }
}
