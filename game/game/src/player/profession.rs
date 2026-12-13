use protocol::game::{ProfessionChangeReq, ProfessionChangeResp};
use protocol::types::SkillSlotInfo;
use tracing::warn;

use crate::tables::{
    CharacterClassId, HotbarError, ProfessionChange, ProfessionError, ProfessionId,
};

use super::PlayerSessionDelegate;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_profession_change(
        &self,
        req: ProfessionChangeReq,
    ) -> ProfessionChangeResp {
        let Some(account_id) = self
            .account_id()
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id))
        else {
            return Self::profession_error(401, "please log in first");
        };
        let Some(character) = self.selected_character() else {
            return Self::profession_error(2, "please select character first");
        };
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return Self::profession_error(409, "scene transition in progress");
        };
        if self.shared.session_in_battle(self.session_id)
            || self.shared.active_battle_for_player(account_id).is_some()
        {
            return Self::profession_error(405, "player is in battle");
        }

        let target = ProfessionId(req.profession_id);
        let result = self
            .change_profession_tx(account_id, character.character_id, target)
            .await;
        match result {
            Ok((profession_id, slots)) => {
                self.update_profession_cache(
                    account_id,
                    character.character_id,
                    profession_id,
                    &slots,
                );
                ProfessionChangeResp {
                    code: 0,
                    message: String::new(),
                    profession_id: profession_id.0,
                    slots,
                }
            }
            Err(ProfessionTxError::Rule(err)) => Self::profession_error(err.code(), err.message()),
            Err(ProfessionTxError::Hotbar(err)) => {
                Self::profession_error(err.code(), err.message())
            }
            Err(ProfessionTxError::CharacterNotOwned) => {
                Self::profession_error(2, "character not found or not owned by this account")
            }
            Err(ProfessionTxError::Database(err)) => {
                warn!("profession change failed: {}", err);
                Self::profession_error(-1, "internal server error")
            }
        }
    }

    async fn change_profession_tx(
        &self,
        account_id: i64,
        character_id: i64,
        target: ProfessionId,
    ) -> Result<(ProfessionId, Vec<SkillSlotInfo>), ProfessionTxError> {
        let mut tx = self.shared.pool.begin().await?;
        let Some((class_id, current_id)) = sqlx::query_as::<_, (i32, i32)>(
            "SELECT class_id, profession_id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
        )
        .bind(character_id)
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Err(ProfessionTxError::CharacterNotOwned);
        };

        let current = ProfessionId(current_id);
        let action = self
            .shared
            .tables
            .profession_change(CharacterClassId(class_id), current, target)
            .map_err(ProfessionTxError::Rule)?;
        let slots = match action {
            ProfessionChange::Unchanged => {
                let saved = sqlx::query_as::<_, (i32, i32)>(
                    "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot ASC",
                )
                .bind(character_id)
                .fetch_all(&mut *tx)
                .await?;
                let saved: Vec<SkillSlotInfo> = saved
                    .into_iter()
                    .map(|(slot, leaf_id)| SkillSlotInfo { slot, leaf_id })
                    .collect();
                if saved.is_empty() {
                    self.shared
                        .tables
                        .default_hotbar_full(current)
                        .ok_or(ProfessionTxError::Rule(ProfessionError::MissingLoadout))?
                } else {
                    self.shared
                        .tables
                        .validate_hotbar(&saved)
                        .map_err(ProfessionTxError::Hotbar)?;
                    saved
                }
            }
            ProfessionChange::Replace(defaults) => {
                sqlx::query(
                    "UPDATE characters SET profession_id = $2, updated_at = NOW() WHERE id = $1",
                )
                .bind(character_id)
                .bind(target.0)
                .execute(&mut *tx)
                .await?;
                replace_skill_slots(&mut tx, character_id, &defaults).await?;
                defaults
            }
        };

        tx.commit().await?;
        Ok((target, slots))
    }

    fn update_profession_cache(
        &self,
        account_id: i64,
        character_id: i64,
        profession_id: ProfessionId,
        slots: &[SkillSlotInfo],
    ) {
        if self.shared.session_for_player(account_id) != Some(self.session_id) {
            return;
        }
        let mut guard = self.selected_character.lock().unwrap();
        if let Some(character) = guard.as_mut()
            && character.character_id == character_id
        {
            character.profession_id = profession_id.0;
            character.skill_slots = slots.to_vec();
            character.skill_levels = self
                .shared
                .tables
                .confirmed_skill_levels(profession_id, &character.skill_levels);
        }
        if let Some(character) = guard.clone() {
            self.shared
                .set_selected_character_for_session(self.session_id, character);
        }
    }

    fn profession_error(code: i32, message: &str) -> ProfessionChangeResp {
        ProfessionChangeResp {
            code,
            message: message.to_string(),
            profession_id: 0,
            slots: Vec::new(),
        }
    }
}

async fn replace_skill_slots(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    character_id: i64,
    slots: &[SkillSlotInfo],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM character_skill_slots WHERE character_id = $1")
        .bind(character_id)
        .execute(&mut **tx)
        .await?;
    for slot in slots {
        sqlx::query(
            "INSERT INTO character_skill_slots (character_id, slot, leaf_id) VALUES ($1, $2, $3)",
        )
        .bind(character_id)
        .bind(slot.slot)
        .bind(slot.leaf_id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

enum ProfessionTxError {
    Rule(ProfessionError),
    Hotbar(HotbarError),
    CharacterNotOwned,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for ProfessionTxError {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::service_id::SERVICE_ID_GAME;
    use backend_framework::session::BackendSession;
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::game_shared::GameShared;

    async fn delegate() -> PlayerSessionDelegate {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        // A missed boundary check returns PoolClosed immediately; these tests never open a DB connection.
        pool.close().await;
        let tables = crate::tables::tests::sample_tables();
        let shared = GameShared::new(
            pool,
            Arc::new(tables),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        let (identity, owner) = ConnectionIdentity::issue_owned(42);
        let player = PlayerSessionDelegate::new(42, shared, identity);
        player.bind_fixture_identity(owner);
        *player.account_id.lock().unwrap() = Some(100);
        player
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        player
    }

    fn select_character(player: &PlayerSessionDelegate) {
        *player.selected_character.lock().unwrap() = Some(protocol::types::CharacterInfo {
            character_id: 11,
            class_id: 1,
            profession_id: 1,
            ..Default::default()
        });
    }

    #[tokio::test]
    async fn profession_change_rejects_while_scene_transition_is_active() {
        let player = delegate().await;
        select_character(&player);
        let _transition = player.shared.try_begin_transition(&[42]).unwrap();

        let response = player
            .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
            .await;

        assert_eq!(response.code, 409);
    }

    #[tokio::test]
    async fn profession_change_rejects_while_in_battle() {
        let player = delegate().await;
        select_character(&player);
        player.shared.bind_battle_session(42, 5, 1);

        let response = player
            .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
            .await;

        assert_eq!(response.code, 405);
    }

    #[tokio::test]
    async fn profession_change_rejects_replaced_session_before_database() {
        let player = delegate().await;
        select_character(&player);
        player
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);

        let response = player
            .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
            .await;
        assert_eq!(response.code, 401);
    }

    #[tokio::test]
    async fn profession_change_keeps_unselected_character_on_live_session() {
        let player = delegate().await;
        let unselected = player
            .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
            .await;
        assert_eq!(unselected.code, 2);

        select_character(&player);
        let live = player
            .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
            .await;
        assert_eq!(
            (live.code, live.message.as_str()),
            (-1, "internal server error")
        );

        *player.account_id.lock().unwrap() = None;
        assert_eq!(
            player
                .handle_profession_change(ProfessionChangeReq { profession_id: 12 })
                .await
                .code,
            401
        );
    }

    #[tokio::test]
    async fn profession_change_cache_ignores_replaced_session_confirmations() {
        let player = delegate().await;
        select_character(&player);
        player
            .shared
            .set_selected_character_for_session(42, player.selected_character().unwrap());
        player
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);

        let slots = vec![SkillSlotInfo {
            slot: 1,
            leaf_id: 100,
        }];
        player.update_profession_cache(100, 11, ProfessionId(12), &slots);
        assert_eq!(player.selected_character().unwrap().profession_id, 1);
        assert_eq!(
            player.shared.character_for_session(42).unwrap().profession_id,
            1
        );

        player
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        player.update_profession_cache(100, 11, ProfessionId(12), &slots);
        assert_eq!(player.selected_character().unwrap().profession_id, 12);
        assert_eq!(player.selected_character().unwrap().skill_slots, slots);
    }
}
