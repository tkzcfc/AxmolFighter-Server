use protocol::game::*;
use protocol::types::*;
use tracing::warn;

use super::battle::{resolve_select_character, RejoinOutcome};
use super::fashion_defaults;
use super::PlayerSessionDelegate;
use crate::game_shared::GameShared;
use crate::tables::{CharacterClassId, ProfessionId};

impl PlayerSessionDelegate {
    pub(crate) async fn handle_fetch_character_list(
        &self,
        _req: FetchCharacterListReq,
    ) -> FetchCharacterListResp {
        let Some(account_id) = self.account_id() else {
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
        let Some(account_id) = self.account_id() else {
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

        let Some(profession) = self.shared.tables.base_profession(CharacterClassId(req.class_id)) else {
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

        let (id, name, class_id, gender, level, exp, gold, hair_id, clothes_id, skin_id) =
            sqlx::query_as::<_, (i64, String, i32, i32, i32, i64, i64, i32, i32, i32)>(
                "INSERT INTO characters (player_id, name, class_id, gender, hair_fashion_id, clothes_fashion_id, skin_fashion_id, profession_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                 RETURNING id, name, class_id, gender, level, exp, gold, hair_fashion_id, clothes_fashion_id, skin_fashion_id",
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
        Ok(CreateOutcome::Created(GameShared::character_to_proto(
            id,
            name,
            class_id,
            profession.0,
            gender,
            level,
            exp,
            gold,
            hair_id,
            clothes_id,
            skin_id,
            fashions,
            equipments,
            crate::game_shared::CharacterProgress {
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
            };
        };

        // 选角与职业、装配及场景切换互斥，避免旧角色加载覆盖新缓存。
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return SelectCharacterResp {
                code: 409,
                message: "scene transition in progress".to_string(),
                character: None,
                inventory: None,
                rejoin: None,
            };
        };

        let owned = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM characters WHERE id = $1 AND player_id = $2",
        )
        .bind(req.character_id)
        .bind(account_id)
        .fetch_optional(&self.shared.pool)
        .await;

        let owned_id = match owned {
            Ok(Some(id)) => id,
            Ok(None) => {
                return SelectCharacterResp {
                    code: 2,
                    message: "character not found or not owned by this account".to_string(),
                    character: None,
                    inventory: None,
                    rejoin: None,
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
                };
            }
        };

        // 账号仍在进行中的战斗里：强制选回参战角色并重连，不进城镇。
        let (character_id, active_battle) = resolve_select_character(
            owned_id,
            self.shared.active_battle_for_player(account_id),
        );

        let character = match self.shared.load_character_by_id(character_id).await {
            Ok(Some(character)) => character,
            Ok(None) => {
                return SelectCharacterResp {
                    code: 2,
                    message: "character not found or not owned by this account".to_string(),
                    character: None,
                    inventory: None,
                    rejoin: None,
                };
            }
            Err(e) => {
                warn!("load character {} failed: {}", character_id, e);
                return Self::select_character_internal_error();
            }
        };

        let item_rows = match sqlx::query_as::<_, (i64, i64, i32)>(
            "SELECT id, config_id, count FROM inventory_items WHERE character_id = $1 ORDER BY id ASC",
        )
        .bind(character_id)
        .fetch_all(&self.shared.pool)
        .await
        {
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

        *self.selected_character.lock().unwrap() = Some(character.clone());
        self.shared
            .set_selected_character_for_session(self.session_id, character.clone());

        let rejoin = match active_battle {
            Some(active) => match self.rejoin_active_battle(account_id, active).await {
                RejoinOutcome::Rejoined(info) => Some(info),
                RejoinOutcome::Stale | RejoinOutcome::Unavailable => None,
            },
            None => None,
        };

        SelectCharacterResp {
            code: 0,
            message: String::new(),
            character: Some(character),
            inventory: Some(inventory),
            rejoin,
        }
    }

    fn select_character_internal_error() -> SelectCharacterResp {
        SelectCharacterResp {
            code: -1,
            message: "internal server error".to_string(),
            character: None,
            inventory: None,
            rejoin: None,
        }
    }
}

enum CreateOutcome {
    Created(CharacterInfo),
    LimitReached,
}
