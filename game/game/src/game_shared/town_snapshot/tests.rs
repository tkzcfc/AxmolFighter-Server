use super::*;
use protocol::types::TownPlayerInfo;

fn present() -> TownScenePlayersResp {
    TownScenePlayersResp {
        scene: Some(SceneInfo::default()),
        player_ids: vec![10, 20],
        enter_ids: vec![3, 9],
        accepted_enter_ids: vec![3, 5],
        players: [10, 20]
            .into_iter()
            .map(|player_id| TownPlayerInfo {
                player_id,
                movement: Some(TownMovement {
                    state: player_id.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn dungeon(snapshot: &TownScenePlayersResp) -> Option<DungeonScene<'_>> {
    DungeonScene::parse(snapshot, std::iter::once(20))
}

#[test]
fn standing_evidence_is_for_the_accepted_requester_not_the_attempt_high_water() {
    let mut s = present();
    let map_id = 41;
    s.scene = Some(SceneInfo {
        r#type: SceneEnterType::Map as i32,
        map_id,
        owner_uid: 0,
    });
    s.players[1].motion_seq = 7;
    s.players[1].movement = Some(TownMovement {
        pos: Some(Default::default()),
        vel: Some(Default::default()),
        ..Default::default()
    });
    let accepted = NonZeroU64::new(5).unwrap();
    let check = |s: &TownScenePlayersResp| standing_scene_id(s, 20, accepted, map_id);
    s.scene_id = Some(301);
    assert_eq!(check(&s), None);
    s.standing_enter_id = Some(9);
    assert_eq!(check(&s), None);
    s.standing_enter_id = Some(5);
    assert_eq!(check(&s), NonZeroU64::new(301));
    assert_eq!(standing_scene_id(&s, 20, accepted, 42), None);
    assert_eq!(standing_scene_id(&s, 10, accepted, map_id), None);
    s.scene_id = Some(0);
    assert_eq!(check(&s), None);
    s.scene_id = None;
    assert_eq!(check(&s), None);
}

#[test]
fn exact_absence_retains_any_single_attempt_and_never_implies_a_scene() {
    for latest in [0, 9, u64::MAX] {
        let mut s = TownScenePlayersResp {
            player_ids: vec![20],
            enter_ids: vec![latest],
            accepted_enter_ids: vec![0],
            ..Default::default()
        };
        assert!(is_absent(&s, 20));
        s.scene_id = Some(7);
        assert!(!is_absent(&s, 20));
        s.scene_id = None;
        s.standing_enter_id = Some(1);
        assert!(!is_absent(&s, 20));
        s.standing_enter_id = None;
        assert_eq!(accepted_town_scene(&s, 20), Ok(None));
        assert_eq!(unique_entry(&s, 20).unwrap().latest, latest);
        assert!(dungeon(&s).is_none());
        assert!(!is_absent(&s, 10));
        s.players.push(TownPlayerInfo::default());
        assert!(!is_absent(&s, 20));
        assert_eq!(accepted_town_scene(&s, 20), Err(()));
        s.players.clear();
        s.accepted_enter_ids[0] = 1;
        assert!(!is_absent(&s, 20));
        assert_eq!(accepted_town_scene(&s, 20), Err(()));
        s.accepted_enter_ids[0] = 0;
        s.code = 404;
        assert!(!is_absent(&s, 20));
        assert_eq!(accepted_town_scene(&s, 20), Err(()));
    }
}

#[test]
fn entry_columns_must_align_even_when_the_first_row_matches() {
    for column in 0..4 {
        let mut s = present();
        match column {
            0 => s.player_ids.truncate(1),
            1 => s.enter_ids.truncate(1),
            2 => s.accepted_enter_ids.truncate(1),
            _ => s.code = 403,
        }
        assert!(unique_entry(&s, 10).is_none());
        assert_eq!(accepted_town_scene(&s, 10), Err(()));
        assert!(dungeon(&s).is_none());
    }
}

#[test]
fn only_scene_reconciliation_requires_the_entire_player_column_in_order() {
    let mut s = present();
    assert_eq!(accepted_town_scene(&s, 20), Ok(s.scene.as_ref()));
    s.players.swap(0, 1);
    assert_eq!(accepted_town_scene(&s, 20), Err(()));
    s.players.truncate(1);
    assert_eq!(accepted_town_scene(&s, 20), Err(()));
    let town = dungeon(&s).unwrap();
    assert_eq!(town.movement(20).unwrap().state, "20");
    assert_eq!(town.latest(20), Some(9));
    s.players.clear();
    let ids = unique_entry(&s, 20).unwrap();
    assert_eq!((ids.latest, ids.accepted), (9, 5));
    assert!(dungeon(&s).is_none());
}

#[test]
fn only_dungeon_preflight_checks_unrelated_entries() {
    for accepted in [0, 4] {
        let mut s = present();
        s.accepted_enter_ids[0] = accepted;
        assert_eq!(accepted_town_scene(&s, 20), Ok(s.scene.as_ref()));
        assert_eq!(accepted_town_scene(&s, 10), Err(()));
        assert_eq!(unique_entry(&s, 10).unwrap().accepted, accepted);
        assert!(dungeon(&s).is_none());
    }
}

#[test]
fn duplicates_are_target_specific_and_dungeon_uses_independent_first_matches() {
    let mut s = present();
    s.player_ids.push(20);
    s.enter_ids.push(11);
    s.accepted_enter_ids.push(11);
    s.players.push(s.players[1].clone());
    s.players[1].movement = None;
    assert_eq!(accepted_town_scene(&s, 10), Ok(s.scene.as_ref()));
    assert_eq!(accepted_town_scene(&s, 20), Err(()));
    assert!(unique_entry(&s, 20).is_none());
    assert!(unique_entry(&s, 30).is_none());
    let town = dungeon(&s).unwrap();
    assert_eq!(town.latest(20), Some(9));
    assert_eq!(town.movement(20), Some(TownMovement::default()));
}
