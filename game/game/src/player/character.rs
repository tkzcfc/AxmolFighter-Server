use protocol::game::*;
use protocol::types::*;
use tracing::warn;

use super::PlayerSessionDelegate;
use super::fashion_defaults;
use crate::domain::rejoin::{resolve_select_character, select_rejoin_payload};
use crate::tables::{CharacterClassId, ProfessionId};

impl PlayerSessionDelegate {
    pub(crate) async fn handle_fetch_character_list(
        &self,
        _req: FetchCharacterListReq,
    ) -> FetchCharacterListResp {
        let Some(account_id) = self
            .account_id()
            .filter(|&id| self.shared.account.session_for_player(id) == Some(self.session_id))
        else {
            return FetchCharacterListResp {
                code: 401,
                message: "please log in first".to_string(),
                characters: vec![],
            };
        };

        match self.shared.load_characters_for_player(account_id).await {
            Ok(characters) => FetchCharacterListResp {
                code: 0,
                message: String::new(),
                characters,
            },
            Err(e) => {
                warn!("fetch character list failed: {}", e);
                FetchCharacterListResp {
                    code: -1,
                    message: "internal server error".to_string(),
                    characters: vec![],
                }
            }
        }
    }

    pub(crate) async fn handle_create_character(
        &self,
        req: CreateCharacterReq,
    ) -> CreateCharacterResp {
        let Some(account_id) = self
            .account_id()
            .filter(|&id| self.shared.account.session_for_player(id) == Some(self.session_id))
        else {
            return CreateCharacterResp {
                code: 401,
                message: "please log in first".to_string(),
                character: None,
            };
        };

        if !fashion_defaults::is_selectable_class(req.class_id) {
            return CreateCharacterResp {
                code: 4,
                message: "invalid character class".to_string(),
                character: None,
            };
        }

        let Some(profession) = self
            .shared
            .tables
            .base_profession(CharacterClassId(req.class_id))
        else {
            return Self::create_character_error(4, "character class has no base profession");
        };

        let Some(appearance) =
            fashion_defaults::resolve_create_appearance(req.class_id, req.hair_id, req.clothes_id)
        else {
            return CreateCharacterResp {
                code: 3,
                message: "invalid hair or clothes look".to_string(),
                character: None,
            };
        };

        let max_count = match self.shared.query_max_character_count().await {
            Ok(v) => i64::from(v),
            Err(e) => {
                warn!("query max_character_count failed: {}", e);
                return Self::create_character_error(-1, "internal server error");
            }
        };

        match self
            .create_character_tx(account_id, &req, profession, &appearance, max_count)
            .await
        {
            Ok(CreateOutcome::Created(character)) => CreateCharacterResp {
                code: 0,
                message: String::new(),
                character: Some(character),
            },
            Ok(CreateOutcome::LimitReached) => {
                Self::create_character_error(2, "character limit reached")
            }
            Err(e) => {
                if let Some(db_err) = e.as_database_error()
                    && db_err.is_unique_violation()
                {
                    return Self::create_character_error(1, "character name already exists");
                }
                warn!("create character failed: {}", e);
                Self::create_character_error(-1, "internal server error")
            }
        }
    }

    /// 数量检查、角色行与初始装备栏在同一事务内完成：任何一步失败都不留下半成品角色。
    /// 先锁账号行，使同一账号的并发创角串行化，数量上限不会被并发突破。
    async fn create_character_tx(
        &self,
        account_id: i64,
        req: &CreateCharacterReq,
        profession: ProfessionId,
        appearance: &fashion_defaults::CreateAppearance,
        max_count: i64,
    ) -> Result<CreateOutcome, sqlx::Error> {
        let mut tx = self.shared.pool.begin().await?;

        sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
            .bind(account_id)
            .fetch_one(&mut *tx)
            .await?;

        let current_count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(1) FROM characters WHERE player_id = $1")
                .bind(account_id)
                .fetch_one(&mut *tx)
                .await?;
        if current_count >= max_count {
            return Ok(CreateOutcome::LimitReached);
        }

        let (id, name, class_id, gender, level, exp, gold, hair_id, clothes_id, skin_id, current_weapon_id) =
            sqlx::query_as::<_, (i64, String, i32, i32, i32, i64, i64, i32, i32, i32, i32)>(
                "INSERT INTO characters (player_id, name, class_id, gender, hair_fashion_id, clothes_fashion_id, skin_fashion_id, profession_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                 RETURNING id, name, class_id, gender, level, exp, gold, hair_fashion_id, clothes_fashion_id, skin_fashion_id, current_weapon_id",
            )
            .bind(account_id)
            .bind(&req.name)
            .bind(req.class_id)
            .bind(req.gender)
            .bind(appearance.hair_id)
            .bind(appearance.clothes_id)
            .bind(appearance.skin_id)
            .bind(profession.0)
            .fetch_one(&mut *tx)
            .await?;
        self.shared
            .tables
            .validate_weapon_selection(profession.0, current_weapon_id)
            .map_err(|err| sqlx::Error::Protocol(err.to_string()))?;
        for slot in 0..6 {
            sqlx::query(
                "INSERT INTO equipments (owner_character_id, config_id, enhance_level, refine_level, enchant_props_json, slot, in_bag) VALUES ($1, 0, 0, 0, '[]', $2, false)",
            )
            .bind(id)
            .bind(slot)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;

        let (fashions, equipments) = self.shared.load_character_lists(id).await?;
        Ok(CreateOutcome::Created(crate::mapping::character_to_proto(
            id,
            name,
            class_id,
            profession.0,
            current_weapon_id,
            0,
            gender,
            level,
            exp,
            gold,
            hair_id,
            clothes_id,
            skin_id,
            fashions,
            equipments,
            crate::values::CharacterProgress {
                skill_levels: self.shared.tables.confirmed_skill_levels(profession, &[]),
                ..Default::default()
            },
        )))
    }

    fn create_character_error(code: i32, message: &str) -> CreateCharacterResp {
        CreateCharacterResp {
            code,
            message: message.to_string(),
            character: None,
        }
    }

    pub(crate) async fn handle_select_character(
        &self,
        req: SelectCharacterReq,
    ) -> SelectCharacterResp {
        let Some(account_id) = self.account_id() else {
            return SelectCharacterResp {
                code: 401,
                message: "please log in first".to_string(),
                character: None,
                inventory: None,
                rejoin: None,
                party: None,
            };
        };

        // 选角与职业、装配及场景切换互斥，避免旧角色加载覆盖新缓存。
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return SelectCharacterResp {
                code: 409,
                message: "scene transition in progress".to_string(),
                character: None,
                inventory: None,
                rejoin: None,
                party: None,
            };
        };

        if let Err((code, message)) =
            self.validate_party_character_selection(account_id, req.character_id)
        {
            return Self::select_character_error(code, message);
        }

        let owned = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM characters WHERE id = $1 AND player_id = $2",
        )
        .bind(req.character_id)
        .bind(account_id)
        .fetch_optional(&self.shared.pool)
        .await;
        if let Err((code, message)) =
            self.validate_party_character_selection(account_id, req.character_id)
        {
            return Self::select_character_error(code, message);
        }

        let owned_id = match owned {
            Ok(Some(id)) => id,
            Ok(None) => {
                return SelectCharacterResp {
                    code: 2,
                    message: "character not found or not owned by this account".to_string(),
                    character: None,
                    inventory: None,
                    rejoin: None,
                    party: None,
                };
            }
            Err(e) => {
                warn!("select character query failed: {}", e);
                return SelectCharacterResp {
                    code: -1,
                    message: "internal server error".to_string(),
                    character: None,
                    inventory: None,
                    rejoin: None,
                    party: None,
                };
            }
        };

        // 仍在 Duel 中的账号强制选回参战角色并重连，不进城镇。
        let (character_id, active_battle) = resolve_select_character(
            owned_id,
            self.shared
                .domain
                .battle
                .active_battle_for_player(account_id),
        );

        let character_result = self.shared.load_character_by_id(character_id).await;
        if let Err((code, message)) =
            self.validate_party_character_selection(account_id, req.character_id)
        {
            return Self::select_character_error(code, message);
        }
        let character = match character_result {
            Ok(Some(character)) => character,
            Ok(None) => {
                return SelectCharacterResp {
                    code: 2,
                    message: "character not found or not owned by this account".to_string(),
                    character: None,
                    inventory: None,
                    rejoin: None,
                    party: None,
                };
            }
            Err(e) => {
                warn!("load character {} failed: {}", character_id, e);
                return Self::select_character_internal_error();
            }
        };

        let inventory_result = sqlx::query_as::<_, (i64, i64, i32)>(
            "SELECT id, config_id, count FROM inventory_items WHERE character_id = $1 ORDER BY id ASC",
        )
        .bind(character_id)
        .fetch_all(&self.shared.pool)
        .await;
        if let Err((code, message)) =
            self.validate_party_character_selection(account_id, req.character_id)
        {
            return Self::select_character_error(code, message);
        }
        let item_rows = match inventory_result {
            Ok(rows) => rows,
            Err(e) => {
                warn!("load inventory of character {} failed: {}", character_id, e);
                return Self::select_character_internal_error();
            }
        };

        let mut items = Vec::new();
        for (iid, config_id, count) in item_rows {
            items.push(ItemInfo {
                id: iid,
                config_id,
                count,
            });
        }

        let inventory = InventoryInfo {
            items,
            equipments: character.equipments.clone(),
            fashions: character.fashions.clone(),
        };

        let rejoin = match active_battle {
            Some(active) => {
                match select_rejoin_payload(self.rejoin_active_battle(account_id, active).await) {
                    Ok(rejoin) => rejoin,
                    Err((code, message)) => return Self::select_character_error(code, message),
                }
            }
            None => None,
        };
        if let Err((code, message)) =
            self.validate_party_character_selection(account_id, req.character_id)
        {
            return Self::select_character_error(code, message);
        }
        self.finish_select_character(account_id, character, inventory, rejoin)
    }

    // Keep the response snapshot in the selection commit path: a push may arrive
    // before the client has initialized its new party session.
    fn finish_select_character(
        &self,
        account_id: i64,
        character: CharacterInfo,
        inventory: InventoryInfo,
        rejoin: Option<BattleRejoinInfo>,
    ) -> SelectCharacterResp {
        if let Err((code, message)) =
            self.validate_party_character_selection(account_id, character.character_id)
        {
            return Self::select_character_error(code, message);
        }
        if let Err((code, message)) = self.confirm_selected_character(account_id, &character) {
            return Self::select_character_error(code, message);
        }
        let party = match self.shared.confirm_party_member_session(
            account_id,
            self.session_id,
            character.character_id,
        ) {
            Ok(party) => party.map(|party| party.to_info()),
            Err(crate::domain::party::PartyError::InactiveSession) => {
                return Self::select_character_error(401, "session is no longer active");
            }
            Err(_) => return Self::select_character_error(409, "party changed during selection"),
        };

        SelectCharacterResp {
            code: 0,
            message: String::new(),
            character: Some(character),
            inventory: Some(inventory),
            rejoin,
            party,
        }
    }

    pub(crate) fn validate_party_character_selection(
        &self,
        account_id: i64,
        character_id: i64,
    ) -> Result<(), (i32, &'static str)> {
        if self.account_id() != Some(account_id)
            || self.shared.account.session_for_player(account_id) != Some(self.session_id)
        {
            return Err((401, "session is no longer active"));
        }
        if self
            .shared
            .domain
            .party
            .party_for_player(account_id)
            .is_some()
        {
            let current_character_id = self
                .selected_character()
                .map(|character| character.character_id)
                .or_else(|| {
                    self.shared
                        .domain
                        .party
                        .party_member_character_id(account_id)
                });
            if current_character_id != Some(character_id) {
                return Err((409, "leave the party before switching character"));
            }
        }
        // 离线回来的队员仍可能保留队籍，只有当前战斗索引指向副本时才拒绝选角。
        if let Some(active) = self
            .shared
            .domain
            .battle
            .active_battle_for_player(account_id)
            && self.shared.domain.party.is_party_dungeon_battle(&active)
        {
            return Err((405, "player is in battle"));
        }
        Ok(())
    }

    fn confirm_selected_character(
        &self,
        account_id: i64,
        character: &CharacterInfo,
    ) -> Result<(), (i32, &'static str)> {
        // 登录替换与缓存确认共用账号锁，旧加载结果不能在清理后重新写入缓存。
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if self.account_id() != Some(account_id)
            || sessions.get(&account_id) != Some(&self.session_id)
        {
            return Err((401, "session is no longer active"));
        }
        *self.selected_character.lock().unwrap() = Some(character.clone());
        self.shared
            .account
            .set_selected_character_for_session(self.session_id, character.clone());
        Ok(())
    }

    fn select_character_internal_error() -> SelectCharacterResp {
        Self::select_character_error(-1, "internal server error")
    }

    fn select_character_error(code: i32, message: &str) -> SelectCharacterResp {
        SelectCharacterResp {
            code,
            message: message.to_string(),
            character: None,
            inventory: None,
            rejoin: None,
            party: None,
        }
    }
}

enum CreateOutcome {
    Created(CharacterInfo),
    LimitReached,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::delegate::BackendDelegate;
    use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME};
    use backend_framework::session::BackendSession;
    use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use bytes::BytesMut;
    use protocol::battle_internal::BattleRejoinResp;
    use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq};
    use protocol::message_map::{MessageType, decode_message, encode_message};
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::domain::battle::{ActivePlayerBattle, BattleRecord};
    use crate::domain::party::{PartyMember, PartyPresence};
    use crate::domain::rejoin::RejoinOutcome;
    use crate::game_shared::GameShared;

    async fn delegate() -> Arc<PlayerSessionDelegate> {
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
        let delegate = PlayerSessionDelegate::new(42, shared, identity);
        delegate.bind_fixture_identity(owner);
        let delegate = Arc::new(delegate);
        *delegate.account_id.lock().unwrap() = Some(100);
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        delegate
            .confirm_selected_character(100, &character(11))
            .unwrap();
        delegate
    }

    fn character(character_id: i64) -> CharacterInfo {
        CharacterInfo {
            character_id,
            class_id: 1,
            name: format!("Character{character_id}"),
            ..Default::default()
        }
    }

    fn group(delegate: &PlayerSessionDelegate) -> crate::domain::party::PartySnapshot {
        delegate.shared.domain.town.bind_town_session(42, 7);
        delegate
            .shared
            .create_party(
                "Party".to_string(),
                PartyMember {
                    player_id: 100,
                    character_id: 11,
                    name: "Alice".to_string(),
                    class_id: 1,
                    profession_id: 0,
                    level: 10,
                    online: true,
                },
                &PartyPresence {
                    participants: vec![(100, 42)],
                    town_instance_id: 7,
                },
            )
            .unwrap()
    }

    fn request(character_id: i64) -> SelectCharacterReq {
        SelectCharacterReq { character_id }
    }

    async fn retained_captain() -> Arc<PlayerSessionDelegate> {
        let delegate = delegate().await;
        let party = group(&delegate);
        let shared = &delegate.shared;
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(200, 43);
        shared.domain.town.bind_town_session(43, 7);
        shared
            .account
            .set_selected_character_for_session(43, character(22));
        let presence = PartyPresence {
            participants: vec![(100, 42), (200, 43)],
            town_instance_id: 7,
        };
        let invite = shared
            .invite_to_party(
                party.members[0].clone(),
                200,
                &party,
                &presence,
                std::time::Instant::now(),
            )
            .unwrap();
        shared
            .respond_party_invitation(
                43,
                invite,
                invite.invitation_id,
                true,
                PartyMember {
                    player_id: 200,
                    character_id: 22,
                    name: "Character22".into(),
                    class_id: 1,
                    profession_id: 0,
                    level: 0,
                    online: true,
                },
                &party,
                Some(&presence),
                std::time::Instant::now(),
            )
            .unwrap();
        shared.on_session_offline(42);
        shared.bind_account(42, 100).await;
        *delegate.selected_character.lock().unwrap() = None;
        delegate
    }

    // The database-backed loading stage cannot succeed with this closed-pool
    // fixture; exercise the exact production selection commit and response path.
    #[tokio::test]
    async fn retained_selection_returns_online_snapshot_without_reclaiming_captaincy() {
        let delegate = retained_captain().await;
        let offline = delegate.shared.domain.party.party_for_player(100).unwrap();
        assert!(!offline.members[0].online);
        assert_eq!(offline.leader_player_id, 200);
        let response =
            delegate.finish_select_character(100, character(11), InventoryInfo::default(), None);
        assert_eq!(response.code, 0);
        let current = delegate.shared.domain.party.party_for_player(100).unwrap();
        assert!(current.members[0].online);
        assert!(current.revision > offline.revision);
        assert_eq!(current.leader_player_id, 200);
        assert_eq!(response.party, Some(current.to_info()));
        assert_eq!(response.character, Some(character(11)));
        assert_eq!(
            delegate.shared.account.character_for_session(42),
            Some(character(11))
        );
    }

    #[tokio::test]
    async fn retained_selection_commit_rejects_wrong_character_and_replaced_session() {
        let delegate = retained_captain().await;
        let offline = delegate.shared.domain.party.party_for_player(100).unwrap();
        let response =
            delegate.finish_select_character(100, character(22), InventoryInfo::default(), None);
        assert_eq!(response.code, 409);
        assert!(response.party.is_none());
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        let response =
            delegate.finish_select_character(100, character(11), InventoryInfo::default(), None);
        assert_eq!(response.code, 401);
        assert!(response.party.is_none());
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(offline)
        );
        assert!(delegate.selected_character().is_none());
    }

    #[tokio::test]
    async fn ungrouped_selection_commit_preserves_rejoin_without_party_snapshot() {
        let delegate = delegate().await;
        let rejoin = BattleRejoinInfo {
            battle_id: 5,
            ..Default::default()
        };
        let response = delegate.finish_select_character(
            100,
            character(22),
            InventoryInfo::default(),
            Some(rejoin.clone()),
        );
        assert_eq!(response.code, 0);
        assert!(response.party.is_none());
        assert_eq!(response.rejoin, Some(rejoin));
    }

    #[tokio::test]
    async fn grouped_character_switch_is_rejected_before_database_access() {
        let delegate = delegate().await;
        let party = group(&delegate);
        let response = delegate.handle_select_character(request(22)).await;
        assert_eq!(response.code, 409);
        assert_eq!(
            response.message,
            "leave the party before switching character"
        );
        assert!(
            response.character.is_none()
                && response.inventory.is_none()
                && response.rejoin.is_none()
        );
        assert_eq!(delegate.selected_character(), Some(character(11)));
        assert_eq!(
            delegate.shared.account.character_for_session(42),
            Some(character(11))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn grouped_reconnect_without_cache_allows_only_the_retained_character() {
        let delegate = delegate().await;
        let party = group(&delegate);
        *delegate.selected_character.lock().unwrap() = None;

        assert_eq!(delegate.validate_party_character_selection(100, 11), Ok(()));
        assert_eq!(
            delegate.validate_party_character_selection(100, 22),
            Err((409, "leave the party before switching character"))
        );

        let same_character = delegate.handle_select_character(request(11)).await;
        assert_eq!(
            (same_character.code, same_character.message.as_str()),
            (-1, "internal server error")
        );
        let different_character = delegate.handle_select_character(request(22)).await;
        assert_eq!(
            (
                different_character.code,
                different_character.message.as_str()
            ),
            (409, "leave the party before switching character")
        );
        assert!(delegate.selected_character().is_none());
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn grouped_same_character_passes_the_boundary_and_reaches_the_closed_pool() {
        let delegate = delegate().await;
        let party = group(&delegate);
        assert_eq!(delegate.validate_party_character_selection(100, 11), Ok(()));
        let response = delegate.handle_select_character(request(11)).await;
        assert_eq!(
            (response.code, response.message.as_str()),
            (-1, "internal server error")
        );
        assert_eq!(delegate.selected_character(), Some(character(11)));
        assert_eq!(
            delegate.shared.account.character_for_session(42),
            Some(character(11))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn selection_requires_the_original_live_account_session_before_database_access() {
        let delegate = delegate().await;
        let party = group(&delegate);
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        delegate
            .shared
            .account
            .set_selected_character_for_session(99, character(33));
        assert_eq!(
            delegate.handle_select_character(request(11)).await.code,
            401
        );
        *delegate.selected_character.lock().unwrap() = None;
        assert_eq!(
            delegate.validate_party_character_selection(100, 11),
            Err((401, "session is no longer active"))
        );
        assert_eq!(
            delegate.shared.account.character_for_session(99),
            Some(character(33))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party.clone())
        );

        *delegate.account_id.lock().unwrap() = None;
        assert_eq!(
            delegate.handle_select_character(request(11)).await.code,
            401
        );
        *delegate.account_id.lock().unwrap() = Some(200);
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        assert_eq!(
            delegate.validate_party_character_selection(100, 11),
            Err((401, "session is no longer active"))
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
    }

    #[tokio::test]
    async fn selection_transition_contention_is_rejected_before_database_access() {
        let delegate = delegate().await;
        let guard = delegate.shared.account.try_begin_transition(&[42]).unwrap();
        let response = delegate.handle_select_character(request(22)).await;
        assert_eq!(
            (response.code, response.message.as_str()),
            (409, "scene transition in progress")
        );
        assert_eq!(delegate.selected_character(), Some(character(11)));
        drop(guard);
        assert!(
            delegate
                .shared
                .account
                .try_begin_transition(&[42])
                .is_some()
        );
    }

    #[tokio::test]
    async fn selection_cache_confirmation_rejects_a_session_replaced_during_loading() {
        let delegate = delegate().await;
        assert_eq!(delegate.validate_party_character_selection(100, 22), Ok(()));
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);
        delegate.shared.clear_session_runtime_state(42);
        delegate
            .shared
            .account
            .set_selected_character_for_session(99, character(33));

        assert_eq!(
            delegate.confirm_selected_character(100, &character(22)),
            Err((401, "session is no longer active"))
        );
        assert_eq!(delegate.selected_character(), Some(character(11)));
        assert_eq!(delegate.shared.account.character_for_session(42), None);
        assert_eq!(
            delegate.shared.account.character_for_session(99),
            Some(character(33))
        );

        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        *delegate.account_id.lock().unwrap() = Some(200);
        assert_eq!(
            delegate.confirm_selected_character(100, &character(22)),
            Err((401, "session is no longer active"))
        );
        assert_eq!(delegate.shared.account.character_for_session(42), None);

        *delegate.account_id.lock().unwrap() = Some(100);
        assert_eq!(
            delegate.confirm_selected_character(100, &character(22)),
            Ok(())
        );
        assert_eq!(delegate.selected_character(), Some(character(22)));
        assert_eq!(
            delegate.shared.account.character_for_session(42),
            Some(character(22))
        );
    }

    fn reply_frame(serial: i32, message: MessageType) -> BackendFrame {
        let (id, payload) = encode_message(&message).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: id as u16,
            serial: -serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    #[tokio::test]
    async fn ungrouped_selection_keeps_duel_character_resolution_and_rejoin() {
        let delegate = delegate().await;
        let active = ActivePlayerBattle {
            battle_id: 5,
            battle_instance_id: 3,
            room_id: 30002,
            character_id: 22,
            class_ids: vec![1, 2],
        };
        delegate
            .shared
            .domain
            .battle
            .bind_player_battle(100, active.clone());
        delegate.shared.domain.battle.register_battle(
            5,
            BattleRecord {
                battle_instance_id: 3,
                player_ids: vec![100, 200],
            },
        );
        delegate.shared.on_server_online(SERVICE_ID_BATTLE, 3);
        assert_eq!(delegate.validate_party_character_selection(100, 77), Ok(()));
        let (character_id, resolved) = resolve_select_character(
            77,
            delegate.shared.domain.battle.active_battle_for_player(100),
        );
        assert_eq!(character_id, 22);
        assert_eq!(resolved, Some(active.clone()));
        delegate
            .confirm_selected_character(100, &character(character_id))
            .unwrap();

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender);
        let running = delegate.clone();
        let task =
            tokio::spawn(async move { running.rejoin_active_battle(100, resolved.unwrap()).await });
        let data = receiver.recv().await.unwrap();
        let bind = try_extract_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap();
        let MessageType::GatewayInternalBindServiceReq(request) =
            decode_message(u32::from(bind.msg_id), &bind.payload).unwrap()
        else {
            panic!("expected Battle gateway bind");
        };
        assert_eq!(
            (
                request.session_id,
                request.service_id,
                request.target_instance_id
            ),
            (42, SERVICE_ID_BATTLE, 3)
        );
        delegate.shared.session.handle_control_frame(reply_frame(
            bind.serial,
            BindServiceResp {
                session_id: 42,
                service_id: SERVICE_ID_BATTLE,
                instance_id: 3,
                ..Default::default()
            }
            .into(),
        ));

        let data = receiver.recv().await.unwrap();
        let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap();
        let MessageType::GatewayInternalForwardToServerReq(forward) =
            decode_message(u32::from(frame.msg_id), &frame.payload).unwrap()
        else {
            panic!("expected forwarded Battle rejoin");
        };
        assert_eq!(
            (forward.target_service_id, forward.target_instance_id),
            (SERVICE_ID_BATTLE, 3)
        );
        let rejoin = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
            .unwrap()
            .unwrap();
        let MessageType::BattleInternalBattleRejoinReq(request) =
            decode_message(u32::from(rejoin.msg_id), &rejoin.payload).unwrap()
        else {
            panic!("expected Battle rejoin request");
        };
        assert_eq!(
            (request.battle_id, request.player_id, request.session_id),
            (5, 100, 42)
        );
        let response = reply_frame(rejoin.serial, BattleRejoinResp::default().into());
        delegate.shared.session.handle_control_frame(reply_frame(
            0,
            ForwardToServerReq {
                target_service_id: SERVICE_ID_GAME,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_BATTLE,
                source_instance_id: 3,
                payload: encode_frame(
                    BACKEND_CMD_BUSINESS,
                    response.msg_id,
                    response.serial,
                    0,
                    &response.payload,
                )
                .to_vec(),
            }
            .into(),
        ));

        let RejoinOutcome::Rejoined(info) = task.await.unwrap() else {
            panic!("expected successful duel rejoin");
        };
        assert_eq!(
            (info.battle_id, info.room_id, info.class_ids),
            (5, 30002, active.class_ids)
        );
        assert_eq!(delegate.selected_character(), Some(character(22)));
        assert!(delegate.shared.domain.battle.session_in_battle(42));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn unavailable_rejoin_is_retryable_battle_error_not_successful_empty_rejoin() {
        assert_eq!(
            select_rejoin_payload(RejoinOutcome::Unavailable),
            Err((405, "player is in battle"))
        );
        assert_eq!(select_rejoin_payload(RejoinOutcome::Stale), Ok(None));
        let info = BattleRejoinInfo {
            battle_id: 5,
            ..Default::default()
        };
        assert_eq!(
            select_rejoin_payload(RejoinOutcome::Rejoined(info.clone())).unwrap(),
            Some(info)
        );
    }

    fn create_req(class_id: i32, hair_id: i32, clothes_id: i32) -> CreateCharacterReq {
        CreateCharacterReq {
            name: "Hero".to_string(),
            class_id,
            gender: 0,
            hair_id,
            clothes_id,
        }
    }

    #[tokio::test]
    async fn create_and_list_reject_replaced_session_before_database() {
        let delegate = delegate().await;
        delegate
            .shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);

        let list = delegate
            .handle_fetch_character_list(FetchCharacterListReq {})
            .await;
        assert_eq!(list.code, 401);
        assert!(list.characters.is_empty());

        let created = delegate
            .handle_create_character(create_req(1, 101004, 101002))
            .await;
        assert_eq!(created.code, 401);
        assert!(created.character.is_none());
        assert_eq!(
            delegate
                .handle_create_character(create_req(3, 0, 0))
                .await
                .code,
            401
        );
    }

    #[tokio::test]
    async fn create_character_keeps_class_and_look_errors_on_live_session() {
        let delegate = delegate().await;
        assert_eq!(
            delegate
                .handle_create_character(create_req(3, 101004, 101002))
                .await
                .code,
            4
        );
        assert_eq!(
            delegate
                .handle_create_character(create_req(1, 1, 1))
                .await
                .code,
            3
        );

        let list = delegate
            .handle_fetch_character_list(FetchCharacterListReq {})
            .await;
        assert_eq!(
            (list.code, list.message.as_str()),
            (-1, "internal server error")
        );
        let created = delegate
            .handle_create_character(create_req(1, 101004, 101002))
            .await;
        assert_eq!(
            (created.code, created.message.as_str()),
            (-1, "internal server error")
        );

        *delegate.account_id.lock().unwrap() = None;
        assert_eq!(
            delegate
                .handle_fetch_character_list(FetchCharacterListReq {})
                .await
                .code,
            401
        );
        assert_eq!(
            delegate
                .handle_create_character(create_req(1, 101004, 101002))
                .await
                .code,
            401
        );
    }
}
