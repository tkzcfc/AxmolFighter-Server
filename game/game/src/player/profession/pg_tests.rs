use std::sync::Arc;

use crate::repository::skills::{self, Loadout, WeaponId};
use crate::tables::CharacterClassId;
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use protocol::game::SkillSlotsSyncReq;
use protocol::types::{CharacterInfo, SkillSlotInfo};
use sqlx::PgPool;

use super::*;
use crate::game_shared::{GameShared, SnapshotLoad};

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn hotbar_sixteen_slots_postgres_save_restore_and_profession_defaults() {
    crate::player::pg_test_support::with_schema(1, async |pool| {
        let tables = crate::tables::tests::sixteen_slot_tables();
        let account_id: i64 = sqlx::query_scalar("INSERT INTO accounts (account, password_hash) VALUES ('hotbar16_test', 'test_hash') RETURNING id")
            .fetch_one(&pool).await.unwrap();
        let character_id: i64 = sqlx::query_scalar("INSERT INTO characters (player_id, name, class_id, profession_id, level,hair_fashion_id,clothes_fashion_id,skin_fashion_id) VALUES ($1, 'hotbar16_test', 1, 1, 100,101004,101002,101007) RETURNING id")
            .bind(account_id).fetch_one(&pool).await.unwrap();
        let mut saved = tables.default_hotbar_full(ProfessionId(1)).unwrap();
        for entry in saved.iter_mut().filter(|entry| entry.slot >= 13) {
            entry.leaf_id = entry.slot * 100;
        }
        tables.validate_hotbar(&saved).unwrap();
        let mut tx = pool.begin().await.unwrap();
        assert!(skills::lock_profession(&mut tx, character_id, account_id).await.unwrap().is_some());
        if skills::replace_skill_slots(&mut tx, character_id, &saved).await.is_err() {
            panic!("failed to save sixteen skill slots");
        }
        tx.commit().await.unwrap();
        let shared = GameShared::new(pool.clone(), Arc::new(tables), BackendSession::new(SERVICE_ID_GAME, 1));
        let restored = shared.load_character_snapshot(account_id,character_id,SnapshotLoad::ReadOnly).await.unwrap().unwrap().character.unwrap();
        assert_eq!(restored.skill_slots, saved);
        let (identity, owner) = ConnectionIdentity::issue_owned(42);
        let player = PlayerSessionDelegate::new(42, shared.clone(), identity);
        player.bind_fixture_identity(owner);
        *player.account_id.lock().unwrap() = Some(account_id);
        shared.account.account_sessions.lock().unwrap().insert(account_id,42);
        shared.account.seed_selection_for_test(account_id,42,crate::account::SelectedCharacter::for_test(restored));
        let empty = shared.tables.complete_hotbar(&[]);
        let response = player.handle_skill_slots_sync(SkillSlotsSyncReq{character_id,profession_id:1,slots:empty.iter().cloned().rev().collect()}).await;
        assert_eq!((response.code,response.commit_status,response.character_id,response.profession_id), (0,CommitStatus::Confirmed as i32,character_id,1));
        assert_eq!(response.slots, empty);
        let reread = shared.load_character_snapshot(account_id,character_id,SnapshotLoad::ReadOnly).await.unwrap().unwrap().character.unwrap();
        assert_eq!(reread.skill_slots, empty);
        let transfer = player.handle_profession_change(change(character_id,1)).await;
        assert_eq!((transfer.code, transfer.commit_status, transfer.character_id, transfer.profession_id, transfer.current_weapon_id), (0,CommitStatus::Confirmed as i32,character_id,12,Some(0)));
        let defaults = transfer.slots;
        assert_eq!(defaults.len(), 16);
        assert!(defaults.iter().filter(|entry| entry.slot >= 13).all(|entry| entry.leaf_id == 0));
        let restored = shared.load_character_snapshot(account_id,character_id,SnapshotLoad::ReadOnly).await.unwrap().unwrap().character.unwrap();
        assert_eq!(restored.skill_slots, defaults);
    }).await;
}

fn change(character_id: i64, expected_profession_id: i32) -> ProfessionChangeReq {
    ProfessionChangeReq {
        character_id,
        expected_profession_id,
        profession_id: 12,
    }
}

async fn isolated(case: impl AsyncFnOnce(PlayerSessionDelegate, CharacterInfo) + Send + 'static) {
    crate::player::pg_test_support::with_schema(1, async move |db| {
        let (player, initial) = seed(db).await;
        assert_state(&player, &initial).await;
        case(player, initial).await;
    })
    .await;
}

fn slots(leaves: [i32; 3]) -> Vec<SkillSlotInfo> {
    (1..=3)
        .zip(leaves)
        .map(|(slot, leaf_id)| SkillSlotInfo { slot, leaf_id })
        .collect()
}

async fn seed(pool: PgPool) -> (PlayerSessionDelegate, CharacterInfo) {
    let account_id: i64 = sqlx::query_scalar("INSERT INTO accounts (account, password_hash) VALUES ('profession_test', 'test_hash') RETURNING id")
        .fetch_one(&pool).await.unwrap();
    let character_id: i64 = sqlx::query_scalar("INSERT INTO characters (player_id, name, class_id, profession_id, level, hair_fashion_id, clothes_fashion_id, skin_fashion_id) VALUES ($1, 'profession_test', 1, 1, 100, 101004, 101002, 101007) RETURNING id")
        .bind(account_id).fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO character_skill_slots (character_id, slot, leaf_id) VALUES ($1, 1, 100), ($1, 2, 0), ($1, 3, 300)")
        .bind(character_id).execute(&pool).await.unwrap();
    let tables = Arc::new(crate::tables::tests::sample_tables());
    sqlx::query("UPDATE characters SET current_weapon_id=3001 WHERE id=$1")
        .bind(character_id)
        .execute(&pool)
        .await
        .unwrap();
    let initial = CharacterInfo {
        active_pet_id: Some(0),
        current_weapon_id: Some(3001),
        character_id,
        class_id: 1,
        profession_id: 1,
        level: 100,
        skill_slots: slots([100, 0, 300]),
        ..Default::default()
    };
    let shared = GameShared::new(pool, tables, BackendSession::new(SERVICE_ID_GAME, 1));
    let (identity, owner) = ConnectionIdentity::issue_owned(42);
    let player = PlayerSessionDelegate::new(42, shared, identity);
    player.bind_fixture_identity(owner);
    *player.account_id.lock().unwrap() = Some(account_id);
    player
        .shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(account_id, 42);
    player.shared.account.seed_selection_for_test(
        account_id,
        42,
        crate::account::SelectedCharacter::for_test(initial.clone()),
    );
    (player, initial)
}

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn weapon_postgres_rejects_invalid_records_and_preserves_manual_slots() {
    isolated(async |player, mut expected| {
        let id = expected.character_id;
        let account = player.account_id().unwrap();
        for weapon in [0, 3001, 3001] {
            let response = player
                .handle_weapon_select(protocol::game::WeaponSelectReq {
                    character_id: id,
                    profession_id: 1,
                    current_weapon_id: Some(weapon),
                })
                .await;
            assert_eq!(
                (
                    response.code,
                    response.character_id,
                    response.profession_id,
                    response.current_weapon_id
                ),
                (0, id, 1, Some(weapon))
            );
            assert_eq!(response.commit_status, CommitStatus::Confirmed as i32);
            expected.current_weapon_id = Some(weapon);
            assert_state(&player, &expected).await;
            let loaded = player
                .shared
                .load_character_snapshot(account, id, SnapshotLoad::ReadOnly)
                .await
                .unwrap()
                .unwrap();
            let loaded = loaded.character.unwrap();
            assert_eq!(loaded.current_weapon_id, Some(weapon));
            assert_eq!(loaded.skill_slots, expected.skill_slots);
            assert_eq!(
                player.shared.load_roster(account).await.unwrap().characters[0].current_weapon_id,
                Some(weapon)
            );
        }
        sqlx::query("UPDATE characters SET current_weapon_id=$2 WHERE id=$1")
            .bind(id)
            .bind(i32::MAX)
            .execute(&player.shared.pool)
            .await
            .unwrap();
        assert!(
            player
                .shared
                .load_character_snapshot(account, id, SnapshotLoad::ReadOnly)
                .await
                .is_err()
        );
        assert!(player.shared.load_roster(account).await.is_err());
        assert_eq!(player.handle_profession_change(change(id, 1)).await.code, 9);
        assert_eq!(player.selected_character().unwrap().character, expected);
        let row: (i32, i32) =
            sqlx::query_as("SELECT profession_id,current_weapon_id FROM characters WHERE id=$1")
                .bind(id)
                .fetch_one(&player.shared.pool)
                .await
                .unwrap();
        assert_eq!(row, (1, i32::MAX));
    })
    .await;
}

async fn assert_state(player: &PlayerSessionDelegate, expected: &CharacterInfo) {
    let pool = &player.shared.pool;
    let profession: i32 = sqlx::query_scalar("SELECT profession_id FROM characters WHERE id = $1")
        .bind(expected.character_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(profession, expected.profession_id);
    let weapon: i32 = sqlx::query_scalar("SELECT current_weapon_id FROM characters WHERE id=$1")
        .bind(expected.character_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(Some(weapon), expected.current_weapon_id);
    let saved: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT slot, leaf_id FROM character_skill_slots WHERE character_id = $1 ORDER BY slot",
    )
    .bind(expected.character_id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        saved,
        expected
            .skill_slots
            .iter()
            .map(|s| (s.slot, s.leaf_id))
            .collect::<Vec<_>>()
    );
    let selected = player.selected_character().unwrap();
    assert_eq!(&selected.character, expected);
    assert!(Arc::ptr_eq(
        &selected,
        &player.shared.account.character_for_session(42).unwrap()
    ));
}

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn profession_postgres_rolls_back_both_slot_replacements() {
    isolated(async |player, initial| {
        let pool = &player.shared.pool;
        // Sequence increments survive rollback. Reaching the second INSERT proves the
        // first reused an occupied primary key successfully after DELETE.
        sqlx::query("CREATE SEQUENCE slot_insert_attempt").execute(pool).await.unwrap();
        sqlx::query("ALTER TABLE character_skill_slots ADD CONSTRAINT reject_second_insert CHECK (nextval('slot_insert_attempt') % 2 = 1) NOT VALID")
            .execute(pool).await.unwrap();
        let transfer = player.handle_profession_change(change(initial.character_id, 1)).await;
        assert_eq!((transfer.code,transfer.commit_status,transfer.current_weapon_id,transfer.character_id), (-1,CommitStatus::Rejected as i32,None,0));
        assert!(transfer.slots.is_empty());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT last_value FROM slot_insert_attempt").fetch_one(pool).await.unwrap(), 2);
        assert_state(&player, &initial).await;

        let save = player.handle_skill_slots_sync(SkillSlotsSyncReq { character_id: initial.character_id, profession_id: 1, slots: slots([300, 100, 0]) }).await;
        assert_eq!((save.code,save.commit_status,save.character_id), (-1,CommitStatus::Rejected as i32,0));
        assert!(save.slots.is_empty());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT last_value FROM slot_insert_attempt").fetch_one(pool).await.unwrap(), 4);
        assert_state(&player, &initial).await;
    }).await;
}

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn profession_postgres_retry_preserves_manual_slots_and_rejects_stale_save() {
    isolated(async |player, mut expected| {
        let transfer = player
            .handle_profession_change(change(expected.character_id, 1))
            .await;
        assert_eq!(
            (
                transfer.code,
                transfer.profession_id,
                transfer.character_id,
                transfer.current_weapon_id,
                transfer.commit_status
            ),
            (
                0,
                12,
                expected.character_id,
                Some(3001),
                CommitStatus::Confirmed as i32
            )
        );
        expected.profession_id = 12;
        expected.skill_slots = slots([0, 1200, 0]);
        assert_eq!(transfer.slots, expected.skill_slots);
        assert_state(&player, &expected).await;

        expected.skill_slots = slots([1200, 300, 100]);
        let save = player
            .handle_skill_slots_sync(SkillSlotsSyncReq {
                character_id: expected.character_id,
                profession_id: 12,
                slots: expected.skill_slots.clone(),
            })
            .await;
        assert_eq!(
            (
                save.code,
                save.commit_status,
                save.character_id,
                save.profession_id
            ),
            (0, CommitStatus::Confirmed as i32, expected.character_id, 12)
        );
        assert_eq!(save.slots, expected.skill_slots);
        assert_state(&player, &expected).await;

        let retry = player
            .handle_profession_change(change(expected.character_id, 12))
            .await;
        assert_eq!((retry.code, retry.profession_id), (0, 12));
        assert_eq!(retry.slots, expected.skill_slots);
        assert_eq!(retry.current_weapon_id, expected.current_weapon_id);
        let stale_change = player
            .handle_profession_change(change(expected.character_id, 1))
            .await;
        assert_eq!(
            (
                stale_change.code,
                stale_change.commit_status,
                stale_change.character_id
            ),
            (8, CommitStatus::Rejected as i32, 0)
        );
        assert!(stale_change.slots.is_empty() && stale_change.current_weapon_id.is_none());
        assert_state(&player, &expected).await;

        let stale = player
            .handle_skill_slots_sync(SkillSlotsSyncReq {
                character_id: expected.character_id,
                profession_id: 1,
                slots: slots([100, 0, 300]),
            })
            .await;
        assert_eq!(stale.code, 8);
        assert_state(&player, &expected).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires AXMOL_TEST_DATABASE_URL for a disposable PostgreSQL database with CREATE SCHEMA permission"]
async fn loadout_recovers_after_commit_and_rejects_corrupt_or_changed_rows() {
    isolated(async |player, initial| {
        let pool = &player.shared.pool;
        let id = initial.character_id;
        // 锁内重新核对所有权、基础职业和原职业，即使已缓存的请求看起来合法。
        for (column, changed, original, code) in [("class_id",2,1,8),("profession_id",12,1,8),("current_weapon_id",0,3001,9)] {
            let sql = format!("UPDATE characters SET {column}=$2 WHERE id=$1");
            sqlx::query(&sql).bind(id).bind(changed).execute(pool).await.unwrap();
            let refused = player.handle_profession_change(change(id,1)).await;
            assert_eq!((refused.code,refused.commit_status,refused.character_id), (code,CommitStatus::Rejected as i32,0));
            assert!(refused.slots.is_empty() && refused.current_weapon_id.is_none());
            sqlx::query(&sql).bind(id).bind(original).execute(pool).await.unwrap();
            assert_state(&player, &initial).await;
        }
        // 写入成功也不能相信请求值。模拟数据库在转职时意外修改武器，整组必须回滚。
        sqlx::query("CREATE FUNCTION alter_weapon() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.current_weapon_id := 0; RETURN NEW; END $$").execute(pool).await.unwrap();
        sqlx::query("CREATE TRIGGER stale_weapon BEFORE UPDATE OF profession_id ON characters FOR EACH ROW EXECUTE FUNCTION alter_weapon()").execute(pool).await.unwrap();
        let refused = player.handle_profession_change(change(id,1)).await;
        assert_eq!((refused.code,refused.commit_status),(-1,CommitStatus::Rejected as i32));
        assert_state(&player, &initial).await;
        sqlx::query("DROP TRIGGER stale_weapon ON characters").execute(pool).await.unwrap();

        let (identity, old) = player.ready_selection().unwrap();
        let mut tx = pool.begin().await.unwrap();
        let current = skills::lock_loadout(&mut tx, identity).await.unwrap().unwrap();
        let target = Loadout { class:CharacterClassId(1), profession:ProfessionId(12), weapon:WeaponId(3001), slots:slots([0,1200,0]) };
        let saved = skills::store_loadout(&mut tx, identity, current, target).await.unwrap();
        tx.commit().await.unwrap();
        // 转职已提交时旧缓存版本已失效。收尾必须重读已提交内容，不能返回确定拒绝。
        assert!(player.confirm_selection(identity, &old, |_| {}));
        let error = player.finish_loadout(identity, &old, None, saved.clone(), Ok(())).await.unwrap_err();
        assert_eq!((error.code,error.status,error.character_id), (409,CommitStatus::CommittedNeedsReload,id));
        let selected = player.selected_character().unwrap();
        assert_eq!((selected.character.profession_id,selected.character.current_weapon_id), (12, Some(3001)));
        assert_eq!(selected.character.skill_slots, saved.slots);
        let lost = player.finish_loadout(identity, &selected, None, saved, Err(sqlx::Error::Protocol("commit reply lost".into()))).await.unwrap_err();
        assert_eq!((lost.code,lost.status,lost.character_id),(409,CommitStatus::Unknown,id));
        let read = player.handle_read_selected_character(protocol::game::ReadSelectedCharacterReq{character_id:id}).await;
        assert_eq!(read.code,0);
        assert_eq!(read.snapshot.unwrap().character.unwrap(),selected.character);
        assert_state(&player,&selected.character).await;

        // 相同职业不能给零行和残缺行补默认装配，另外两类请求也不能覆盖异常档。
        for keep in [2,0] {
            sqlx::query("DELETE FROM character_skill_slots WHERE character_id=$1 AND slot>$2").bind(id).bind(keep).execute(pool).await.unwrap();
            let retry = player.handle_profession_change(change(id,12)).await;
            let manual = player.handle_skill_slots_sync(SkillSlotsSyncReq { character_id:id, profession_id:12, slots:slots([100,0,300]) }).await;
            let weapon = player.handle_weapon_select(protocol::game::WeaponSelectReq { character_id:id, profession_id:12, current_weapon_id:Some(0) }).await;
            for (code,status) in [(retry.code,retry.commit_status),(manual.code,manual.commit_status),(weapon.code,weapon.commit_status)] {
                assert_eq!((code,status),(409,CommitStatus::Rejected as i32));
            }
            let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM character_skill_slots WHERE character_id=$1").bind(id).fetch_one(pool).await.unwrap();
            assert_eq!(count,i64::from(keep));
            let current:i32=sqlx::query_scalar("SELECT current_weapon_id FROM characters WHERE id=$1").bind(id).fetch_one(pool).await.unwrap();
            assert_eq!(current,3001);
        }
    }).await;
}
