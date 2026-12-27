use std::sync::Arc;

use protocol::game::SelectCharacterResp;
use protocol::types::{CharacterSnapshot, CommitStatus, SelectionResult};
use sqlx::{Postgres, Transaction};
use tracing::warn;

use super::{PlayerSessionDelegate, character::response_fits, failed_commit_status};
use crate::account::{SelectedCharacter, SelectionRef};
use crate::repository::character::lock_character;

mod fashion;
mod pets;

#[derive(Debug)]
pub(super) struct WriteFailure {
    pub code: i32,
    pub message: &'static str,
    pub status: CommitStatus,
}

impl WriteFailure {
    pub(super) fn reject(code: i32, message: &'static str) -> Self {
        Self {
            code,
            message,
            status: CommitStatus::Rejected,
        }
    }

    pub(super) fn character_id(&self, expected: i64) -> i64 {
        if self.status == CommitStatus::Rejected {
            0
        } else {
            expected
        }
    }
}

impl From<sqlx::Error> for WriteFailure {
    fn from(error: sqlx::Error) -> Self {
        warn!("progress transaction failed before commit: {error}");
        Self::reject(-1, "internal server error")
    }
}

/// 选角比只读多一个结果字段。提交前确保新进度仍能通过完整选角和重读返回。
pub(super) fn snapshot_fits(
    expected: SelectionRef,
    selected: &SelectedCharacter,
    apply: impl FnOnce(&mut SelectedCharacter),
) -> bool {
    let mut next = selected.clone();
    apply(&mut next);
    response_fits(&SelectCharacterResp {
        snapshot: Some(CharacterSnapshot {
            player_id: expected.player_id,
            character: Some(next.character),
            inventory: Some(next.inventory),
        }),
        result: SelectionResult::Enter.into(),
        ..Default::default()
    })
}

impl PlayerSessionDelegate {
    pub(super) async fn begin_progress_write(
        &self,
        expected: SelectionRef,
    ) -> Result<Transaction<'static, Postgres>, WriteFailure> {
        let mut tx = self
            .shared
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        if !lock_character(&mut tx, expected.player_id, expected.character_id).await? {
            return Err(WriteFailure::reject(
                2,
                "character not found or not owned by this account",
            ));
        }
        Ok(tx)
    }

    /// 在账号许可内消解提交不明和投影失配。只有业务层知道变更是否影响城镇。
    pub(super) async fn finish_progress_write(
        &self,
        expected: SelectionRef,
        selected: &Arc<SelectedCharacter>,
        commit: Result<(), sqlx::Error>,
        apply: impl FnOnce(&mut SelectedCharacter),
    ) -> Result<(), WriteFailure> {
        let (status, message) = match commit {
            Ok(()) => {
                if self.confirm_selection(expected, selected, apply) {
                    return Ok(());
                }
                (
                    CommitStatus::CommittedNeedsReload,
                    "progress committed; reload character",
                )
            }
            Err(error) => {
                warn!("progress commit failed: {error}");
                if failed_commit_status(&error) == CommitStatus::Rejected {
                    return Err(WriteFailure::reject(-1, "progress transaction rolled back"));
                }
                (CommitStatus::Unknown, "progress commit outcome unknown")
            }
        };
        self.reload_selection(expected).await;
        Err(WriteFailure {
            code: 409,
            message,
            status,
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use crate::account::SelectedCharacter;
    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::service_id::SERVICE_ID_GAME;
    use backend_framework::session::BackendSession;
    use protocol::game::{FashionWearReq, PetSyncReq, StoryCompleteReq};
    use protocol::types::{
        CharacterInfo, FashionChoice, FashionInfo, FashionOutfit, PetInfo, PetTarget,
    };
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::game_shared::GameShared;

    pub(in crate::player) async fn delegate() -> PlayerSessionDelegate {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        // A missed boundary check returns PoolClosed immediately; these tests never open a DB connection.
        pool.close().await;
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
        player.shared.account.seed_selection_for_test(
            100,
            42,
            SelectedCharacter::for_test(CharacterInfo {
                active_pet_id: Some(0),
                current_weapon_id: Some(0),
                character_id: 11,
                class_id: 1,
                profession_id: 12,
                ..Default::default()
            }),
        );
        player
    }

    fn fashion_req() -> FashionWearReq {
        FashionWearReq {
            character_id: 11,
            outfit: Some(FashionOutfit::default()),
        }
    }

    fn pet_req() -> PetSyncReq {
        PetSyncReq {
            character_id: 11,
            targets: Vec::new(),
            target_active_pet_id: Some(0),
        }
    }

    #[tokio::test]
    async fn progress_sync_rejects_replaced_session_before_database() {
        let player = delegate().await;
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);

        assert_eq!(player.handle_fashion_wear(fashion_req()).await.code, 401);
        assert_eq!(player.handle_pet_sync(pet_req()).await.code, 401);
        assert_eq!(
            player
                .handle_story_complete(StoryCompleteReq {
                    character_id: 11,
                    story_id: 1001
                })
                .await
                .code,
            401
        );
    }

    #[tokio::test]
    async fn progress_requires_a_current_selection_and_correct_character_before_sql() {
        let p = delegate().await;
        let story = StoryCompleteReq {
            character_id: 11,
            story_id: 1001,
        };
        assert_eq!(
            p.handle_pet_sync(PetSyncReq {
                character_id: 12,
                ..pet_req()
            })
            .await
            .code,
            2
        );
        assert_eq!(
            p.handle_story_complete(StoryCompleteReq {
                character_id: 12,
                ..story.clone()
            })
            .await
            .code,
            2
        );
        for expected in [-1, 2, 401] {
            if expected == 2 {
                p.shared.account.clear_selection(42);
            }
            if expected == 401 {
                *p.account_id.lock().unwrap() = None;
            }
            assert_eq!(p.handle_fashion_wear(fashion_req()).await.code, expected);
            assert_eq!(p.handle_pet_sync(pet_req()).await.code, expected);
            assert_eq!(p.handle_story_complete(story.clone()).await.code, expected);
        }
    }

    #[tokio::test]
    async fn progress_cache_ignores_replaced_session_confirmations() {
        let player = delegate().await;
        let original = FashionInfo {
            config_id: 1,
            position: 2,
            worn: true,
            ..Default::default()
        };
        let (before, selected) = player.ready_selection().unwrap();
        assert!(
            player.confirm_selection(before, &selected, |next| next.inventory.fashions =
                vec![original.clone()])
        );
        let (identity, selected) = player.ready_selection().unwrap();
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);

        let incoming = FashionInfo {
            config_id: 9,
            position: 2,
            worn: true,
            ..Default::default()
        };
        assert!(
            !player.confirm_selection(identity, &selected, |next| next.inventory.fashions =
                vec![incoming.clone()])
        );
        assert!(player.selected_character().is_none());
        assert_eq!(
            player
                .shared
                .account
                .character_for_session(42)
                .unwrap()
                .inventory
                .fashions,
            vec![original]
        );
        player
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        assert!(
            player.confirm_selection(identity, &selected, |next| next.inventory.fashions =
                vec![incoming.clone()])
        );
        assert_eq!(
            player.selected_character().unwrap().inventory.fashions,
            vec![incoming]
        );
    }

    #[tokio::test]
    async fn progress_sync_rejects_invalid_input_before_database_without_cache_or_town_side_effects()
     {
        let player = delegate().await;
        let original_fashion = FashionInfo {
            config_id: 1,
            position: 2,
            worn: true,
            ..Default::default()
        };
        let original_pet = PetInfo {
            config_id: 3,
            level: 1,
            star: 0,
        };
        let (identity, selected) = player.ready_selection().unwrap();
        assert!(player.confirm_selection(identity, &selected, |next| {
            next.inventory.fashions = vec![original_fashion.clone()];
            next.character.pets = vec![original_pet.clone()];
            next.character.active_pet_id = Some(3);
        }));
        player.shared.domain.town.bind_town_session(42, 7);
        let (sender, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        player.shared.session.set_gateway_tx(sender);

        let fashion = player
            .handle_fashion_wear(FashionWearReq {
                character_id: 11,
                outfit: Some(FashionOutfit {
                    choices: vec![FashionChoice {
                        config_id: Some(0),
                        position: 2,
                        instance_id: None,
                    }],
                }),
            })
            .await;
        assert_eq!(fashion.code, 3);
        let pet = player
            .handle_pet_sync(PetSyncReq {
                character_id: 11,
                targets: vec![PetTarget {
                    config_id: -1,
                    level: Some(1),
                    star: Some(0),
                }],
                target_active_pet_id: Some(0),
            })
            .await;
        assert_eq!(
            (pet.code, pet.message.as_str()),
            (3, "pet config_id must be positive")
        );

        let cached = player.selected_character().unwrap();
        assert_eq!(cached.inventory.fashions, vec![original_fashion.clone()]);
        assert_eq!(cached.character.pets, vec![original_pet.clone()]);
        assert_eq!(cached.character.active_pet_id, Some(3));
        let shared = player.shared.account.character_for_session(42).unwrap();
        assert_eq!(shared.inventory.fashions, vec![original_fashion]);
        assert_eq!(shared.character.pets, vec![original_pet]);
        assert_eq!(shared.character.active_pet_id, Some(3));
        assert_eq!(
            gateway_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );

        // Explicit cancellation and an empty outfit both reach the closed pool.
        assert_eq!(
            (
                player.handle_fashion_wear(fashion_req()).await.code,
                player.handle_pet_sync(pet_req()).await.code
            ),
            (-1, -1)
        );
        assert_eq!(
            gateway_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );
    }
    #[tokio::test]
    async fn progress_checks_snapshot_size_and_blocks_failed_reconciliation_until_reselection() {
        let p = delegate().await;
        let (key, selected) = p.ready_selection().unwrap();
        assert!(snapshot_fits(key, &selected, |_| {}));
        assert!(!snapshot_fits(key, &selected, |next| {
            next.character.story_seen = vec![i64::MAX; 120_000];
        }));
        let failure = p
            .finish_progress_write(
                key,
                &selected,
                Err(sqlx::Error::Protocol("lost commit acknowledgement".into())),
                |_| panic!("unexpected publication"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            (failure.status, failure.character_id(11)),
            (CommitStatus::Unknown, 11)
        );
        assert!(p.ready_selection().is_none());
        assert_eq!(
            p.handle_pet_sync(pet_req()).await.commit_status(),
            CommitStatus::Rejected
        );
        p.shared
            .account
            .seed_selection_for_test(100, 42, (*selected).clone());
        let current = p.selected_character().unwrap();
        let late = p
            .finish_progress_write(key, &selected, Ok(()), |_| {
                panic!("stale selection updated")
            })
            .await
            .unwrap_err();
        assert_eq!(late.status, CommitStatus::CommittedNeedsReload);
        assert!(Arc::ptr_eq(&current, &p.selected_character().unwrap()));
    }
}
