use protocol::game::{WeaponSelectReq, WeaponSelectResp};
use protocol::types::CommitStatus;

use super::{PlayerSessionDelegate, loadout::Edit};
use crate::repository::skills::WeaponId;
use crate::tables::ProfessionId;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_weapon_select(&self, req: WeaponSelectReq) -> WeaponSelectResp {
        match self
            .write_loadout(
                req.character_id,
                ProfessionId(req.profession_id),
                Edit::Weapon(req.current_weapon_id.map(WeaponId)),
            )
            .await
        {
            Ok(value) => WeaponSelectResp {
                commit_status: CommitStatus::Confirmed.into(),
                character_id: req.character_id,
                profession_id: value.profession.0,
                current_weapon_id: Some(value.weapon.0),
                ..Default::default()
            },
            Err(error) => WeaponSelectResp {
                code: error.code,
                message: error.message.into(),
                character_id: error.character_id,
                commit_status: error.status.into(),
                ..Default::default()
            },
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::battle::ActivePlayerBattle;

    async fn fixture() -> PlayerSessionDelegate {
        crate::player::loadout::tests::fixture(12).await
    }

    fn request() -> WeaponSelectReq {
        WeaponSelectReq {
            character_id: 11,
            profession_id: 12,
            current_weapon_id: Some(0),
        }
    }

    #[tokio::test]
    async fn selection_rejects_invalid_requests_before_database() {
        let p = fixture().await;
        for current_weapon_id in [None, Some(-1), Some(i32::MAX)] {
            let r = p
                .handle_weapon_select(WeaponSelectReq {
                    current_weapon_id,
                    ..request()
                })
                .await;
            assert_eq!((r.code, r.current_weapon_id), (3, None));
        }
        assert_eq!(
            p.handle_weapon_select(WeaponSelectReq {
                character_id: 12,
                ..request()
            })
            .await
            .code,
            2
        );
        assert_eq!(
            p.handle_weapon_select(WeaponSelectReq {
                profession_id: 1,
                ..request()
            })
            .await
            .code,
            8
        );
        // Explicit zero reaches the closed test pool, unlike an absent field.
        assert_eq!(p.handle_weapon_select(request()).await.code, -1);
        let (identity, selected) = p.ready_selection().unwrap();
        assert!(p.confirm_selection(identity, &selected, |next| {
            next.character.current_weapon_id = None
        }));
        let invalid = p.handle_weapon_select(request()).await;
        assert_eq!(
            (
                invalid.code,
                invalid.commit_status,
                invalid.character_id,
                invalid.profession_id,
                invalid.current_weapon_id
            ),
            (412, CommitStatus::Rejected as i32, 0, 0, None)
        );
        assert_eq!(p.captured_selection(), Some(identity));
        assert!(p.ready_selection().is_none());
        assert_eq!(p.handle_weapon_select(request()).await.code, 2);
        p.revoke_identity();
        assert_eq!(p.handle_weapon_select(request()).await.code, 401);
    }

    #[tokio::test]
    async fn selection_rejects_transition_and_each_battle_index_independently() {
        let p = fixture().await;
        let guard = p.shared.account.try_begin_transition(&[42]).unwrap();
        assert_eq!(p.handle_weapon_select(request()).await.code, 409);
        drop(guard);
        let battle = &p.shared.domain.battle;
        battle.bind_player_battle(
            100,
            ActivePlayerBattle {
                duel_seat: None,
                battle_id: 5,
                battle_instance_id: 3,
                room_id: 30002,
                character_id: 11,
                class_ids: vec![1, 2],
            },
        );
        assert_eq!(p.handle_weapon_select(request()).await.code, 405);
        battle.clear_player_battle(100, 5);
        battle.bind_battle_session(42, 5, 3);
        assert_eq!(p.handle_weapon_select(request()).await.code, 405);
    }

    #[tokio::test]
    async fn stale_confirmation_cannot_overwrite_reselected_or_newer_state() {
        let p = fixture().await;
        let (original, initial) = p.ready_selection().unwrap();
        p.shared
            .account
            .seed_selection_for_test(100, 42, (*initial).clone());
        let (identity, current) = p.ready_selection().unwrap();
        assert_ne!(identity, original);
        assert!(!p.confirm_selection(original, &initial, |_| panic!("stale selection updated")));
        assert!(p.confirm_selection(identity, &current, |next| {
            next.character.current_weapon_id = Some(3001)
        }));
        assert!(!p.confirm_selection(identity, &current, |_| panic!("stale confirmation updated")));
        let confirmed = p.selected_character().unwrap();
        assert_eq!(confirmed.character.current_weapon_id, Some(3001));
        assert_eq!(current.character.current_weapon_id, Some(0));
        p.shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        assert!(!p.confirm_selection(identity, &confirmed, |_| panic!("stale login updated")));
        assert!(p.selected_character().is_none());
        assert_eq!(
            p.shared.account.character_for_session(42).unwrap(),
            confirmed
        );
    }
}
