use super::*;
use crate::player::progress::tests::delegate;
use protocol::types::FashionChoice;

pub(super) fn config(position: i32, id: i32) -> FashionChoice {
    FashionChoice {
        position,
        config_id: Some(id),
        instance_id: None,
    }
}

pub(super) fn instance(position: i32, id: i64) -> FashionChoice {
    FashionChoice {
        position,
        config_id: None,
        instance_id: Some(id),
    }
}

pub(super) fn request(character_id: i64, choices: Vec<FashionChoice>) -> FashionWearReq {
    FashionWearReq {
        character_id,
        outfit: Some(FashionOutfit { choices }),
    }
}

pub(super) fn item(id: i64, config_id: i32, position: i32, worn: bool) -> FashionInfo {
    FashionInfo {
        id,
        config_id,
        position,
        worn,
    }
}

#[test]
fn first_wear_reuses_unique_instances_and_keeps_hidden_owned_items() {
    let tables = crate::tables::tests::sample_tables();
    let class = CharacterClassId(1);
    let resolve = |owned: &[FashionInfo], target| {
        let choices = parse_outfit(Some(FashionOutfit {
            choices: vec![target],
        }))
        .unwrap();
        resolve_outfit(&tables, class, owned, choices)
    };
    for choice in [
        config(1, 14),
        config(1, 15),
        config(1, 16),
        config(2, 17),
        config(1, 18),
        config(4, 11),
        config(4, 999),
        instance(2, 11),
    ] {
        assert!(resolve(&[], choice).is_err());
    }
    assert_eq!(
        resolve(&[], config(4, 13)).unwrap().create,
        [FirstWear {
            config_id: 13,
            position: 4
        }]
    );
    let a = item(i64::MAX, 14, 1, false);
    let b = item(1, 14, 1, true);
    for choice in [config(1, 14), instance(1, a.id)] {
        let plan = resolve(std::slice::from_ref(&a), choice).unwrap();
        assert_eq!(plan.wear, HashSet::from([InstanceId(a.id)]));
        assert!(plan.create.is_empty());
    }
    let both = [a, b];
    assert!(resolve(&both, config(1, 14)).is_err());
    assert!(resolve(&both, instance(4, 1)).is_err());
    assert_eq!(
        resolve(&both, instance(1, i64::MAX)).unwrap().wear,
        HashSet::from([InstanceId(i64::MAX)])
    );
}

#[tokio::test]
async fn preflight_rejects_missing_presence_conflicts_or_stale_identity_before_sql() {
    let p = delegate().await;
    let initial = p.selected_character().unwrap();
    let both = FashionChoice {
        position: 2,
        config_id: Some(11),
        instance_id: Some(1),
    };
    let cases = [
        (
            FashionWearReq {
                character_id: 11,
                outfit: None,
            },
            3,
        ),
        (request(11, vec![FashionChoice::default()]), 3),
        (request(11, vec![both]), 3),
        (request(11, vec![config(2, 0)]), 3),
        (request(11, vec![instance(2, 0)]), 3),
        (request(11, vec![instance(2, -1)]), 3),
        (request(11, vec![config(2, 11), instance(2, 90)]), 3),
        (request(11, vec![config(-1, 11)]), 3),
        (request(11, vec![config(11, 11)]), 3),
        (request(12, vec![]), 2),
    ];
    for (req, code) in cases {
        let response = p.handle_fashion_wear(req).await;
        assert_eq!(
            (response.code, response.commit_status()),
            (code, CommitStatus::Rejected)
        );
        assert_eq!(response.character_id, 0);
        assert!(response.wardrobe.is_none());
    }
    assert!(Arc::ptr_eq(&initial, &p.selected_character().unwrap()));
    assert_eq!(p.handle_fashion_wear(request(11, vec![])).await.code, -1);
}

#[tokio::test]
async fn transition_rejects_temporarily_and_retry_rechecks_battle_membership() {
    let p = delegate().await;
    let initial = p.selected_character().unwrap();
    let target = request(11, vec![config(2, 11)]);
    let transition = p.shared.account.try_begin_transition(&[42]).unwrap();
    let busy = p.handle_fashion_wear(target.clone()).await;
    assert_eq!(
        (busy.code, busy.commit_status()),
        (-1, CommitStatus::Rejected)
    );
    assert_eq!(busy.character_id, 0);
    assert!(busy.wardrobe.is_none());
    assert!(Arc::ptr_eq(&initial, &p.selected_character().unwrap()));

    p.shared.domain.battle.bind_battle_session(42, 5, 3);
    drop(transition);
    let retry = p.handle_fashion_wear(target).await;
    assert_eq!(
        (retry.code, retry.commit_status()),
        (405, CommitStatus::Rejected)
    );
    assert!(Arc::ptr_eq(&initial, &p.selected_character().unwrap()));
}

#[tokio::test]
async fn wardrobe_confirmation_requires_a_readable_snapshot_and_explicit_empty_collection() {
    let p = delegate().await;
    let (key, selected) = p.ready_selection().unwrap();
    let response = p
        .prepare_wardrobe_confirmation(key, &selected, vec![])
        .unwrap();
    assert_eq!(response.commit_status(), CommitStatus::Confirmed);
    assert_eq!(response.wardrobe, Some(Wardrobe::default()));
    let mut huge = (*selected).clone();
    huge.character.story_seen = vec![i64::MAX; 120_000];
    let failure = p
        .prepare_wardrobe_confirmation(key, &huge, vec![])
        .unwrap_err();
    assert_eq!(
        (failure.code, failure.commit_status()),
        (413, CommitStatus::Rejected)
    );
}

#[tokio::test]
async fn confirmed_wear_publishes_the_whole_wardrobe_and_notifies_town_once() {
    let p = delegate().await;
    let (key, selected) = p.ready_selection().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    p.shared.session.set_gateway_tx(tx);
    p.shared.domain.town.bind_town_session(42, 7);
    let fashions = vec![item(1, 11, 2, true), item(2, 14, 1, false)];
    let prepared = p
        .prepare_wardrobe_confirmation(key, &selected, fashions.clone())
        .unwrap();
    let response = p
        .finish_fashion_wear(key, &selected, prepared.clone(), Ok(()))
        .await;
    assert_eq!(response, prepared);
    assert_eq!(p.selected_character().unwrap().inventory.fashions, fashions);
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn failed_reconciliation_seals_only_original_selection_and_never_notifies_town() {
    let p = delegate().await;
    let (key, selected) = p.ready_selection().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    p.shared.session.set_gateway_tx(tx);
    p.shared.domain.town.bind_town_session(42, 7);
    let response = p
        .prepare_wardrobe_confirmation(key, &selected, vec![item(1, 11, 2, true)])
        .unwrap();
    let unknown = p
        .finish_fashion_wear(
            key,
            &selected,
            response.clone(),
            Err(sqlx::Error::Protocol("lost commit acknowledgement".into())),
        )
        .await;
    assert_eq!(unknown.commit_status(), CommitStatus::Unknown);
    assert_eq!(unknown.code, 409);
    assert_eq!(unknown.message, "fashion wear commit outcome unknown");
    assert_eq!(unknown.character_id, key.character_id);
    assert!(unknown.wardrobe.is_none());
    assert!(p.ready_selection().is_none());
    assert_eq!(p.shared.account.selection_ref_for_session(42), Some(key));
    assert_eq!(
        p.handle_fashion_wear(request(11, vec![]))
            .await
            .commit_status(),
        CommitStatus::Rejected
    );
    p.shared
        .account
        .seed_selection_for_test(100, 42, (*selected).clone());
    let current = p.selected_character().unwrap();
    let stale = p
        .finish_fashion_wear(key, &selected, response, Ok(()))
        .await;
    assert_eq!(stale.commit_status(), CommitStatus::CommittedNeedsReload);
    assert_eq!((stale.code, stale.character_id), (409, key.character_id));
    assert_eq!(stale.message, "fashion wear committed; reload character");
    assert!(stale.wardrobe.is_none());
    assert!(Arc::ptr_eq(&current, &p.selected_character().unwrap()));
    assert!(rx.try_recv().is_err());
}
