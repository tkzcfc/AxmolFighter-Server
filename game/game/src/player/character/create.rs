use super::PlayerSessionDelegate;
use crate::mapping::{character_summary, valid_character_identity};
use crate::player::failed_commit_status;
use crate::repository::character;
use crate::tables::{CharacterClassId, ProfessionId, ResFashionId};
use protocol::game::{CreateCharacterReq, CreateCharacterResp};
use protocol::types::CommitStatus;
use tracing::warn;

fn rejected(code: i32, message: &str) -> CreateCharacterResp {
    CreateCharacterResp {
        code,
        message: message.to_string(),
        commit_status: CommitStatus::Rejected as i32,
        ..Default::default()
    }
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_create_character(
        &self,
        req: CreateCharacterReq,
    ) -> CreateCharacterResp {
        let Some(player_id) = self
            .account_id()
            .filter(|&id| self.live_on_this_session(id))
        else {
            return rejected(401, "please log in first");
        };
        let class = CharacterClassId(req.class_id);
        let Some(profession) = self
            .shared
            .tables
            .base_profession(class)
            .filter(|_| self.shared.tables.creation_enabled(class))
        else {
            return rejected(4, "invalid character class");
        };
        let Some(skin) = self.shared.tables.creation_skin(
            class,
            ResFashionId(req.hair_id),
            ResFashionId(req.clothes_id),
        ) else {
            return rejected(3, "invalid hair or clothes look");
        };
        if !valid_character_identity(&req.name, req.gender) {
            return rejected(5, "invalid character name or gender");
        }
        match self
            .create_character_tx(player_id, &req, profession, skin)
            .await
        {
            Ok(response) => response,
            Err(e) => {
                warn!("character creation failed before commit: {}", e);
                rejected(-1, "internal server error")
            }
        }
    }

    /// 先取得账号行锁，再核对名额并准备回执。提交之后不能再依赖额外的查询。
    async fn create_character_tx(
        &self,
        player_id: i64,
        req: &CreateCharacterReq,
        profession: ProfessionId,
        skin: ResFashionId,
    ) -> Result<CreateCharacterResp, sqlx::Error> {
        let mut tx = self
            .shared
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let max_count = character::lock_roster(&mut tx, player_id).await?;
        if !self.live_on_this_session(player_id) {
            return Ok(rejected(401, "session is no longer active"));
        }
        if character::count_characters(&mut tx, player_id).await? >= i64::from(max_count) {
            return Ok(rejected(2, "character limit reached"));
        }
        let Some(row) =
            character::insert_character(&mut tx, player_id, req, profession, skin).await?
        else {
            return Ok(rejected(1, "character name already exists"));
        };
        character::insert_empty_equipment_slots(&mut tx, row.id).await?;
        let summary = character_summary(&self.shared.tables, player_id, row, Vec::new())?;
        if !self.live_on_this_session(player_id) {
            return Ok(rejected(401, "session is no longer active"));
        }
        if let Err(e) = tx.commit().await {
            warn!(
                "character creation commit failed for session={}",
                self.session_id
            );
            return Ok(CreateCharacterResp {
                commit_status: failed_commit_status(&e) as i32,
                ..rejected(-1, "internal server error")
            });
        }
        if !self.live_on_this_session(player_id) {
            return Ok(CreateCharacterResp {
                commit_status: CommitStatus::CommittedNeedsReload as i32,
                ..rejected(401, "session is no longer active")
            });
        }
        Ok(CreateCharacterResp {
            code: 0,
            message: String::new(),
            summary: Some(summary),
            player_id,
            commit_status: CommitStatus::Confirmed as i32,
        })
    }
}
