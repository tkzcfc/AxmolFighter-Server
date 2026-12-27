use super::*;
use crate::player::progress::tests::delegate;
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
