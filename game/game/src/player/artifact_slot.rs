use protocol::game::{ArtifactSlotSyncReq, ArtifactSlotSyncResp};
use protocol::types::ArtifactSlotInfo;
use tracing::warn;

use super::PlayerSessionDelegate;
use crate::artifact_slots::{
    ArtifactSlotError, validate_for_character, validate_shape as validate_slots,
};
use crate::tables::{CharacterClassId, GameTables, ProfessionId};

/// Save transaction outcome; the confirmed set is only produced after commit.
#[derive(Debug)]
enum SaveOutcome {
    /// The character row is missing or owned by another account.
    NotOwned,
    /// Character class/profession or armament ownership rejected the loadout.
    InvalidSlots(ArtifactSlotError),
    /// Committed confirmed occupied slots, sorted by slot.
    Saved(Vec<ArtifactSlotInfo>),
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_artifact_slot_sync(
        &self,
        req: ArtifactSlotSyncReq,
    ) -> ArtifactSlotSyncResp {
        let Some(account_id) = self
            .account_id()
            .filter(|&id| self.shared.account.session_for_player(id) == Some(self.session_id))
        else {
            return response(0, Vec::new(), 401, "please log in first");
        };
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return response(0, Vec::new(), 409, "scene transition in progress");
        };
        // 在取得互斥权后读取角色，不能保留等待切换前的角色快照。
        let Some(character) = self.selected_character() else {
            return response(0, Vec::new(), 2, "please select character first");
        };
        let character_id = character.character_id;
        if self.shared.domain.battle.session_in_battle(self.session_id)
            || self
                .shared
                .domain
                .battle
                .active_battle_for_player(account_id)
                .is_some()
        {
            return response(character_id, Vec::new(), 405, "player is in battle");
        }

        // 空槽位（全零）只表示清除该位置，入库与回显都只包含已占用槽位。
        let occupied = match validate_slots(&req.slots) {
            Ok(occupied) => occupied,
            Err(err) => return response(character_id, Vec::new(), err.code(), &err.message()),
        };

        match save_artifact_slots_tx(
            &self.shared.pool,
            &self.shared.tables,
            account_id,
            character_id,
            &occupied,
        )
        .await
        {
            Ok(SaveOutcome::Saved(confirmed)) => {
                self.update_artifact_slots_cache(account_id, character_id, &confirmed);
                response(character_id, confirmed, 0, "")
            }
            Ok(SaveOutcome::NotOwned) => response(
                character_id,
                Vec::new(),
                2,
                "character not found or not owned by this account",
            ),
            Ok(SaveOutcome::InvalidSlots(err)) => {
                response(character_id, Vec::new(), err.code(), &err.message())
            }
            Err(err) => {
                warn!("artifact slot sync failed: {}", err);
                response(character_id, Vec::new(), -1, "internal server error")
            }
        }
    }

    fn update_artifact_slots_cache(
        &self,
        account_id: i64,
        character_id: i64,
        confirmed: &[ArtifactSlotInfo],
    ) {
        if self.shared.account.session_for_player(account_id) != Some(self.session_id) {
            return;
        }

        let mut guard = self.selected_character.lock().unwrap();
        if let Some(character) = guard.as_mut()
            && character.character_id == character_id
        {
            character.artifact_slots = confirmed.to_vec();
        }
        if let Some(character) = guard.clone() {
            self.shared
                .account
                .set_selected_character_for_session(self.session_id, character);
        }
    }
}

/// 角色行是存档锁点：先锁_owned 行，再在同一事务里校验武装所有权，
/// 整表替换已确认槽位；提交成功后才产出确认集合。
async fn save_artifact_slots_tx(
    pool: &sqlx::PgPool,
    tables: &GameTables,
    account_id: i64,
    character_id: i64,
    occupied: &[ArtifactSlotInfo],
) -> Result<SaveOutcome, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let owned = sqlx::query_as::<_, (i32, i32)>(
        "SELECT class_id, profession_id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((class_id, profession_id)) = owned else {
        return Ok(SaveOutcome::NotOwned);
    };
    if let Err(err) = validate_for_character(
        tables,
        CharacterClassId(class_id),
        ProfessionId(profession_id),
        occupied,
    ) {
        return Ok(SaveOutcome::InvalidSlots(err));
    }

    for slot in occupied {
        let armament_owned = sqlx::query_scalar::<_, i32>(
            "SELECT config_id FROM character_armaments WHERE character_id = $1 AND config_id = $2",
        )
        .bind(character_id)
        .bind(slot.armament_id)
        .fetch_optional(&mut *tx)
        .await?;
        if armament_owned.is_none() {
            return Ok(SaveOutcome::InvalidSlots(
                ArtifactSlotError::ArmamentNotOwned(slot.armament_id),
            ));
        }
    }

    // 整表替换在同一事务里，失败时保留原确认集而不是清空。
    sqlx::query("DELETE FROM character_artifact_slots WHERE character_id = $1")
        .bind(character_id)
        .execute(&mut *tx)
        .await?;
    for slot in occupied {
        sqlx::query(
            "INSERT INTO character_artifact_slots (character_id, slot, armament_id, occupation, star) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(character_id)
        .bind(slot.slot)
        .bind(slot.armament_id)
        .bind(slot.occupation)
        .bind(slot.star)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE characters SET updated_at = NOW() WHERE id = $1")
        .bind(character_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(SaveOutcome::Saved(occupied.to_vec()))
}

fn response(
    character_id: i64,
    confirmed: Vec<ArtifactSlotInfo>,
    code: i32,
    message: &str,
) -> ArtifactSlotSyncResp {
    ArtifactSlotSyncResp {
        code,
        message: message.to_string(),
        confirmed_slots: confirmed,
        character_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot_info(slot: i32, armament_id: i32, occupation: i32, star: i32) -> ArtifactSlotInfo {
        ArtifactSlotInfo {
            slot,
            armament_id,
            occupation,
            star,
        }
    }

    fn occupied_only(slots: &[(i32, i32, i32, i32)]) -> Vec<(i32, i32, i32, i32)> {
        validate_slots(
            &slots
                .iter()
                .map(|&(s, a, o, st)| slot_info(s, a, o, st))
                .collect::<Vec<_>>(),
        )
        .unwrap()
        .iter()
        .map(|s| (s.slot, s.armament_id, s.occupation, s.star))
        .collect()
    }

    #[test]
    fn validate_accepts_empty_partial_and_two_same_occupation_slots() {
        assert_eq!(occupied_only(&[]), Vec::<(i32, i32, i32, i32)>::new());
        // 空槽位是全零，不进入确认集合。
        assert_eq!(
            occupied_only(&[(1, 0, 0, 0)]),
            Vec::<(i32, i32, i32, i32)>::new()
        );
        assert_eq!(occupied_only(&[(2, 3001, 3, 5)]), vec![(2, 3001, 3, 5)]);
        // 只存占用槽位并按位置升序。
        assert_eq!(
            occupied_only(&[(1, 0, 0, 0), (2, 3001, 3, 5)]),
            vec![(2, 3001, 3, 5)]
        );
        assert_eq!(
            occupied_only(&[(2, 3002, 3, 25), (1, 3001, 3, 1)]),
            vec![(1, 3001, 3, 1), (2, 3002, 3, 25)]
        );
    }

    #[test]
    fn validate_rejects_invalid_shapes() {
        for slots in [
            vec![(1, 3001, 3, 5), (2, 3002, 3, 5), (1, 0, 0, 0)],
            vec![(3, 3001, 3, 5)],
            vec![(0, 3001, 3, 5)],
            vec![(1, 3001, 3, 5), (1, 3002, 4, 5)],
            vec![(1, 0, 3, 0)],
            vec![(1, 0, 0, 5)],
            vec![(1, -1, 0, 0)],
            vec![(1, 3001, 0, 5)],
            vec![(1, 3001, 5, 5)],
            vec![(1, 3001, 3, 0)],
            vec![(1, 3001, 3, 26)],
        ] {
            let req_slots: Vec<ArtifactSlotInfo> = slots
                .iter()
                .map(|&(s, a, o, st)| slot_info(s, a, o, st))
                .collect();
            assert_eq!(
                validate_slots(&req_slots).unwrap_err(),
                ArtifactSlotError::InvalidShape,
                "expected shape rejection for {:?}",
                slots
            );
        }
    }

    #[test]
    fn artifact_slots_require_character_base_class_and_allow_repeated_weapon_id() {
        let tables = crate::tables::tests::sample_tables();
        let same_class = vec![slot_info(1, 3001, 1, 5), slot_info(2, 3001, 1, 25)];
        assert!(
            validate_for_character(&tables, CharacterClassId(1), ProfessionId(12), &same_class)
                .is_ok()
        );
        assert!(crate::artifact_slots::validate_owned(&same_class, &[3001]).is_ok());
        for slots in [
            vec![slot_info(1, 3001, 2, 5)],
            vec![slot_info(1, 3001, 1, 5), slot_info(2, 3002, 4, 25)],
        ] {
            assert!(matches!(
                validate_for_character(&tables, CharacterClassId(1), ProfessionId(12), &slots),
                Err(ArtifactSlotError::DifferentClass { .. })
            ));
        }
        assert_eq!(
            validate_for_character(&tables, CharacterClassId(1), ProfessionId(2), &same_class),
            Err(ArtifactSlotError::Profession(
                crate::tables::ProfessionError::DifferentClass
            ))
        );
        assert_eq!(
            validate_for_character(&tables, CharacterClassId(1), ProfessionId(999), &same_class),
            Err(ArtifactSlotError::Profession(
                crate::tables::ProfessionError::Unknown
            ))
        );
    }

    #[tokio::test]
    #[ignore = "requires AXMOL_TEST_DATABASE_URL for a PostgreSQL database with CREATE SCHEMA permission"]
    async fn artifact_slot_postgres_rejects_unowned_saves_idempotently_and_restores() {
        crate::player::pg_test_support::with_schema(4, check_artifact_slot).await;
    }

    async fn check_artifact_slot(pool: sqlx::PgPool) {
        let tables = crate::tables::tests::sample_tables();
        let account_id = sqlx::query_scalar::<_, i64>("INSERT INTO accounts (account, password_hash) VALUES ('artifact_test', 'test_hash') RETURNING id").fetch_one(&pool).await.unwrap();
        let character_id = sqlx::query_scalar::<_, i64>("INSERT INTO characters (player_id, name, class_id, profession_id, level) VALUES ($1, 'artifact_test', 1, 12, 100) RETURNING id")
            .bind(account_id).fetch_one(&pool).await.unwrap();
        // unlock-all 语义：所有权即 character_armaments 中的行，本地 star 与槽位 star 无关。
        for config_id in [3001, 3002] {
            sqlx::query(
                "INSERT INTO character_armaments (character_id, config_id) VALUES ($1, $2)",
            )
            .bind(character_id)
            .bind(config_id)
            .execute(&pool)
            .await
            .unwrap();
        }

        // 未拥有的武装拒绝保存且不落库。
        let unowned = vec![slot_info(1, 9999, 1, 5)];
        assert!(matches!(
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &unowned)
                .await
                .unwrap(),
            SaveOutcome::InvalidSlots(ArtifactSlotError::ArmamentNotOwned(9999))
        ));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM character_artifact_slots WHERE character_id = $1"
            )
            .bind(character_id)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0
        );
        // 其他账号/不存在的角色一律视为无所有权。
        assert!(matches!(
            save_artifact_slots_tx(&pool, &tables, account_id + 1, character_id, &[])
                .await
                .unwrap(),
            SaveOutcome::NotOwned
        ));

        let confirmed_set = vec![slot_info(1, 3001, 1, 5), slot_info(2, 3002, 1, 25)];
        let first =
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &confirmed_set)
                .await
                .unwrap();
        // 同一集合幂等重存仍为成功。
        let replay =
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &confirmed_set)
                .await
                .unwrap();
        match (first, replay) {
            (SaveOutcome::Saved(a), SaveOutcome::Saved(b)) => assert_eq!(a, b),
            other => panic!("expected idempotent saves, got {:?}", other),
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM character_artifact_slots WHERE character_id = $1"
            )
            .bind(character_id)
            .fetch_one(&pool)
            .await
            .unwrap(),
            2
        );

        // 按锁定角色的基础职业校验；拒绝请求不能清除已保存的合法集合。
        let foreign = vec![slot_info(1, 3001, 2, 5), slot_info(2, 3002, 1, 25)];
        assert!(matches!(
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &foreign)
                .await
                .unwrap(),
            SaveOutcome::InvalidSlots(ArtifactSlotError::DifferentClass {
                slot: 1,
                occupation: 2,
                class_id: 1
            })
        ));
        let saved: Vec<(i32, i32, i32, i32)> = sqlx::query_as(
            "SELECT slot, armament_id, occupation, star FROM character_artifact_slots WHERE character_id = $1 ORDER BY slot",
        ).bind(character_id).fetch_all(&pool).await.unwrap();
        assert_eq!(saved, vec![(1, 3001, 1, 5), (2, 3002, 1, 25)]);

        // 同一已拥有武装可以占用两个位置；不添加武装 id 唯一性规则。
        let repeated = vec![slot_info(1, 3001, 1, 5), slot_info(2, 3001, 1, 25)];
        assert!(matches!(
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &repeated).await.unwrap(),
            SaveOutcome::Saved(slots) if slots == repeated
        ));

        sqlx::query("UPDATE characters SET profession_id = 2 WHERE id = $1")
            .bind(character_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &[])
                .await
                .unwrap(),
            SaveOutcome::InvalidSlots(ArtifactSlotError::Profession(
                crate::tables::ProfessionError::DifferentClass
            ))
        ));
        sqlx::query("UPDATE characters SET profession_id = 12 WHERE id = $1")
            .bind(character_id)
            .execute(&pool)
            .await
            .unwrap();

        // 只保存一个槽位：另一位置被整表替换清除，加载不补零。
        let single = vec![slot_info(2, 3002, 1, 20)];
        assert!(matches!(
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &single)
                .await
                .unwrap(),
            SaveOutcome::Saved(_)
        ));

        let shared = crate::game_shared::GameShared::new(
            pool.clone(),
            std::sync::Arc::new(crate::tables::tests::sample_tables()),
            backend_framework::session::BackendSession::new(
                backend_framework::service_id::SERVICE_ID_GAME,
                1,
            ),
        );
        let restored = shared
            .load_character_by_id(character_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            restored.artifact_slots,
            vec![slot_info(2, 3002, 1, 20)],
            "missing rows must stay absent, no zero-slot padding"
        );
        // 损坏或跨角色职业存档必须显式失败，不能在重连加载时静默修复。
        sqlx::query("UPDATE character_artifact_slots SET occupation = 2 WHERE character_id = $1")
            .bind(character_id)
            .execute(&pool)
            .await
            .unwrap();
        for error in [
            shared
                .load_character_progress(character_id)
                .await
                .err()
                .unwrap(),
            shared.load_character_by_id(character_id).await.unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("artifact slot 2 occupation 2 does not match character class 1"),
                "{error}"
            );
        }
        // 全清空后恢复为空 vec。
        assert!(matches!(
            save_artifact_slots_tx(&pool, &tables, account_id, character_id, &[])
                .await
                .unwrap(),
            SaveOutcome::Saved(_)
        ));
        let cleared = shared
            .load_character_by_id(character_id)
            .await
            .unwrap()
            .unwrap();
        assert!(cleared.artifact_slots.is_empty());

        // 角色删除级联清空槽位表。
        sqlx::query("DELETE FROM characters WHERE id = $1")
            .bind(character_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM character_artifact_slots")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
    }
}
