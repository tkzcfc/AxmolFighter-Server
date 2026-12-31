use super::PlayerSessionDelegate;
use crate::mapping::{character_summary, valid_character_identity};
use crate::player::failed_commit_status;
use crate::repository::{character, progress, skills};
use crate::tables::{CharacterClassId, ProfessionId, ResFashionId};
use protocol::game::{CreateCharacterReq, CreateCharacterResp};
use protocol::types::CommitStatus;
use tracing::warn;

pub(crate) mod prologue;

#[cfg(test)]
mod tests;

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
        self.create_character_with_policy(req, self.shared.tables.prologue_creation_policy())
            .await
    }

    async fn create_character_with_policy(
        &self,
        req: CreateCharacterReq,
        prologue_policy: prologue::CreationPolicy,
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
            .create_character_tx(player_id, &req, profession, skin, prologue_policy)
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
        prologue_policy: prologue::CreationPolicy,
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
        // 刚插入的父行是首次初始化的依据。初始化任一步失败均随创角回滚。
        if row.player_id != player_id || row.class_id != req.class_id || row.profession_id != profession.0 {
            return Err(sqlx::Error::Protocol("created character identity mismatch".into()));
        }
        prologue::insert_pending_for_creation(&mut tx, &row, prologue_policy).await?;
        let slots = self
            .shared
            .tables
            .default_hotbar_full(ProfessionId(row.profession_id))
            .ok_or_else(|| sqlx::Error::Protocol("missing initial skill loadout".into()))?;
        skills::validate_slots(&self.shared.tables, &slots)
            .map_err(|e| sqlx::Error::Protocol(e.message().into()))?;
        let pets = self.shared.tables.initial_pets();
        progress::insert_initial_progress(&mut tx, row.id, &slots, &pets).await?;
        character::insert_empty_equipment_slots(&mut tx, row.id).await?;
        let summary = character_summary(&self.shared.tables, player_id, row, Vec::new())?;
        if !self.live_on_this_session(player_id) {
            return Ok(rejected(401, "session is no longer active"));
        }
        let response = CreateCharacterResp {
            code: 0,
            message: String::new(),
            summary: Some(summary),
            player_id,
            commit_status: CommitStatus::Confirmed as i32,
        };
        if !super::response_fits(&response) {
            return Ok(rejected(-1, "character summary exceeds packet limit"));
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
        Ok(response)
    }
}
