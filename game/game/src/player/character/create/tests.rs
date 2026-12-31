use super::*;
use crate::game_shared::{GameShared, SnapshotLoad};
use backend_framework::{
    connection_identity::ConnectionIdentity, service_id::SERVICE_ID_GAME, session::BackendSession,
};
use protocol::game::{ReadSelectedCharacterReq, SelectCharacterReq};
use protocol::types::{CharacterSnapshot, SelectionResult};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
#[ignore = "requires the verified disposable PostgreSQL test controller"]
async fn creation_and_snapshot_are_atomic_and_ordered() {
    crate::player::pg_test_support::with_schema(3, verify_creation_and_readback).await;
}

async fn verify_creation_and_readback(pool: sqlx::PgPool) {
    let player_id: i64 = sqlx::query_scalar(
            "INSERT INTO accounts (account, password_hash) VALUES ('snapshot', 'test_hash') RETURNING id",
        ).fetch_one(&pool).await.unwrap();
    let shared = GameShared::new(
        pool.clone(),
        Arc::new(crate::tables::tests::sixteen_slot_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let sid = 11;
    let (identity, owner) = ConnectionIdentity::issue_owned(sid);
    let player = PlayerSessionDelegate::new(sid, shared.clone(), identity);
    player.bind_fixture_identity(owner);
    *player.account_id.lock().unwrap() = Some(player_id);
    shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(player_id, sid);
    let create = || {
        player.handle_create_character(CreateCharacterReq {
            name: "SnapshotTest".to_owned(),
            class_id: 1,
            hair_id: 101004,
            clothes_id: 101002,
            gender: 0,
        })
    };

    // 装备写入失败发生在技能和宠物插入之后，应连同父行全部回滚。
    sqlx::query("ALTER TABLE equipments ADD CONSTRAINT reject_last CHECK (slot <> 5)")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(create().await.commit_status, CommitStatus::Rejected as i32);
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM characters), (SELECT COUNT(*) FROM character_skill_slots), \
             (SELECT COUNT(*) FROM character_pets), (SELECT COUNT(*) FROM equipments)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0, 0));
    sqlx::query("ALTER TABLE equipments DROP CONSTRAINT reject_last")
        .execute(&pool)
        .await
        .unwrap();
    let created = create().await;
    assert_eq!(created.commit_status, CommitStatus::Confirmed as i32);
    let id = created.summary.unwrap().character_id;
    let load = |mode| shared.load_character_snapshot(player_id, id, mode);
    assert!(shared.owns_character(player_id, id).await.unwrap());
    assert!(!shared.owns_character(player_id + 1, id).await.unwrap());
    for mode in [SnapshotLoad::Select, SnapshotLoad::ReadOnly] {
        assert!(
            shared
                .load_character_snapshot(player_id + 1, id, mode)
                .await
                .unwrap()
                .is_none()
        );
    }
    let initial = load(SnapshotLoad::Select).await.unwrap().unwrap();
    assert_eq!(initial.prologue, Some(prologue::PrologueMark::NotApplicable.into()));
    let character = initial.character.unwrap();
    assert_eq!(
        character.skill_slots,
        shared.tables.default_hotbar_full(ProfessionId(1)).unwrap()
    );
    assert_eq!(character.skill_slots.len(), 16);
    assert_eq!(character.pets, shared.tables.initial_pets());
    assert_eq!(character.active_pet_id, Some(0));
    let equipment = initial.inventory.unwrap().equipments;
    assert_eq!(equipment.len(), 6);
    assert!(equipment.iter().all(|e| e.id > 0 && e.config_id == 0));
    assert!(equipment.iter().map(|e| e.slot).eq(0..6));

    // 先写事务仅锁角色父行，读事务必须在这里等它结束，之后才能读取关联表。
    let mut writer = pool.begin().await.unwrap();
    let writer_pid = prepare_pending_write(&mut writer, player_id, id).await;
    let mut reader = std::pin::pin!(load(SnapshotLoad::ReadOnly));
    let blocked = async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))")
                    .bind(writer_pid).fetch_one(&pool).await.unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = &mut reader => panic!("snapshot bypassed pending writer: {result:?}"),
        wait = tokio::time::timeout(Duration::from_secs(5), blocked) => wait.unwrap(),
    }
    writer.commit().await.unwrap();
    let snapshot = reader.await.unwrap().unwrap();
    assert_eq!(snapshot, load(SnapshotLoad::Select).await.unwrap().unwrap());
    verify_equipment_readback(&pool, &player, id, &snapshot).await;
    let character = snapshot.character.unwrap();
    assert_eq!(character.active_pet_id, Some(10));
    assert_eq!(character.pets.len(), 1);
    assert_eq!((character.pets[0].level, character.pets[0].star), (7, 3));
    assert_eq!(character.skill_slots, shared.tables.complete_hotbar(&[]));
    let inventory = snapshot.inventory.unwrap();
    assert_eq!(inventory.items[0].count, 3);
    assert_eq!(inventory.fashions.len(), 2);
    assert_ne!(inventory.fashions[0].id, inventory.fashions[1].id);
    let (slots, bag) = inventory.equipments.split_at(6);
    assert_eq!(slots, equipment);
    assert_eq!(bag.len(), 2);
    assert_ne!(bag[0].id, bag[1].id);
    assert!(bag.iter().all(|e| e.config_id == 9 && e.slot == -1));
    assert_eq!(bag[0].enchant_props[0].value, -5);

    sqlx::query("UPDATE equipments SET enchant_props_json='[{}]' WHERE owner_character_id=$1 AND config_id=9")
            .bind(id).execute(&pool).await.unwrap();
    assert!(load(SnapshotLoad::ReadOnly).await.is_err());
    sqlx::query(
        "UPDATE equipments SET enchant_props_json='[]' WHERE owner_character_id=$1 AND config_id=9",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    // 所有业务表禁止写入。包括 updated_at 在内，重读和选角都不能动这些数据。
    sqlx::query("CREATE FUNCTION reject_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'unexpected write'; END; $$")
            .execute(&pool).await.unwrap();
    for table in [
        "characters",
        "character_skill_slots",
        "character_pets",
        "character_fashions",
        "inventory_items",
        "equipments",
        "character_story_seen",
        "character_prologue",
    ] {
        sqlx::query(&format!("CREATE TRIGGER deny_writes BEFORE INSERT OR UPDATE OR DELETE ON {table} FOR EACH STATEMENT EXECUTE FUNCTION reject_write()"))
                .execute(&pool).await.unwrap();
    }
    for mode in [SnapshotLoad::ReadOnly, SnapshotLoad::Select] {
        assert!(load(mode).await.unwrap().is_some());
    }
    sqlx::query("DROP TRIGGER deny_writes ON character_skill_slots")
        .execute(&pool)
        .await
        .unwrap();
    for remaining in [15_i32, 0] {
        sqlx::query("DELETE FROM character_skill_slots WHERE character_id=$1 AND slot>$2")
            .bind(id)
            .bind(remaining)
            .execute(&pool)
            .await
            .unwrap();
        for mode in [SnapshotLoad::ReadOnly, SnapshotLoad::Select] {
            assert!(load(mode).await.is_err());
        }
        let actual: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM character_skill_slots WHERE character_id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(actual, i64::from(remaining));
    }
}

async fn verify_equipment_readback(
    pool: &sqlx::PgPool,
    player: &PlayerSessionDelegate,
    id: i64,
    expected: &CharacterSnapshot,
) {
    let select = || player.handle_select_character(SelectCharacterReq { character_id: id });
    let read =
        || player.handle_read_selected_character(ReadSelectedCharacterReq { character_id: id });
    assert_eq!(select().await.snapshot.as_ref(), Some(expected));
    let (identity, confirmed) = player.ready_selection().unwrap();
    let slot_id = confirmed.inventory.equipments[5].id;
    let set_slot = |slot: i32, in_bag: bool| {
        sqlx::query(
            "UPDATE equipments SET slot=$1, in_bag=$2 WHERE id=$3 AND owner_character_id=$4",
        )
        .bind(slot)
        .bind(in_bag)
        .bind(slot_id)
        .bind(id)
        .execute(pool)
    };
    // 第六个空位与首位冲突、越界或同时标记在包中，选角和重读都不得发布损坏的背包。
    for (slot, in_bag) in [(0, false), (-2, false), (6, false), (5, true)] {
        assert_eq!(set_slot(slot, in_bag).await.unwrap().rows_affected(), 1);
        let rejected = select().await;
        assert_eq!(rejected.result, SelectionResult::Rejected as i32);
        assert_eq!(rejected.code, -1);
        assert!(rejected.snapshot.is_none());
        let invalid = read().await;
        assert_eq!(invalid.code, -1);
        assert!(invalid.snapshot.is_none());
        let (current, cached) = player.ready_selection().unwrap();
        assert_eq!(current, identity);
        assert!(Arc::ptr_eq(&cached, &confirmed));
    }
    set_slot(5, false).await.unwrap();
    assert_eq!(read().await.snapshot.as_ref(), Some(expected));
}

async fn prepare_pending_write(
    writer: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    player_id: i64,
    id: i64,
) -> i32 {
    assert!(
        crate::repository::character::lock_character(writer, player_id, id)
            .await
            .unwrap()
    );
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **writer)
        .await
        .unwrap();
    sqlx::query("UPDATE characters SET active_pet_id=10 WHERE id=$1")
        .bind(id)
        .execute(&mut **writer)
        .await
        .unwrap();
    sqlx::query("DELETE FROM character_pets WHERE character_id=$1 AND config_id=20")
        .bind(id)
        .execute(&mut **writer)
        .await
        .unwrap();
    sqlx::query("UPDATE character_pets SET level=7, star=3 WHERE character_id=$1 AND config_id=10")
        .bind(id)
        .execute(&mut **writer)
        .await
        .unwrap();
    sqlx::query("UPDATE character_skill_slots SET leaf_id=0 WHERE character_id=$1")
        .bind(id)
        .execute(&mut **writer)
        .await
        .unwrap();
    sqlx::query("INSERT INTO inventory_items (character_id, config_id, count) VALUES ($1, 8, 3)")
        .bind(id)
        .execute(&mut **writer)
        .await
        .unwrap();
    sqlx::query("INSERT INTO character_fashions (character_id, config_id, position, worn) VALUES ($1,11,2,true),($1,11,2,false)").bind(id).execute(&mut **writer).await.unwrap();
    sqlx::query(r#"INSERT INTO equipments (owner_character_id, config_id, enchant_props_json) VALUES ($1, 9, '[{"attr_id":2,"value":-5}]')"#)
            .bind(id).execute(&mut **writer).await.unwrap();
    // 上一条使用表默认 (-1, false)，这条显式标为背包。两件同款装备均应保留。
    sqlx::query(
        "INSERT INTO equipments (owner_character_id, config_id, in_bag) VALUES ($1, 9, true)",
    )
    .bind(id)
    .execute(&mut **writer)
    .await
    .unwrap();
    writer_pid
}
