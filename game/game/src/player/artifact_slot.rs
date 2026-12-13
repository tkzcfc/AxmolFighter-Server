use protocol::game::{ArtifactSlotSyncReq, ArtifactSlotSyncResp};
use protocol::types::ArtifactSlotInfo;
use tracing::warn;

use super::PlayerSessionDelegate;

/// Exactly two authored artifact positions exist on the wire.
const MAX_SLOTS: usize = 2;
/// Occupation ids are 1-based and never zero for an occupied slot.
const OCCUPATION_MIN: i32 = 1;
const OCCUPATION_MAX: i32 = 4;
/// Authored star range; the server does not cap star by character_armaments.star.
const STAR_MIN: i32 = 1;
const STAR_MAX: i32 = 25;

/// Shape/duplicate validation rejects before any database access.
#[derive(Debug, PartialEq, Eq)]
enum SlotErrorCode {
    /// slots.len()>2, slot outside {1,2}, duplicate position, mixed empty fields
    /// or occupied fields outside their ranges.
    InvalidShape,
    /// Two occupied slots share the same occupation.
    DuplicateOccupation,
}

/// Save transaction outcome; the confirmed set is only produced after commit.
#[derive(Debug)]
enum SaveOutcome {
    /// The character row is missing or owned by another account.
    NotOwned,
    /// An occupied slot references an armament this character does not own.
    ArmamentNotOwned(i32),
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
            Err(SlotErrorCode::InvalidShape) => {
                return response(character_id, Vec::new(), 3, "invalid artifact slot shape");
            }
            Err(SlotErrorCode::DuplicateOccupation) => {
                return response(
                    character_id,
                    Vec::new(),
                    4,
                    "two occupied slots share the same occupation",
                );
            }
        };

        match save_artifact_slots_tx(&self.shared.pool, account_id, character_id, &occupied).await {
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
            Ok(SaveOutcome::ArmamentNotOwned(armament_id)) => response(
                character_id,
                Vec::new(),
                5,
                &format!("armament {armament_id} is not owned by this character"),
            ),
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

/// 校验并收集已占用槽位：位置必须属于 {1,2} 且唯一；空槽位为全零；
/// 已占用槽位要求 armament_id>0、occupation 与 star 在授权范围内。
/// 两个已占用槽位的职业必须不同。
fn validate_slots(slots: &[ArtifactSlotInfo]) -> Result<Vec<ArtifactSlotInfo>, SlotErrorCode> {
    if slots.len() > MAX_SLOTS {
        return Err(SlotErrorCode::InvalidShape);
    }

    let mut seen_slot_1 = false;
    let mut seen_slot_2 = false;
    let mut occupied = Vec::new();
    for slot in slots {
        // 位置必须属于 {1,2} 且只能出现一次。
        let slot_ok = match slot.slot {
            1 if !seen_slot_1 => {
                seen_slot_1 = true;
                true
            }
            2 if !seen_slot_2 => {
                seen_slot_2 = true;
                true
            }
            _ => false,
        };
        if !slot_ok {
            return Err(SlotErrorCode::InvalidShape);
        }

        if slot.armament_id == 0 {
            if slot.occupation != 0 || slot.star != 0 {
                return Err(SlotErrorCode::InvalidShape);
            }
            continue;
        }
        if slot.armament_id < 0
            || !(OCCUPATION_MIN..=OCCUPATION_MAX).contains(&slot.occupation)
            || !(STAR_MIN..=STAR_MAX).contains(&slot.star)
        {
            return Err(SlotErrorCode::InvalidShape);
        }
        occupied.push(ArtifactSlotInfo {
            slot: slot.slot,
            armament_id: slot.armament_id,
            occupation: slot.occupation,
            star: slot.star,
        });
    }

    if occupied.len() == 2 && occupied[0].occupation == occupied[1].occupation {
        return Err(SlotErrorCode::DuplicateOccupation);
    }
    occupied.sort_by_key(|slot| slot.slot);
    Ok(occupied)
}

/// 角色行是存档锁点：先锁_owned 行，再在同一事务里校验武装所有权，
/// 整表替换已确认槽位；提交成功后才产出确认集合。
async fn save_artifact_slots_tx(
    pool: &sqlx::PgPool,
    account_id: i64,
    character_id: i64,
    occupied: &[ArtifactSlotInfo],
) -> Result<SaveOutcome, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let owned = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await?;
    if owned.is_none() {
        return Ok(SaveOutcome::NotOwned);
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
            return Ok(SaveOutcome::ArmamentNotOwned(slot.armament_id));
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
    fn validate_accepts_empty_partial_and_two_distinct_occupation_slots() {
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
            occupied_only(&[(2, 3002, 4, 25), (1, 3001, 3, 1)]),
            vec![(1, 3001, 3, 1), (2, 3002, 4, 25)]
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
                SlotErrorCode::InvalidShape,
                "expected shape rejection for {:?}",
                slots
            );
        }
    }

    #[test]
    fn validate_rejects_two_occupied_slots_with_same_occupation() {
        let req_slots = vec![slot_info(1, 3001, 3, 5), slot_info(2, 3002, 3, 25)];
        assert_eq!(
            validate_slots(&req_slots).unwrap_err(),
            SlotErrorCode::DuplicateOccupation
        );
    }

    #[tokio::test]
    #[ignore = "requires AXMOL_TEST_DATABASE_URL for a PostgreSQL database with CREATE SCHEMA permission"]
    async fn artifact_slot_postgres_rejects_unowned_saves_idempotently_and_restores() {
        let url = std::env::var("AXMOL_TEST_DATABASE_URL").expect("set AXMOL_TEST_DATABASE_URL");
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!(
            "artifact_slot_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let search_path = format!("SET search_path TO {schema}");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let sql = search_path.clone();
                Box::pin(async move {
                    sqlx::query(&sql).execute(connection).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        // 对独立 schema 运行真实迁移，避免影响开发库现有角色。
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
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
        let unowned = vec![slot_info(1, 9999, 3, 5)];
        assert!(matches!(
            save_artifact_slots_tx(&pool, account_id, character_id, &unowned)
                .await
                .unwrap(),
            SaveOutcome::ArmamentNotOwned(9999)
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
            save_artifact_slots_tx(&pool, account_id + 1, character_id, &[])
                .await
                .unwrap(),
            SaveOutcome::NotOwned
        ));

        let confirmed_set = vec![slot_info(1, 3001, 3, 5), slot_info(2, 3002, 4, 25)];
        let first = save_artifact_slots_tx(&pool, account_id, character_id, &confirmed_set)
            .await
            .unwrap();
        // 同一集合幂等重存仍为成功。
        let replay = save_artifact_slots_tx(&pool, account_id, character_id, &confirmed_set)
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

        // 只保存一个槽位：另一位置被整表替换清除，加载不补零。
        let single = vec![slot_info(2, 3002, 4, 20)];
        assert!(matches!(
            save_artifact_slots_tx(&pool, account_id, character_id, &single)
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
            vec![slot_info(2, 3002, 4, 20)],
            "missing rows must stay absent, no zero-slot padding"
        );
        // 全清空后恢复为空 vec。
        assert!(matches!(
            save_artifact_slots_tx(&pool, account_id, character_id, &[])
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
        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    }
}
