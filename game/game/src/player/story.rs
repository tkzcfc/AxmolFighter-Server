use protocol::game::{StoryCompleteReq, StoryCompleteResp};
use tracing::warn;

use super::PlayerSessionDelegate;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_story_complete(
        &self,
        req: StoryCompleteReq,
    ) -> StoryCompleteResp {
        let Some(account_id) = self
            .account_id()
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id))
        else {
            return response(&req, 0, 401, "please log in first");
        };

        let Some(character) = self.selected_character() else {
            return response(&req, 0, 2, "please select character first");
        };
        let character_id = character.character_id;

        if req.story_id <= 0 {
            return response(&req, character_id, 3, "story id must be positive");
        }

        match complete_story_tx(
            &self.shared.pool,
            account_id,
            character_id,
            req.story_id,
        )
        .await
        {
            Ok(true) => {
                self.update_story_seen_cache(account_id, character_id, req.story_id);
                response(&req, character_id, 0, "")
            }
            Ok(false) => response(
                &req,
                character_id,
                2,
                "character not found or not owned by this account",
            ),
            Err(err) => {
                warn!("story completion failed: {}", err);
                response(&req, character_id, -1, "internal server error")
            }
        }
    }

    fn update_story_seen_cache(&self, account_id: i64, character_id: i64, story_id: i64) {
        if self.shared.session_for_player(account_id) != Some(self.session_id) {
            return;
        }

        let mut guard = self.selected_character.lock().unwrap();
        if let Some(character) = guard.as_mut()
            && character.character_id == character_id
            && !character.story_seen.contains(&story_id)
        {
            character.story_seen.push(story_id);
            character.story_seen.sort_unstable();
        }
        if let Some(character) = guard.clone() {
            self.shared
                .set_selected_character_for_session(self.session_id, character);
        }
    }
}

async fn complete_story_tx(
    pool: &sqlx::PgPool,
    account_id: i64,
    character_id: i64,
    story_id: i64,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let owned = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await?;
    if owned.is_none() {
        return Ok(false);
    }

    let inserted = sqlx::query(
        "INSERT INTO character_story_seen (character_id, story_id) VALUES ($1, $2) \
         ON CONFLICT (character_id, story_id) DO NOTHING",
    )
    .bind(character_id)
    .bind(story_id)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() > 0 {
        sqlx::query("UPDATE characters SET updated_at = NOW() WHERE id = $1")
            .bind(character_id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(true)
}

fn response(
    req: &StoryCompleteReq,
    character_id: i64,
    code: i32,
    message: &str,
) -> StoryCompleteResp {
    StoryCompleteResp {
        code,
        message: message.to_string(),
        story_id: req.story_id,
        character_id,
    }
}
