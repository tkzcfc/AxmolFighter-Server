use protocol::game::{SkillUpgradeReq, SkillUpgradeResp};
use protocol::types::SkillLevelInfo;
use tracing::warn;

use super::PlayerSessionDelegate;
use crate::tables::{CharacterClassId, GameTables, ProfessionId, SkillLeafId};

impl PlayerSessionDelegate {
    pub(crate) async fn handle_skill_upgrade(&self, req: SkillUpgradeReq) -> SkillUpgradeResp {
        let Some(account_id) = self
            .account_id()
            .filter(|&id| self.shared.account.session_for_player(id) == Some(self.session_id))
        else {
            return response(&req, 0, 0, 0, 401, "please log in first");
        };
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return response(&req, 0, 0, 0, 409, "scene transition in progress");
        };
        // 在取得互斥权后读取角色，不能保留等待切换前的角色快照。
        let Some(character) = self.selected_character() else {
            return response(&req, 0, 0, 0, 2, "please select character first");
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
            return response(
                &req,
                character_id,
                character.profession_id,
                0,
                405,
                "player is in battle",
            );
        }

        match upgrade_skill_tx(
            &self.shared.pool,
            &self.shared.tables,
            account_id,
            character_id,
            &req,
        )
        .await
        {
            Ok(resp) => {
                if resp.code == 0 || resp.code == 7 {
                    self.update_skill_level_cache(account_id, &resp);
                }
                resp
            }
            Err(err) => {
                warn!("skill upgrade failed: {}", err);
                response(&req, character_id, 0, 0, -1, "internal server error")
            }
        }
    }

    fn update_skill_level_cache(&self, account_id: i64, resp: &SkillUpgradeResp) {
        if self.shared.account.session_for_player(account_id) != Some(self.session_id) {
            return;
        }
        let mut guard = self.selected_character.lock().unwrap();
        if let Some(character) = guard.as_mut()
            && character.character_id == resp.character_id
            && character.profession_id == resp.profession_id
        {
            if let Some(entry) = character
                .skill_levels
                .iter_mut()
                .find(|s| s.leaf_id == resp.leaf_id)
            {
                // 等级只增不减，迟到确认不能覆盖较新的确认。
                entry.level = entry.level.max(resp.level);
            } else {
                character.skill_levels.push(SkillLevelInfo {
                    leaf_id: resp.leaf_id,
                    level: resp.level,
                });
                character.skill_levels.sort_by_key(|s| s.leaf_id);
            }
            self.shared
                .account
                .set_selected_character_for_session(self.session_id, character.clone());
        }
    }
}

/// 角色行也是职业切换的锁点，使首次未存档升级与已有存档升级都按角色串行。
async fn upgrade_skill_tx(
    pool: &sqlx::PgPool,
    tables: &GameTables,
    account_id: i64,
    character_id: i64,
    req: &SkillUpgradeReq,
) -> Result<SkillUpgradeResp, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some((class_id, profession_id, role_level)) = sqlx::query_as::<_, (i32, i32, i32)>(
        "SELECT class_id, profession_id, level FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
    )
    .bind(character_id)
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await? else {
        return Ok(response(req, character_id, 0, 0, 2, "character not found or not owned by this account"));
    };
    let current_level = sqlx::query_scalar::<_, i32>(
        "SELECT level FROM character_skill_levels WHERE character_id = $1 AND leaf_id = $2",
    )
    .bind(character_id)
    .bind(req.leaf_id)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(1);

    let next_level = match tables.skill_upgrade(
        CharacterClassId(class_id),
        ProfessionId(profession_id),
        ProfessionId(req.profession_id),
        SkillLeafId(req.leaf_id),
        role_level,
        current_level,
        req.expected_level,
    ) {
        Ok(level) => level,
        Err(err) => {
            return Ok(response(
                req,
                character_id,
                profession_id,
                current_level,
                err.code(),
                err.message(),
            ));
        }
    };
    sqlx::query(
        "INSERT INTO character_skill_levels (character_id, leaf_id, level) VALUES ($1, $2, $3) \
         ON CONFLICT (character_id, leaf_id) DO UPDATE SET level = EXCLUDED.level",
    )
    .bind(character_id)
    .bind(req.leaf_id)
    .bind(next_level)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE characters SET updated_at = NOW() WHERE id = $1")
        .bind(character_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(response(
        req,
        character_id,
        profession_id,
        next_level,
        0,
        "",
    ))
}

fn response(
    req: &SkillUpgradeReq,
    character_id: i64,
    profession_id: i32,
    level: i32,
    code: i32,
    message: &str,
) -> SkillUpgradeResp {
    SkillUpgradeResp {
        code,
        message: message.to_string(),
        leaf_id: req.leaf_id,
        level,
        profession_id,
        character_id,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::service_id::SERVICE_ID_GAME;
    use backend_framework::session::BackendSession;
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::game_shared::GameShared;

    fn delegate() -> PlayerSessionDelegate {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        let shared = GameShared::new(
            pool,
            Arc::new(crate::tables::tests::sample_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        let (identity, owner) = ConnectionIdentity::issue_owned(42);
        let player = PlayerSessionDelegate::new(42, shared, identity);
        player.bind_fixture_identity(owner);
        *player.account_id.lock().unwrap() = Some(100);
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        *player.selected_character.lock().unwrap() = Some(protocol::types::CharacterInfo {
            character_id: 11,
            class_id: 1,
            profession_id: 12,
            skill_levels: vec![SkillLevelInfo {
                leaf_id: 100,
                level: 2,
            }],
            ..Default::default()
        });
        player
    }

    fn request(leaf_id: i32, expected_level: i32) -> SkillUpgradeReq {
        SkillUpgradeReq {
            leaf_id,
            profession_id: 12,
            expected_level,
        }
    }

    #[tokio::test]
    async fn skill_upgrade_requires_live_login_and_selected_character() {
        let player = delegate();
        *player.account_id.lock().unwrap() = None;
        assert_eq!(player.handle_skill_upgrade(request(100, 1)).await.code, 401);
        *player.account_id.lock().unwrap() = Some(100);
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        assert_eq!(player.handle_skill_upgrade(request(100, 1)).await.code, 401);
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        *player.selected_character.lock().unwrap() = None;
        assert_eq!(player.handle_skill_upgrade(request(100, 1)).await.code, 2);
    }

    #[tokio::test]
    async fn skill_upgrade_rejects_scene_transition_and_battle_before_database() {
        let player = delegate();
        let transition = player.shared.account.try_begin_transition(&[42]).unwrap();
        assert_eq!(player.handle_skill_upgrade(request(100, 1)).await.code, 409);
        drop(transition);
        player.shared.domain.battle.bind_battle_session(42, 5, 1);
        let resp = player.handle_skill_upgrade(request(100, 1)).await;
        assert_eq!(resp.code, 405);
        assert_eq!(resp.character_id, 11);
    }

    #[tokio::test]
    async fn skill_upgrade_cache_ignores_old_character_profession_and_session_confirmations() {
        let player = delegate();
        let mut resp = response(&request(100, 1), 22, 12, 3, 0, "");
        player.update_skill_level_cache(100, &resp);
        assert_eq!(
            player.selected_character().unwrap().skill_levels[0].level,
            2
        );
        resp.character_id = 11;
        resp.profession_id = 1;
        player.update_skill_level_cache(100, &resp);
        assert_eq!(
            player.selected_character().unwrap().skill_levels[0].level,
            2
        );
        resp.profession_id = 12;
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        player.update_skill_level_cache(100, &resp);
        assert_eq!(
            player.selected_character().unwrap().skill_levels[0].level,
            2
        );
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        player.update_skill_level_cache(100, &resp);
        assert_eq!(
            player
                .shared
                .account
                .character_for_session(42)
                .unwrap()
                .skill_levels[0]
                .level,
            3
        );
        resp.level = 2;
        player.update_skill_level_cache(100, &resp);
        assert_eq!(
            player.selected_character().unwrap().skill_levels[0].level,
            3
        );
    }

    #[tokio::test]
    #[ignore = "requires AXMOL_TEST_DATABASE_URL for a PostgreSQL database with CREATE SCHEMA permission"]
    async fn skill_upgrade_postgres_persists_serializes_replays_and_restores_levels() {
        let url = std::env::var("AXMOL_TEST_DATABASE_URL").expect("set AXMOL_TEST_DATABASE_URL");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!(
            "skill_upgrade_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let search_path = format!("SET search_path TO {schema}");
        let pool = PgPoolOptions::new()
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
        let account_id = sqlx::query_scalar::<_, i64>("INSERT INTO accounts (account, password_hash) VALUES ('skill_test', 'test_hash') RETURNING id").fetch_one(&pool).await.unwrap();
        let character_id = sqlx::query_scalar::<_, i64>("INSERT INTO characters (player_id, name, class_id, profession_id, level, gold) VALUES ($1, 'skill_test', 1, 12, 100, 777) RETURNING id")
            .bind(account_id).fetch_one(&pool).await.unwrap();
        let other_id = sqlx::query_scalar::<_, i64>("INSERT INTO characters (player_id, name, class_id, profession_id, level) VALUES ($1, 'other_test', 1, 12, 6) RETURNING id")
            .bind(account_id).fetch_one(&pool).await.unwrap();
        let tables = Arc::new(crate::tables::tests::sample_tables());
        let req = request(100, 1);
        let (first, replay) = tokio::join!(
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &req),
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &req),
        );
        let first = first.unwrap();
        let replay = replay.unwrap();
        let mut codes = [first.code, replay.code];
        codes.sort();
        assert_eq!(codes, [0, 7]);
        assert_eq!((first.level, replay.level), (2, 2));
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &request(100, 2))
                .await
                .unwrap()
                .level,
            3
        );
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &request(100, 3))
                .await
                .unwrap()
                .code,
            5
        );
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &request(999, 1))
                .await
                .unwrap()
                .code,
            3
        );
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &request(200, 1))
                .await
                .unwrap()
                .code,
            4
        );
        let mut old_profession = request(100, 3);
        old_profession.profession_id = 1;
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &old_profession)
                .await
                .unwrap()
                .code,
            8
        );
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id + 1, character_id, &req)
                .await
                .unwrap()
                .code,
            2
        );
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id, other_id, &req)
                .await
                .unwrap()
                .code,
            6
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT gold FROM characters WHERE id = $1")
                .bind(character_id)
                .fetch_one(&pool)
                .await
                .unwrap(),
            777
        );
        assert_eq!(
            upgrade_skill_tx(&pool, &tables, account_id, character_id, &request(1200, 1))
                .await
                .unwrap()
                .level,
            2
        );

        let shared = GameShared::new(
            pool.clone(),
            tables,
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        let restored = shared
            .load_character_by_id(character_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            restored.skill_levels,
            vec![
                SkillLevelInfo {
                    leaf_id: 100,
                    level: 3
                },
                SkillLevelInfo {
                    leaf_id: 300,
                    level: 1
                },
                SkillLevelInfo {
                    leaf_id: 1200,
                    level: 2
                },
            ]
        );
        let list = shared.load_characters_for_player(account_id).await.unwrap();
        assert_eq!(
            list.iter()
                .find(|c| c.character_id == character_id)
                .unwrap()
                .skill_levels,
            restored.skill_levels
        );
        assert!(
            shared
                .load_character_by_id(other_id)
                .await
                .unwrap()
                .unwrap()
                .skill_levels
                .iter()
                .all(|s| s.level == 1)
        );

        sqlx::query("UPDATE characters SET profession_id = 1 WHERE id = $1")
            .bind(character_id)
            .execute(&pool)
            .await
            .unwrap();
        let switched = shared
            .load_character_by_id(character_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(switched.skill_levels, restored.skill_levels);
        let mut foreign_leaf = request(1200, 2);
        foreign_leaf.profession_id = 1;
        assert_eq!(
            upgrade_skill_tx(
                &pool,
                &shared.tables,
                account_id,
                character_id,
                &foreign_leaf
            )
            .await
            .unwrap()
            .code,
            4
        );

        for (id, leaf, level, expected_code) in [
            (character_id, 700, 0, "23514"),
            (character_id, 0, 1, "23514"),
            (character_id, 100, 3, "23505"),
            (other_id + 10000, 700, 1, "23503"),
        ] {
            let error = sqlx::query("INSERT INTO character_skill_levels (character_id, leaf_id, level) VALUES ($1, $2, $3)")
                .bind(id).bind(leaf).bind(level).execute(&pool).await.unwrap_err();
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some(expected_code)
            );
        }
        sqlx::query("DELETE FROM characters WHERE id = $1")
            .bind(character_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM character_skill_levels")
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
