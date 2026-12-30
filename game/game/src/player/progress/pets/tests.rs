use super::*;
use crate::player::progress::tests::{delegate, delegate_with_tables};
use crate::tables::selection_tables;
use protocol::types::PetTarget;
use std::sync::Arc;

fn target(config_id: i32, level: Option<i32>, star: Option<i32>) -> PetTarget {
    PetTarget {
        config_id,
        level,
        star,
    }
}

fn request(targets: Vec<PetTarget>, target_active_pet_id: Option<i32>) -> PetSyncReq {
    PetSyncReq {
        character_id: 11,
        targets,
        target_active_pet_id,
    }
}

#[tokio::test]
async fn pet_request_checks_identity_shape_and_follower_only_scene_conflicts() {
    let p = delegate().await;
    let before = p.selected_character().unwrap();
    let one = target(10, Some(2), None);
    for req in [
        request(vec![], None),
        request(vec![target(10, None, None)], Some(0)),
        request(vec![one.clone(), target(10, None, Some(0))], None),
        request(vec![target(0, Some(1), None)], None),
        request(vec![target(99, None, Some(1))], Some(10)),
        request(vec![], Some(-1)),
        request(vec![], Some(99)),
    ] {
        let response = p.handle_pet_sync(req).await;
        assert_eq!(
            (
                response.code,
                response.commit_status(),
                response.character_id
            ),
            (3, CommitStatus::Rejected, 0)
        );
        assert!(response.pets.is_empty() && response.active_pet_id.is_none());
    }
    let guard = p.shared.account.try_begin_transition(&[42]).unwrap();
    assert_eq!(p.handle_pet_sync(request(vec![], Some(0))).await.code, 409);
    assert_eq!(
        p.handle_pet_sync(request(vec![one.clone()], None))
            .await
            .code,
        -1
    );
    drop(guard);
    p.shared.domain.battle.bind_battle_session(42, 5, 3);
    assert_eq!(
        p.handle_pet_sync(request(vec![one.clone()], Some(10)))
            .await
            .code,
        405
    );
    assert_eq!(p.handle_pet_sync(request(vec![one], None)).await.code, -1);
    assert!(Arc::ptr_eq(&before, &p.selected_character().unwrap()));
}

#[test]
fn pet_merge_respects_per_field_limits_partial_saves_unknown_rows_and_zero() {
    let tables = crate::tables::tests::sample_tables();
    let known = PetInfo {
        config_id: 10,
        level: 8,
        star: 3,
    };
    let unknown = PetInfo {
        config_id: 99,
        level: 101,
        star: 50,
    };
    let saved = vec![known.clone(), unknown.clone()];
    let merge = |mut req: PetSyncReq| {
        validate_request(&tables, &mut req)?;
        merge_targets(&tables, &req, saved.clone(), 99)
    };
    let change = merge(request(vec![target(10, Some(100), None)], None)).unwrap();
    assert_eq!(change.active, 99);
    assert_eq!(
        change.confirmed,
        [PetInfo {
            config_id: 10,
            level: 100,
            star: 3
        }]
    );
    assert_eq!(change.all[1], unknown);
    let change = merge(request(vec![target(10, None, Some(25))], Some(10))).unwrap();
    assert_eq!(
        change.confirmed,
        [PetInfo {
            config_id: 10,
            level: 8,
            star: 25
        }]
    );
    let unchanged = merge(request(vec![target(10, Some(8), None)], None)).unwrap();
    assert!(unchanged.changed.is_empty());
    assert_eq!(unchanged.confirmed, [known]);
    let cancelled = merge(request(vec![], Some(0))).unwrap();
    assert!(cancelled.confirmed.is_empty() && cancelled.changed.is_empty());
    assert_eq!(cancelled.active, 0);
    assert_eq!(cancelled.all, saved);
    for req in [
        request(vec![target(10, Some(0), None)], Some(10)),
        request(vec![target(10, Some(101), None)], None),
        request(vec![target(10, None, Some(-1))], None),
        request(vec![target(10, None, Some(26))], None),
        request(vec![target(20, Some(10), None)], None),
        request(vec![target(99, Some(10), None)], None),
        request(vec![], Some(20)),
        request(vec![], Some(99)),
    ] {
        assert!(matches!(merge(req), Err(WriteFailure { code: 3, .. })));
    }
}

#[tokio::test]
async fn ineligible_follower_rejects_the_entire_request_before_storage() {
    let p = delegate_with_tables(selection_tables()).await;
    let before = p.selected_character().unwrap();
    for req in [
        request(vec![], Some(30)),
        request(vec![target(10, Some(2), None)], Some(30)),
        request(vec![target(30, None, Some(2))], Some(30)),
    ] {
        let response = p.handle_pet_sync(req).await;
        assert_eq!(response.code, 3);
        assert_eq!(response.commit_status(), CommitStatus::Rejected);
        assert_eq!(response.character_id, 0);
        assert!(response.pets.is_empty() && response.active_pet_id.is_none());
        assert!(Arc::ptr_eq(&before, &p.selected_character().unwrap()));
    }
}

#[test]
fn growth_only_and_unknown_active_survive_omission_but_not_reselection() {
    let tables = selection_tables();
    let mut saved = tables.initial_pets();
    saved.push(PetInfo {
        config_id: 99,
        level: 120,
        star: 44,
    });
    let merge = |previous, mut req: PetSyncReq| {
        validate_request(&tables, &mut req)?;
        merge_targets(&tables, &req, saved.clone(), previous)
    };
    for previous in [30, 99] {
        let growth = target(30, Some(7), Some(2));
        let change = merge(previous, request(vec![growth.clone()], None)).unwrap();
        assert_eq!(change.active, previous);
        let expected = PetInfo {
            config_id: 30,
            level: 7,
            star: 2,
        };
        assert_eq!(change.confirmed, [expected.clone()]);
        assert_eq!(change.changed, [expected.clone()]);
        let mut after = saved.clone();
        *after.iter_mut().find(|p| p.config_id == 30).unwrap() = expected;
        assert_eq!(change.all, after);

        for active in [0, 10] {
            let change = merge(previous, request(vec![], Some(active))).unwrap();
            assert_eq!(change.active, active);
            assert!(change.changed.is_empty() && change.confirmed.is_empty());
            assert_eq!(change.all, saved);
        }
        for req in [
            request(vec![target(30, Some(8), None)], None),
            request(vec![target(30, None, Some(3))], Some(0)),
            request(vec![target(99, Some(1), None)], None),
            request(vec![growth.clone()], Some(previous)),
        ] {
            assert!(matches!(
                merge(previous, req),
                Err(WriteFailure { code: 3, .. })
            ));
        }
    }
}

#[test]
fn locked_pet_merge_rechecks_eligibility_ownership_and_limits_before_writes() {
    let tables = selection_tables();
    let saved = tables.initial_pets();
    // 直接调用锁内合并，保证不依赖外层预检；即使养成部分合法也不产生可写结果。
    let mixed = |id| request(vec![target(10, Some(2), None)], Some(id));
    for id in [30, 99, -1] {
        assert!(matches!(
            merge_targets(&tables, &mixed(id), saved.clone(), 10),
            Err(WriteFailure {
                code: 3,
                status: CommitStatus::Rejected,
                ..
            })
        ));
    }
    let mut unowned = saved.clone();
    unowned.retain(|pet| pet.config_id != 20);
    let mut invalid = saved.clone();
    invalid.iter_mut().find(|p| p.config_id == 20).unwrap().star = 26;
    for rows in [unowned, invalid] {
        assert!(matches!(
            merge_targets(&tables, &mixed(20), rows, 10),
            Err(WriteFailure { code: 3, .. })
        ));
    }
    let change = merge_targets(&tables, &mixed(20), saved.clone(), 30).unwrap();
    assert_eq!(change.active, 20);
    assert_eq!(change.changed.len(), 1);
    assert_eq!(change.changed[0].level, 2);
    let omitted = request(vec![target(10, Some(2), None)], None);
    assert!(matches!(
        merge_targets(&tables, &omitted, saved, 99),
        Err(WriteFailure { code: -1, .. })
    ));
}
