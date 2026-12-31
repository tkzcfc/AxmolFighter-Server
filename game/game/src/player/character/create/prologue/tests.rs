use std::sync::Arc;
use std::time::Duration;

use backend_framework::{
    connection_identity::ConnectionIdentity, service_id::SERVICE_ID_GAME, session::BackendSession,
};
use protocol::game::{CreateCharacterReq, FinishPrologueReq, ReadSelectedCharacterReq};
use protocol::types::CharacterInfo;
use sqlx::PgPool;

use super::*;
use crate::account::SelectedCharacter;
use crate::game_shared::GameShared;

#[test]
fn creation_enrollment_requires_an_explicit_matching_typed_class() {
    let class = CharacterClassId(50);
    let preset_id = ProloguePresetId::new(73).unwrap();
    assert_eq!(CreationPolicy::Disabled.preset_for(class), None);
    let enabled = CreationPolicy::EnabledFor { class, preset_id };
    assert_eq!(enabled.preset_for(CharacterClassId(51)), None);
    assert_eq!(enabled.preset_for(class), Some(preset_id));
}

#[test]
fn only_absent_state_means_not_applicable() {
    assert_eq!(
        PrologueMark::from_stored_row(None, None).unwrap(),
        PrologueMark::NotApplicable
    );
    let preset_id = ProloguePresetId::new(73).unwrap();
    assert_eq!(
        PrologueMark::from_stored_row(Some("pending"), Some(preset_id.get())).unwrap(),
        PrologueMark::Pending { preset_id }
    );
    for invalid in [-1, 0] {
        assert_eq!(ProloguePresetId::new(invalid), None);
        assert!(PrologueMark::from_stored_row(Some("pending"), Some(invalid)).is_err());
    }
    assert!(PrologueMark::from_stored_row(Some("pending"), None).is_err());
    assert!(PrologueMark::from_stored_row(None, Some(preset_id.get())).is_err());
    assert!(PrologueMark::from_stored_row(Some("unknown"), Some(preset_id.get())).is_err());
    for terminal in [PrologueTerminal::Completed, PrologueTerminal::Skipped] {
        assert_eq!(
            PrologueMark::from_stored_row(Some(terminal.stored_state()), Some(preset_id.get()))
                .unwrap(),
            PrologueMark::Finished(terminal)
        );
    }
}

#[tokio::test]
#[ignore = "requires the verified disposable PostgreSQL test controller"]
async fn enrollment_and_terminal_receipts_are_transactional_and_owner_scoped() {
    crate::player::pg_test_support::with_schema(3, exercise_prologue).await;
}

async fn exercise_prologue(pool: PgPool) {
    let owner: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (account, password_hash) VALUES ('prologue_owner', 'test_hash') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let shared = GameShared::new(
        pool.clone(),
        Arc::new(crate::tables::tests::sixteen_slot_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let sid = 51;
    let (identity, identity_owner) = ConnectionIdentity::issue_owned(sid);
    let delegate = PlayerSessionDelegate::new(sid, shared.clone(), identity);
    delegate.bind_fixture_identity(identity_owner);
    *delegate.account_id.lock().unwrap() = Some(owner);
    shared.account.account_sessions.lock().unwrap().insert(owner, sid);

    let req = |name: &str| CreateCharacterReq {
        name: name.into(),
        class_id: 1,
        gender: 0,
        hair_id: 101004,
        clothes_id: 101002,
    };
    let preset_id = ProloguePresetId::new(73).unwrap();
    let later_preset_id = ProloguePresetId::new(91).unwrap();
    let policy = CreationPolicy::EnabledFor {
        class: CharacterClassId(1),
        preset_id,
    };
    // 强制在序章插入之后失败；父行与待体验状态必须同时回滚。
    sqlx::query("ALTER TABLE equipments ADD CONSTRAINT reject_last CHECK (slot <> 5)")
        .execute(&pool)
        .await
        .unwrap();
    let failed = delegate
        .create_character_with_policy(req("Rollback"), policy)
        .await;
    assert_eq!(failed.commit_status, CommitStatus::Rejected as i32);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM characters), (SELECT COUNT(*) FROM character_prologue)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
    sqlx::query("ALTER TABLE equipments DROP CONSTRAINT reject_last")
        .execute(&pool)
        .await
        .unwrap();

    let legacy = delegate
        .handle_create_character(req("Legacy"))
        .await
        .summary
        .unwrap()
        .character_id;
    let mut enrolled = Vec::new();
    for (name, preset_id) in [("Enrolled", preset_id), ("AlsoEnrolled", later_preset_id)] {
        let created = delegate
            .create_character_with_policy(
                req(name),
                CreationPolicy::EnabledFor {
                    class: CharacterClassId(1),
                    preset_id,
                },
            )
            .await;
        assert_eq!(created.commit_status, CommitStatus::Confirmed as i32);
        enrolled.push(created.summary.unwrap().character_id);
    }
    let (first, second) = (enrolled[0], enrolled[1]);
    let select = |character_id| {
        shared.account.seed_selection_for_test(
            owner,
            sid,
            SelectedCharacter::for_test(CharacterInfo {
                character_id,
                ..Default::default()
            }),
        );
        delegate.ready_selection().unwrap()
    };

    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        load_mark(&mut tx, owner, legacy).await.unwrap(),
        PrologueMark::NotApplicable
    );
    assert_eq!(
        load_mark(&mut tx, owner, first).await.unwrap(),
        PrologueMark::Pending { preset_id }
    );
    assert_eq!(
        load_mark(&mut tx, owner, second).await.unwrap(),
        PrologueMark::Pending {
            preset_id: later_preset_id
        }
    );
    assert!(matches!(
        load_mark(&mut tx, owner + 1, first).await,
        Err(sqlx::Error::RowNotFound)
    ));
    tx.rollback().await.unwrap();

    let (legacy_key, _) = select(legacy);
    assert!(matches!(
        delegate
            .finish_prologue_tx(legacy, Some(legacy_key), PrologueTerminal::Skipped)
            .await,
        Err(PrologueFinishError::NotApplicable)
    ));
    assert!(matches!(
        delegate
            .finish_prologue_tx(i64::MAX, None, PrologueTerminal::Skipped)
            .await,
        Err(PrologueFinishError::CharacterNotOwned)
    ));
    let (old, _) = select(first);
    // 在前一个父行锁释放前，选角可以切换。旧请求醒来后不得取得写入资格。
    let mut blocker = pool.begin().await.unwrap();
    assert!(character::lock_character(&mut blocker, owner, first).await.unwrap());
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let mut stale = std::pin::pin!(delegate.finish_prologue_tx(
        first,
        Some(old),
        PrologueTerminal::Skipped
    ));
    let wait_for_lock = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker_pid)
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = &mut stale => panic!("prologue write bypassed parent row lock: {result:?}"),
        wait = tokio::time::timeout(Duration::from_secs(5), wait_for_lock) => wait.unwrap(),
    }
    let (interim, interim_snapshot) = select(second);
    blocker.commit().await.unwrap();
    assert!(matches!(stale.await, Err(PrologueFinishError::SelectionChanged)));
    let (actual, snapshot) = delegate.ready_selection().unwrap();
    assert_eq!(actual, interim);
    assert!(Arc::ptr_eq(&snapshot, &interim_snapshot));

    let (current, original_snapshot) = select(first);
    assert_ne!(old, current);
    assert!(matches!(
        delegate
            .finish_prologue_tx(first, Some(old), PrologueTerminal::Skipped)
            .await,
        Err(PrologueFinishError::SelectionChanged)
    ));
    assert!(matches!(
        delegate
            .finish_prologue_tx(first, None, PrologueTerminal::Skipped)
            .await,
        Err(PrologueFinishError::SelectionChanged)
    ));

    let (complete, skip) = tokio::join!(
        delegate.finish_prologue_tx(first, Some(current), PrologueTerminal::Completed),
        delegate.finish_prologue_tx(first, Some(current), PrologueTerminal::Skipped),
    );
    let committed = complete.unwrap();
    assert_eq!(skip.unwrap(), committed);
    assert_eq!((committed.player_id, committed.character_id), (owner, first));
    assert_eq!(committed.commit_status, CommitStatus::Confirmed);
    assert!(Arc::ptr_eq(
        &delegate.ready_selection().unwrap().1,
        &original_snapshot
    ));

    let (next, next_snapshot) = select(second);
    for replay_key in [None, Some(current)] {
        assert_eq!(
            delegate
                .finish_prologue_tx(first, replay_key, PrologueTerminal::Completed)
                .await
                .unwrap(),
            committed
        );
    }
    let (actual, snapshot) = delegate.ready_selection().unwrap();
    assert_eq!(actual, next);
    assert!(Arc::ptr_eq(&snapshot, &next_snapshot));
    assert_eq!(
        delegate
            .finish_prologue_tx(second, Some(next), PrologueTerminal::Skipped)
            .await
            .unwrap()
            .terminal,
        PrologueTerminal::Skipped
    );
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        load_mark(&mut tx, owner, legacy).await.unwrap(),
        PrologueMark::NotApplicable
    );
    assert_eq!(
        load_mark(&mut tx, owner, first).await.unwrap(),
        PrologueMark::Finished(committed.terminal)
    );
    assert_eq!(
        load_mark(&mut tx, owner, second).await.unwrap(),
        PrologueMark::Finished(PrologueTerminal::Skipped)
    );
    let presets: Vec<i32> =
        sqlx::query_scalar("SELECT preset_id FROM character_prologue ORDER BY character_id")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert_eq!(presets, [preset_id.get(), later_preset_id.get()]);
    tx.rollback().await.unwrap();

    // 模拟提交已知、选角缓存尚未来得及更新后重发。只能确认数据库中第一次的原因。
    let mut selected = SelectedCharacter::for_test(CharacterInfo {
        character_id: first,
        ..Default::default()
    });
    selected.prologue = PrologueMark::Pending { preset_id };
    shared.account.seed_selection_for_test(owner, sid, selected);
    for reason in [PrologueTerminal::Completed, PrologueTerminal::Skipped] {
        let response = delegate
            .handle_finish_prologue(FinishPrologueReq {
                character_id: first,
                reason: reason.wire(),
            })
            .await;
        assert_eq!(response.code, 0);
        assert_eq!(response.terminal_reason, Some(committed.terminal.wire()));
    }
    let expected = PrologueMark::Finished(committed.terminal);
    assert_eq!(delegate.ready_selection().unwrap().1.prologue, expected);
    let reread = delegate
        .handle_read_selected_character(ReadSelectedCharacterReq { character_id: first })
        .await;
    assert_eq!(reread.snapshot.unwrap().prologue, Some(expected.into()));
}
