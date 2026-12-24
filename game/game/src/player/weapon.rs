use protocol::game::{WeaponSelectReq, WeaponSelectResp};
use protocol::types::CharacterInfo;
use tracing::warn;

use super::{PlayerSessionDelegate, same_selection};
use crate::repository::skills::lock_profession;
use crate::tables::{CharacterClassId, ProfessionId};

fn reject(code: i32, message: &str) -> WeaponSelectResp {
    WeaponSelectResp {
        code,
        message: message.into(),
        ..Default::default()
    }
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_weapon_select(&self, req: WeaponSelectReq) -> WeaponSelectResp {
        let Some(account) = self
            .account_id()
            .filter(|&id| self.live_on_this_session(id))
        else {
            return reject(401, "please log in first");
        };
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return reject(409, "scene transition in progress");
        };
        let Some(character) = self.selected_character() else {
            return reject(2, "please select character first");
        };
        let battle = &self.shared.domain.battle;
        if battle.session_in_battle(self.session_id)
            || battle.active_battle_for_player(account).is_some()
        {
            return reject(405, "player is in battle");
        }
        if character.character_id != req.character_id {
            return reject(2, "selected character mismatch");
        }
        if character.profession_id != req.profession_id {
            return reject(8, "profession changed; reload character");
        }
        let Some(weapon) = req.current_weapon_id else {
            return reject(3, "missing current weapon");
        };
        if self
            .shared
            .tables
            .validate_weapon_selection(req.profession_id, weapon)
            .is_err()
        {
            return reject(3, "invalid weapon selection");
        }
        if character.current_weapon_id.is_none()
            || !self
                .shared
                .account
                .character_for_session(self.session_id)
                .is_some_and(|c| same_selection(&c, &character))
        {
            return reject(409, "character or session changed; reload character");
        }
        match self.save_weapon(account, &character, weapon).await {
            Ok(Some(error)) => error,
            Err(err) => {
                warn!("weapon selection failed: {err}");
                reject(-1, "internal server error")
            }
            Ok(None) => {
                if !self.confirm_weapon(account, &character, weapon) {
                    return reject(409, "character or session changed; reload character");
                }
                self.notify_town_appearance();
                WeaponSelectResp {
                    character_id: character.character_id,
                    profession_id: character.profession_id,
                    current_weapon_id: Some(weapon),
                    ..Default::default()
                }
            }
        }
    }

    fn confirm_weapon(&self, account: i64, expected: &CharacterInfo, weapon: i32) -> bool {
        self.confirm_loadout(account, expected, |c| c.current_weapon_id = Some(weapon))
    }

    async fn save_weapon(
        &self,
        account: i64,
        expected: &CharacterInfo,
        weapon: i32,
    ) -> Result<Option<WeaponSelectResp>, sqlx::Error> {
        let mut tx = self.shared.pool.begin().await?;
        let Some(row) = lock_profession(&mut tx, expected.character_id, account).await? else {
            return Ok(Some(reject(
                2,
                "character not found or not owned by this account",
            )));
        };
        let tables = &self.shared.tables;
        if row.class_id != expected.class_id
            || row.profession_id != expected.profession_id
            || tables
                .validate_profession(
                    CharacterClassId(row.class_id),
                    ProfessionId(row.profession_id),
                )
                .is_err()
        {
            return Ok(Some(reject(8, "invalid or changed profession")));
        }
        if Some(row.current_weapon_id) != expected.current_weapon_id
            || tables
                .validate_weapon_selection(row.profession_id, row.current_weapon_id)
                .is_err()
        {
            return Ok(Some(reject(
                409,
                "invalid or changed current weapon; reload character",
            )));
        }
        if tables
            .validate_weapon_selection(row.profession_id, weapon)
            .is_err()
        {
            return Ok(Some(reject(3, "invalid weapon selection")));
        }
        if row.current_weapon_id != weapon {
            sqlx::query(
                "UPDATE characters SET current_weapon_id = $2, updated_at = NOW() WHERE id = $1",
            )
            .bind(expected.character_id)
            .bind(weapon)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::battle::ActivePlayerBattle;

    async fn fixture() -> PlayerSessionDelegate {
        let p = crate::player::progress::tests::delegate().await;
        p.shared
            .account
            .set_selected_character_for_session(42, p.selected_character().unwrap());
        p
    }

    fn request() -> WeaponSelectReq {
        WeaponSelectReq {
            character_id: 11,
            profession_id: 12,
            current_weapon_id: Some(0),
        }
    }

    #[tokio::test]
    async fn selection_rejects_invalid_requests_before_database() {
        let p = fixture().await;
        for current_weapon_id in [None, Some(-1), Some(i32::MAX)] {
            let r = p
                .handle_weapon_select(WeaponSelectReq {
                    current_weapon_id,
                    ..request()
                })
                .await;
            assert_eq!((r.code, r.current_weapon_id), (3, None));
        }
        assert_eq!(
            p.handle_weapon_select(WeaponSelectReq {
                character_id: 12,
                ..request()
            })
            .await
            .code,
            2
        );
        assert_eq!(
            p.handle_weapon_select(WeaponSelectReq {
                profession_id: 1,
                ..request()
            })
            .await
            .code,
            8
        );
        // Explicit zero reaches the closed test pool, unlike an absent field.
        assert_eq!(p.handle_weapon_select(request()).await.code, -1);
        p.shared
            .account
            .selected_characters
            .lock()
            .unwrap()
            .get_mut(&42)
            .unwrap()
            .current_weapon_id = None;
        assert_eq!(p.handle_weapon_select(request()).await.code, 409);
        p.revoke_identity();
        assert_eq!(p.handle_weapon_select(request()).await.code, 401);
    }

    #[tokio::test]
    async fn selection_rejects_transition_and_each_battle_index_independently() {
        let p = fixture().await;
        let guard = p.shared.account.try_begin_transition(&[42]).unwrap();
        assert_eq!(p.handle_weapon_select(request()).await.code, 409);
        drop(guard);
        let battle = &p.shared.domain.battle;
        battle.bind_player_battle(
            100,
            ActivePlayerBattle {
                battle_id: 5,
                battle_instance_id: 3,
                room_id: 30002,
                character_id: 11,
                class_ids: vec![1, 2],
            },
        );
        assert_eq!(p.handle_weapon_select(request()).await.code, 405);
        battle.clear_player_battle(100, 5);
        battle.bind_battle_session(42, 5, 3);
        assert_eq!(p.handle_weapon_select(request()).await.code, 405);
    }

    #[tokio::test]
    async fn stale_confirmation_cannot_overwrite_either_mirror() {
        let p = fixture().await;
        let initial = p.selected_character().unwrap();
        let mut other = initial.clone();
        other.profession_id = 1;
        p.shared
            .account
            .set_selected_character_for_session(42, other.clone());
        assert!(!p.confirm_weapon(100, &initial, 3001));
        assert_eq!(p.selected_character().unwrap(), initial);
        assert_eq!(p.shared.account.character_for_session(42).unwrap(), other);
        p.shared
            .account
            .set_selected_character_for_session(42, initial.clone());
        assert!(p.confirm_weapon(100, &initial, 3001));
        assert!(!p.confirm_weapon(100, &initial, 0));
        let confirmed = p.selected_character().unwrap();
        assert_eq!(confirmed.current_weapon_id, Some(3001));
        p.shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        assert!(!p.confirm_weapon(100, &confirmed, 0));
        assert_eq!(p.selected_character().unwrap(), confirmed);
        assert_eq!(
            p.shared.account.character_for_session(42).unwrap(),
            confirmed
        );
    }
}
