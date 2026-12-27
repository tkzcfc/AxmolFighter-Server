//! PostgreSQL wardrobe tests use the controller-attested account fixture and cleanup ledger.
use backend_framework::session_delegate::SessionDelegate;
use protocol::game::ReadSelectedCharacterReq;
use protocol::message_map::MessageType;
use protocol::types::FashionChoice;

use super::tests::{config, instance, item, request};
use super::*;
use crate::player::account_pg_tests::{Fixture, blocked};

async fn dispatch(player: &PlayerSessionDelegate, req: FashionWearReq) -> FashionWearResp {
    let reply = player
        .on_client_request(MessageType::GameFashionWearReq(req))
        .await
        .unwrap();
    let MessageType::GameFashionWearResp(response) = reply else {
        panic!("wrong fashion response")
    };
    response
}

async fn wear(player: &PlayerSessionDelegate, choices: Vec<FashionChoice>) -> Vec<FashionInfo> {
    let (identity, previous) = player.ready_selection().unwrap();
    let response = dispatch(player, request(identity.character_id, choices)).await;
    assert_eq!(
        (
            response.code,
            response.commit_status(),
            response.character_id
        ),
        (0, CommitStatus::Confirmed, identity.character_id)
    );
    let confirmed = response.wardrobe.unwrap().fashions;
    let (current, cache) = player.ready_selection().unwrap();
    assert_eq!(current, identity);
    let mut expected = (*previous).clone();
    expected.inventory.fashions.clone_from(&confirmed);
    assert_eq!(*cache, expected);
    let read = player
        .on_client_request(MessageType::GameReadSelectedCharacterReq(
            ReadSelectedCharacterReq {
                character_id: identity.character_id,
            },
        ))
        .await
        .unwrap();
    let MessageType::GameReadSelectedCharacterResp(read) = read else {
        panic!("wrong read response")
    };
    assert_eq!(read.code, 0);
    let snapshot = read.snapshot.unwrap();
    assert_eq!(snapshot.player_id, identity.player_id);
    assert_eq!(snapshot.inventory.unwrap(), cache.inventory);
    assert!(Arc::ptr_eq(&cache, &player.selected_character().unwrap()));
    confirmed
}

async fn revisions(f: &Fixture) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT id, xmin::text || ':' || ctid::text FROM character_fashions ORDER BY id")
        .fetch_all(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn wardrobe_postgres_preserves_instances_and_rejects_ambiguous_or_unowned() {
    let f = Fixture::new().await;
    let p = f.player(42, f.shared()).await;
    assert!(wear(&p, vec![]).await.is_empty());
    let choices = vec![config(2, 11), config(4, 13)];
    let transition = p.shared.account.try_begin_transition(&[42]).unwrap();
    let busy = dispatch(&p, request(f.character, choices.clone())).await;
    assert_eq!(
        (busy.code, busy.commit_status()),
        (-1, CommitStatus::Rejected)
    );
    assert!(revisions(&f).await.is_empty());
    drop(transition);
    let first = wear(&p, choices).await;
    let (a, hair) = (first[0].id, first[1].id);
    assert!(a > 0 && hair > a);
    assert_eq!(first, [item(a, 11, 2, true), item(hair, 13, 4, true)]);
    let before = revisions(&f).await;
    let second = wear(&p, vec![config(2, 12), instance(4, hair)]).await;
    let b = second[2].id;
    assert!(b > hair);
    assert_eq!(
        second,
        [
            item(a, 11, 2, false),
            item(hair, 13, 4, true),
            item(b, 12, 2, true)
        ]
    );
    assert_eq!(
        revisions(&f).await[1],
        before[1],
        "unchanged hair was rewritten"
    );
    let all_off = wear(&p, vec![]).await;
    assert_eq!(
        all_off,
        [
            item(a, 11, 2, false),
            item(hair, 13, 4, false),
            item(b, 12, 2, false)
        ]
    );
    let restored = wear(&p, vec![config(2, 11)]).await;
    assert_eq!(
        restored,
        [
            item(a, 11, 2, true),
            item(hair, 13, 4, false),
            item(b, 12, 2, false)
        ]
    );
    let unchanged = revisions(&f).await;
    assert_eq!(wear(&p, vec![instance(2, a)]).await, restored);
    assert_eq!(revisions(&f).await, unchanged);

    let duplicate:i64 = sqlx::query_scalar("INSERT INTO character_fashions (character_id, config_id, position, worn) VALUES ($1, 11, 2, FALSE) RETURNING id").bind(f.character).fetch_one(&f.pool).await.unwrap();
    let foreign_character:i64 = sqlx::query_scalar("INSERT INTO characters (player_id, name, class_id, profession_id) VALUES ($1, 'OtherWardrobe', 1, 1) RETURNING id").bind(f.account).fetch_one(&f.pool).await.unwrap();
    let foreign:i64 = sqlx::query_scalar("INSERT INTO character_fashions (character_id, config_id, position, worn) VALUES ($1, 11, 2, TRUE) RETURNING id").bind(foreign_character).fetch_one(&f.pool).await.unwrap();
    let p = f.player(43, f.shared()).await;
    let before = p.selected_character().unwrap();
    let versions = revisions(&f).await;
    for (req, code) in [
        (request(f.character, vec![config(4, 13), config(2, 11)]), 3),
        (request(f.character, vec![instance(2, foreign)]), 3),
        (request(f.character, vec![instance(4, a)]), 3),
        (request(f.character, vec![config(2, 12), config(1, 14)]), 3),
        (request(f.character, vec![config(1, 18)]), 3),
        (request(foreign_character, vec![]), 2),
    ] {
        let response = dispatch(&p, req).await;
        assert_eq!(
            (response.code, response.commit_status()),
            (code, CommitStatus::Rejected)
        );
        assert!(response.wardrobe.is_none());
        assert!(Arc::ptr_eq(&before, &p.selected_character().unwrap()));
    }
    assert_eq!(revisions(&f).await, versions);
    let exact = wear(&p, vec![instance(2, duplicate)]).await;
    assert_eq!(
        exact,
        [
            item(a, 11, 2, false),
            item(hair, 13, 4, false),
            item(b, 12, 2, false),
            item(duplicate, 11, 2, true)
        ]
    );
    let fresh = f.player(44, f.shared()).await;
    assert_eq!(
        fresh.selected_character().unwrap().inventory.fashions,
        exact
    );
    // 另一个可用角色类型仍与原选角冲突，不能把原方案当作临时占用重试。
    let selected = fresh.selected_character().unwrap();
    let versions = revisions(&f).await;
    assert!(fresh.shared.tables.creation_enabled(CharacterClassId(2)));
    sqlx::query("UPDATE characters SET class_id=2, profession_id=2 WHERE id=$1")
        .bind(f.character)
        .execute(&f.pool)
        .await
        .unwrap();
    let stale = dispatch(&fresh, request(f.character, vec![])).await;
    assert_eq!(
        (stale.code, stale.commit_status()),
        (409, CommitStatus::Rejected)
    );
    assert_eq!(stale.character_id, 0);
    assert!(stale.wardrobe.is_none());
    assert!(Arc::ptr_eq(&selected, &fresh.selected_character().unwrap()));
    assert_eq!(revisions(&f).await, versions);

    let other_account:i64 = sqlx::query_scalar("INSERT INTO accounts (account, password_hash) VALUES ('wardrobe_other', 'fixture_hash') RETURNING id").fetch_one(&f.pool).await.unwrap();
    sqlx::query("UPDATE characters SET player_id=$1 WHERE id=$2")
        .bind(other_account)
        .bind(f.character)
        .execute(&f.pool)
        .await
        .unwrap();
    let versions = revisions(&f).await;
    let unowned = dispatch(&fresh, request(f.character, vec![])).await;
    assert_eq!(
        (unowned.code, unowned.commit_status()),
        (2, CommitStatus::Rejected)
    );
    assert_eq!(revisions(&f).await, versions);
    f.clean().await;
}

#[tokio::test]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn wardrobe_postgres_rollback_and_post_commit_reconciliation() {
    let f = Fixture::new().await;
    let p = f.player(42, f.shared()).await;
    let initial = wear(&p, vec![config(2, 11)]).await;
    let before = revisions(&f).await;
    p.shared.domain.town.bind_town_session(42, 7);
    let (tx, mut town) = tokio::sync::mpsc::unbounded_channel();
    p.shared.session.set_gateway_tx(tx);
    // INSERT 失败前已解除旧实例的穿戴，整个方案必须一起回滚。
    sqlx::query(
        "ALTER TABLE character_fashions ADD CONSTRAINT deny_test_outfit CHECK (config_id <> 12)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let target = request(f.character, vec![config(2, 12)]);
    let failed = dispatch(&p, target.clone()).await;
    assert_eq!(failed.commit_status(), CommitStatus::Rejected);
    assert!(failed.wardrobe.is_none());
    assert_eq!(revisions(&f).await, before);
    assert_eq!(p.selected_character().unwrap().inventory.fashions, initial);
    assert!(town.try_recv().is_err());
    sqlx::query("ALTER TABLE character_fashions DROP CONSTRAINT deny_test_outfit")
        .execute(&f.pool)
        .await
        .unwrap();

    // 实际 SQL 等待父行时替换同一选角的缓存版本，COMMIT 成功后只能从主库恢复。
    let mut tx = f.pool.begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM characters WHERE id=$1 FOR UPDATE")
            .bind(f.character)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let writer = p.clone();
    let write = tokio::spawn(async move { dispatch(&writer, target).await });
    blocked(&f, pid, 1).await;
    let (key, original) = p.ready_selection().unwrap();
    assert!(p.confirm_selection(key, &original, |_| {}));
    tx.commit().await.unwrap();
    let committed = write.await.unwrap();
    assert_eq!(
        (committed.commit_status(), committed.character_id),
        (CommitStatus::CommittedNeedsReload, f.character)
    );
    assert!(committed.wardrobe.is_none());
    let (key, selected) = p.ready_selection().unwrap();
    let changed = &selected.inventory.fashions;
    assert_eq!(changed.len(), 2);
    assert_eq!(changed[0], item(initial[0].id, 11, 2, false));
    assert_eq!(changed[1], item(changed[1].id, 12, 2, true));
    assert!(town.try_recv().is_ok());
    assert!(town.try_recv().is_err());

    // 模拟 COMMIT 应答丢失。第二条真实连接必须在原事务的父行锁后重读。
    let permit = p.shared.account.account_gate.acquire(f.account).await;
    let mut tx = f.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let prepared = p
        .prepare_fashion_wear(&mut tx, key, &selected, vec![])
        .await
        .unwrap();
    let reader = p.clone();
    let reconcile = tokio::spawn(async move {
        let _permit = permit;
        reader
            .finish_fashion_wear(
                key,
                &selected,
                prepared,
                Err(sqlx::Error::Protocol("lost commit acknowledgement".into())),
            )
            .await
    });
    blocked(&f, pid, 1).await;
    assert!(p.ready_selection().is_none());
    assert!(!reconcile.is_finished());
    tx.commit().await.unwrap();
    let unknown = reconcile.await.unwrap();
    assert_eq!(
        (unknown.commit_status(), unknown.character_id),
        (CommitStatus::Unknown, f.character)
    );
    assert!(unknown.wardrobe.is_none());
    let restored = p.selected_character().unwrap();
    assert_eq!(restored.inventory.fashions.len(), 2);
    assert!(restored.inventory.fashions.iter().all(|item| !item.worn));
    assert!(town.try_recv().is_ok());
    assert!(town.try_recv().is_err());
    assert_eq!(
        f.player(43, f.shared())
            .await
            .selected_character()
            .unwrap()
            .inventory,
        restored.inventory
    );
    check_grouped_progress_rollback(&f).await;
    f.clean().await;
}

async fn check_grouped_progress_rollback(f: &Fixture) {
    use crate::domain::party::{PartyMember, PartyPresence};
    use crate::player::character::tests::full_party_snapshot;
    use protocol::game::{PetSyncReq, SelectCharacterReq, StoryCompleteReq};
    use protocol::types::PetTarget;

    sqlx::query(
        "INSERT INTO character_pets (character_id,config_id,level,star) VALUES ($1,10,1,0)",
    )
    .bind(f.character)
    .execute(&f.pool)
    .await
    .unwrap();
    let p = f.player(44, f.shared()).await;
    let original = p.selected_character().unwrap();
    let c = &original.character;
    p.shared.domain.town.bind_town_session(44, 7);
    p.shared
        .create_party(
            "Party".into(),
            PartyMember {
                player_id: f.account,
                character_id: f.character,
                name: c.name.clone(),
                class_id: c.class_id,
                profession_id: c.profession_id,
                level: c.level,
                online: true,
            },
            &PartyPresence {
                participants: vec![(f.account, 44)],
                town_instance_id: 7,
            },
        )
        .unwrap();
    let response = p
        .handle_select_character(SelectCharacterReq {
            character_id: f.character,
        })
        .await;
    let snapshot = full_party_snapshot(response);
    let (key, _) = p.ready_selection().unwrap();
    let full = p.finish_select_character(f.account, f.character, Some(key), snapshot, None);
    assert_eq!(full.code, 0);
    let (key, selected) = p.ready_selection().unwrap();
    let party = p.shared.domain.party.party_for_player(f.account);
    let before = revisions(f).await;
    let (tx, mut town) = tokio::sync::mpsc::unbounded_channel();
    p.shared.session.set_gateway_tx(tx);

    // 衣橱和剧情已执行 INSERT，宠物在 UPDATE 前校验。三者都不能留下确认或通知。
    let outfit = dispatch(&p, request(f.character, vec![config(4, 13)])).await;
    let story = p
        .handle_story_complete(StoryCompleteReq {
            character_id: f.character,
            story_id: 10_001_010_101,
        })
        .await;
    let pet = p
        .handle_pet_sync(PetSyncReq {
            character_id: f.character,
            targets: vec![PetTarget {
                config_id: 10,
                level: None,
                star: Some(1),
            }],
            target_active_pet_id: None,
        })
        .await;
    for rejection in [
        (outfit.code, outfit.commit_status(), outfit.character_id),
        (story.code, story.commit_status(), story.character_id),
        (pet.code, pet.commit_status(), pet.character_id),
    ] {
        assert_eq!(rejection, (413, CommitStatus::Rejected, 0));
    }
    assert!(outfit.wardrobe.is_none() && pet.pets.is_empty());
    assert!(town.try_recv().is_err());
    assert_eq!(p.shared.domain.party.party_for_player(f.account), party);
    let (current, confirmed) = p.ready_selection().unwrap();
    assert_eq!(current, key);
    assert!(Arc::ptr_eq(&selected, &confirmed));
    assert_eq!(revisions(f).await, before);
    let fresh = f.player(45, f.shared()).await;
    assert_eq!(fresh.selected_character().unwrap(), original);
}
