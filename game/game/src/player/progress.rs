use protocol::game::{
    ArmamentSyncReq, ArmamentSyncResp, FashionWearReq, FashionWearResp, PetSyncReq, PetSyncResp,
    SkillSlotsSyncReq, SkillSlotsSyncResp,
};
use protocol::types::FashionInfo;
use tracing::warn;

use super::PlayerSessionDelegate;
use crate::tables::ProfessionId;

mod validation;

impl PlayerSessionDelegate {
    fn require_selected_character_id(&self) -> Result<i64, (i32, String)> {
        // 本地仍有账号与选角时，共享映射里已被替换的会话不能继续写库。
        if self
            .account_id()
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id))
            .is_none()
        {
            return Err((401, "please log in first".to_string()));
        }
        match self.selected_character() {
            Some(c) => Ok(c.character_id),
            None => Err((2, "please select character first".to_string())),
        }
    }

    pub(crate) async fn handle_fashion_wear(&self, req: FashionWearReq) -> FashionWearResp {
        let character_id = match self.require_selected_character_id() {
            Ok(id) => id,
            Err((code, message)) => {
                return FashionWearResp { code, message };
            }
        };
        if let Err((code, message)) = validation::validate_fashion_wear(&req.fashions) {
            return FashionWearResp { code, message };
        }

        // 整表替换：删除与插入在同一事务里，失败时保留原有装扮而不是清空。
        let mut tx = match self.shared.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                warn!("fashion wear begin failed: {}", e);
                return FashionWearResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        };

        if let Err(e) = sqlx::query("DELETE FROM character_fashions WHERE character_id = $1")
            .bind(character_id)
            .execute(&mut *tx)
            .await
        {
            warn!("fashion wear delete failed: {}", e);
            return FashionWearResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        let mut confirmed_fashions = Vec::with_capacity(req.fashions.len());
        for f in &req.fashions {
            let id = match sqlx::query_scalar::<_, i64>(
                "INSERT INTO character_fashions (character_id, config_id, position, worn) \
                 VALUES ($1, $2, $3, $4) RETURNING id",
            )
            .bind(character_id)
            .bind(f.config_id)
            .bind(f.position)
            .bind(f.worn)
            .fetch_one(&mut *tx)
            .await
            {
                Ok(id) => id,
                Err(e) => {
                    warn!("fashion wear insert failed: {}", e);
                    return FashionWearResp {
                        code: -1,
                        message: "internal server error".to_string(),
                    };
                }
            };
            // 整表替换会生成新的实例标识，确认缓存必须使用已持久化的标识。
            confirmed_fashions.push(FashionInfo { id, ..f.clone() });
        }

        if let Err(e) = tx.commit().await {
            warn!("fashion wear commit failed: {}", e);
            return FashionWearResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        self.refresh_selected_character_fashions(character_id, &confirmed_fashions)
            .await;
        self.notify_town_appearance();
        FashionWearResp {
            code: 0,
            message: String::new(),
        }
    }

    async fn refresh_selected_character_fashions(
        &self,
        character_id: i64,
        fashions: &[FashionInfo],
    ) {
        if self
            .account_id()
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id))
            .is_none()
        {
            return;
        }
        let mut guard = self.selected_character.lock().unwrap();
        if let Some(c) = guard.as_mut() {
            if c.character_id == character_id {
                c.fashions = fashions.to_vec();
            }
        }
        if let Some(c) = guard.clone() {
            self.shared
                .set_selected_character_for_session(self.session_id, c);
        }
    }

    pub(crate) async fn handle_armament_sync(&self, req: ArmamentSyncReq) -> ArmamentSyncResp {
        let character_id = match self.require_selected_character_id() {
            Ok(id) => id,
            Err((code, message)) => {
                return ArmamentSyncResp { code, message };
            }
        };
        if let Err((code, message)) =
            validation::validate_armament_sync(&req.armaments, req.appearance_id)
        {
            return ArmamentSyncResp { code, message };
        }
        // require_selected_character_id 已确认当前会话账号仍在线。
        let account_id = self.account_id().unwrap();

        let mut tx = match self.shared.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                warn!("armament sync begin failed: {}", e);
                return ArmamentSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        };

        // 角色行是存档锁点，与槽位保存同一所有权行锁与顺序；槽位引用必须在 DELETE 前读权威表。
        let owned = match sqlx::query_scalar::<_, i64>(
            "SELECT id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
        )
        .bind(character_id)
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(owned) => owned,
            Err(e) => {
                warn!("armament sync lock failed: {}", e);
                return ArmamentSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        };
        if owned.is_none() {
            return ArmamentSyncResp {
                code: 2,
                message: "character not found or not owned by this account".to_string(),
            };
        }

        let referenced = match sqlx::query_scalar::<_, i32>(
            "SELECT armament_id FROM character_artifact_slots WHERE character_id = $1",
        )
        .bind(character_id)
        .fetch_all(&mut *tx)
        .await
        {
            Ok(ids) => ids,
            Err(e) => {
                warn!("armament sync slot refs failed: {}", e);
                return ArmamentSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        };
        if let Err((code, message)) =
            validation::validate_armament_refs_preserved(&req.armaments, &referenced)
        {
            return ArmamentSyncResp { code, message };
        }

        if let Err(e) = sqlx::query("DELETE FROM character_armaments WHERE character_id = $1")
            .bind(character_id)
            .execute(&mut *tx)
            .await
        {
            warn!("armament sync delete failed: {}", e);
            return ArmamentSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        for a in &req.armaments {
            if let Err(e) = sqlx::query(
                "INSERT INTO character_armaments \
                 (character_id, config_id, level, star, grade, skin_id, skill_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(character_id)
            .bind(a.config_id)
            .bind(a.level)
            .bind(a.star)
            .bind(a.grade)
            .bind(a.skin_id)
            .bind(a.skill_id)
            .execute(&mut *tx)
            .await
            {
                warn!("armament sync insert failed: {}", e);
                return ArmamentSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        }

        if let Err(e) = sqlx::query(
            "UPDATE characters SET armament_appearance_id = $2, updated_at = NOW() WHERE id = $1",
        )
        .bind(character_id)
        .bind(req.appearance_id)
        .execute(&mut *tx)
        .await
        {
            warn!("armament appearance update failed: {}", e);
            return ArmamentSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        if let Err(e) = tx.commit().await {
            warn!("armament sync commit failed: {}", e);
            return ArmamentSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        if self
            .account_id()
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id))
            .is_some()
        {
            let mut guard = self.selected_character.lock().unwrap();
            if let Some(c) = guard.as_mut() {
                c.armaments = req.armaments.clone();
                c.armament_appearance_id = req.appearance_id;
            }
            if let Some(c) = guard.clone() {
                self.shared
                    .set_selected_character_for_session(self.session_id, c);
            }
        }

        self.notify_town_appearance();

        ArmamentSyncResp {
            code: 0,
            message: String::new(),
        }
    }

    pub(crate) async fn handle_skill_slots_sync(
        &self,
        req: SkillSlotsSyncReq,
    ) -> SkillSlotsSyncResp {
        let character_id = match self.require_selected_character_id() {
            Ok(id) => id,
            Err((code, message)) => {
                return SkillSlotsSyncResp { code, message };
            }
        };

        let Some(account_id) = self.account_id() else {
            return SkillSlotsSyncResp {
                code: 401,
                message: "please log in first".to_string(),
            };
        };
        let Some(_transition) = self.shared.try_begin_transition(&[self.session_id]) else {
            return SkillSlotsSyncResp {
                code: 409,
                message: "scene transition in progress".to_string(),
            };
        };
        if self.shared.session_in_battle(self.session_id)
            || self.shared.active_battle_for_player(account_id).is_some()
        {
            return SkillSlotsSyncResp {
                code: 405,
                message: "player is in battle".to_string(),
            };
        }

        // 条目是否学会、是否主动由 battle 服建房时校验；这里校验栏位覆盖、重复与空栏位。
        if let Err(err) = self.shared.tables.validate_hotbar(&req.slots) {
            return SkillSlotsSyncResp {
                code: err.code(),
                message: err.message().to_string(),
            };
        }

        let mut tx = match self.shared.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                warn!("skill slots sync begin failed: {}", e);
                return SkillSlotsSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        };

        let current = match sqlx::query_as::<_, (i32, i32)>(
            "SELECT class_id, profession_id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE",
        )
        .bind(character_id)
        .bind(account_id)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(Some(row)) => row,
            Ok(None) => {
                return SkillSlotsSyncResp { code: 2, message: "character not found or not owned by this account".to_string() };
            }
            Err(e) => {
                warn!("skill slots profession query failed: {}", e);
                return SkillSlotsSyncResp { code: -1, message: "internal server error".to_string() };
            }
        };
        if current.1 != req.profession_id
            || self
                .shared
                .tables
                .validate_profession(
                    crate::tables::CharacterClassId(current.0),
                    ProfessionId(current.1),
                )
                .is_err()
        {
            return SkillSlotsSyncResp {
                code: 8,
                message: "profession changed; reload character".to_string(),
            };
        }

        if let Err(e) = sqlx::query("DELETE FROM character_skill_slots WHERE character_id = $1")
            .bind(character_id)
            .execute(&mut *tx)
            .await
        {
            warn!("skill slots delete failed: {}", e);
            return SkillSlotsSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        for s in &req.slots {
            if let Err(e) = sqlx::query(
                "INSERT INTO character_skill_slots (character_id, slot, leaf_id) VALUES ($1, $2, $3)",
            )
            .bind(character_id)
            .bind(s.slot)
            .bind(s.leaf_id)
            .execute(&mut *tx)
            .await
            {
                warn!("skill slots insert failed: {}", e);
                return SkillSlotsSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        }

        if let Err(e) = tx.commit().await {
            warn!("skill slots commit failed: {}", e);
            return SkillSlotsSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        if self.shared.session_for_player(account_id) == Some(self.session_id) {
            let mut guard = self.selected_character.lock().unwrap();
            if let Some(c) = guard.as_mut() {
                c.skill_slots = req.slots.clone();
            }
            if let Some(c) = guard.clone() {
                self.shared
                    .set_selected_character_for_session(self.session_id, c);
            }
        }

        SkillSlotsSyncResp {
            code: 0,
            message: String::new(),
        }
    }

    pub(crate) async fn handle_pet_sync(&self, req: PetSyncReq) -> PetSyncResp {
        let character_id = match self.require_selected_character_id() {
            Ok(id) => id,
            Err((code, message)) => {
                return PetSyncResp { code, message };
            }
        };
        if let Err((code, message)) = validation::validate_pet_sync(&req.pets, req.active_pet_id) {
            return PetSyncResp { code, message };
        }

        let mut tx = match self.shared.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                warn!("pet sync begin failed: {}", e);
                return PetSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        };

        if let Err(e) = sqlx::query("DELETE FROM character_pets WHERE character_id = $1")
            .bind(character_id)
            .execute(&mut *tx)
            .await
        {
            warn!("pet sync delete failed: {}", e);
            return PetSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        for p in &req.pets {
            if let Err(e) = sqlx::query(
                "INSERT INTO character_pets (character_id, config_id, level, star) VALUES ($1, $2, $3, $4)",
            )
            .bind(character_id)
            .bind(p.config_id)
            .bind(p.level)
            .bind(p.star)
            .execute(&mut *tx)
            .await
            {
                warn!("pet sync insert failed: {}", e);
                return PetSyncResp {
                    code: -1,
                    message: "internal server error".to_string(),
                };
            }
        }

        if let Err(e) = sqlx::query(
            "UPDATE characters SET active_pet_id = $2, updated_at = NOW() WHERE id = $1",
        )
        .bind(character_id)
        .bind(req.active_pet_id)
        .execute(&mut *tx)
        .await
        {
            warn!("active pet update failed: {}", e);
            return PetSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        if let Err(e) = tx.commit().await {
            warn!("pet sync commit failed: {}", e);
            return PetSyncResp {
                code: -1,
                message: "internal server error".to_string(),
            };
        }

        if self
            .account_id()
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id))
            .is_some()
        {
            let mut guard = self.selected_character.lock().unwrap();
            if let Some(c) = guard.as_mut() {
                c.pets = req.pets.clone();
                c.active_pet_id = req.active_pet_id;
            }
            if let Some(c) = guard.clone() {
                self.shared
                    .set_selected_character_for_session(self.session_id, c);
            }
        }

        self.notify_town_appearance();

        PetSyncResp {
            code: 0,
            message: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use backend_framework::connection_identity::ConnectionIdentity;
    use backend_framework::service_id::SERVICE_ID_GAME;
    use backend_framework::session::BackendSession;
    use protocol::types::{ArmamentInfo, CharacterInfo, FashionInfo, PetInfo, SkillSlotInfo};
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::game_shared::GameShared;

    async fn delegate() -> PlayerSessionDelegate {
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
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        *player.selected_character.lock().unwrap() = Some(CharacterInfo {
            character_id: 11,
            class_id: 1,
            profession_id: 12,
            ..Default::default()
        });
        player
    }

    fn fashion_req() -> FashionWearReq {
        FashionWearReq {
            fashions: Vec::new(),
        }
    }

    fn armament_req() -> ArmamentSyncReq {
        ArmamentSyncReq {
            armaments: Vec::new(),
            appearance_id: 0,
        }
    }

    fn pet_req() -> PetSyncReq {
        PetSyncReq {
            pets: Vec::new(),
            active_pet_id: 0,
        }
    }

    fn slots_req(slots: Vec<SkillSlotInfo>) -> SkillSlotsSyncReq {
        SkillSlotsSyncReq {
            slots,
            profession_id: 12,
        }
    }

    fn covered_slots() -> Vec<SkillSlotInfo> {
        vec![
            SkillSlotInfo {
                slot: 1,
                leaf_id: 0,
            },
            SkillSlotInfo {
                slot: 2,
                leaf_id: 1200,
            },
            SkillSlotInfo {
                slot: 3,
                leaf_id: 0,
            },
        ]
    }

    #[tokio::test]
    async fn progress_sync_rejects_replaced_session_before_database() {
        let player = delegate().await;
        player
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 99);

        assert_eq!(player.handle_fashion_wear(fashion_req()).await.code, 401);
        assert_eq!(player.handle_armament_sync(armament_req()).await.code, 401);
        assert_eq!(player.handle_pet_sync(pet_req()).await.code, 401);
        assert_eq!(
            player.handle_skill_slots_sync(slots_req(covered_slots())).await.code,
            401
        );
    }

    #[tokio::test]
    async fn progress_sync_keeps_unselected_character_and_hotbar_errors_on_live_session() {
        let player = delegate().await;
        *player.account_id.lock().unwrap() = None;
        assert_eq!(player.handle_fashion_wear(fashion_req()).await.code, 401);
        *player.account_id.lock().unwrap() = Some(100);
        *player.selected_character.lock().unwrap() = None;
        assert_eq!(player.handle_fashion_wear(fashion_req()).await.code, 2);
        assert_eq!(player.handle_armament_sync(armament_req()).await.code, 2);
        assert_eq!(player.handle_pet_sync(pet_req()).await.code, 2);
        assert_eq!(
            player.handle_skill_slots_sync(slots_req(Vec::new())).await.code,
            2
        );

        *player.selected_character.lock().unwrap() = Some(CharacterInfo {
            character_id: 11,
            class_id: 1,
            profession_id: 12,
            ..Default::default()
        });
        let hotbar = player.handle_skill_slots_sync(slots_req(Vec::new())).await;
        assert_eq!(
            (hotbar.code, hotbar.message.as_str()),
            (7, "hotbar must cover every slot")
        );

        let fashion = player.handle_fashion_wear(fashion_req()).await;
        assert_eq!(
            (fashion.code, fashion.message.as_str()),
            (-1, "internal server error")
        );
        let armament = player.handle_armament_sync(armament_req()).await;
        assert_eq!(
            (armament.code, armament.message.as_str()),
            (-1, "internal server error")
        );
        let pet = player.handle_pet_sync(pet_req()).await;
        assert_eq!((pet.code, pet.message.as_str()), (-1, "internal server error"));
        let slots = player.handle_skill_slots_sync(slots_req(covered_slots())).await;
        assert_eq!(
            (slots.code, slots.message.as_str()),
            (-1, "internal server error")
        );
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
        {
            let mut guard = player.selected_character.lock().unwrap();
            guard.as_mut().unwrap().fashions = vec![original.clone()];
        }
        player
            .shared
            .set_selected_character_for_session(42, player.selected_character().unwrap());
        player
            .shared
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
        player
            .refresh_selected_character_fashions(11, &[incoming.clone()])
            .await;
        assert_eq!(
            player.selected_character().unwrap().fashions,
            vec![original.clone()]
        );
        assert_eq!(
            player.shared.character_for_session(42).unwrap().fashions,
            vec![original]
        );

        player
            .shared
            .account_sessions
            .lock()
            .unwrap()
            .insert(100, 42);
        player
            .refresh_selected_character_fashions(11, &[incoming.clone()])
            .await;
        assert_eq!(player.selected_character().unwrap().fashions, vec![incoming]);
    }

    #[tokio::test]
    async fn progress_sync_rejects_invalid_input_before_database_without_cache_or_town_side_effects() {
        let player = delegate().await;
        let original_fashion = FashionInfo {
            config_id: 1,
            position: 2,
            worn: true,
            ..Default::default()
        };
        let original_armament = ArmamentInfo {
            config_id: 7,
            level: 1,
            star: 0,
            grade: 0,
            skin_id: 0,
            skill_id: 0,
        };
        let original_pet = PetInfo {
            config_id: 3,
            level: 1,
            star: 0,
        };
        {
            let mut guard = player.selected_character.lock().unwrap();
            let character = guard.as_mut().unwrap();
            character.fashions = vec![original_fashion.clone()];
            character.armaments = vec![original_armament.clone()];
            character.armament_appearance_id = 7;
            character.pets = vec![original_pet.clone()];
            character.active_pet_id = 3;
        }
        player
            .shared
            .set_selected_character_for_session(42, player.selected_character().unwrap());
        player.shared.bind_town_session(42, 7);
        let (sender, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        player.shared.session.set_gateway_tx(sender);

        let fashion = player
            .handle_fashion_wear(FashionWearReq {
                fashions: vec![FashionInfo {
                    config_id: 0,
                    position: 2,
                    worn: true,
                    ..Default::default()
                }],
            })
            .await;
        assert_eq!(
            (fashion.code, fashion.message.as_str()),
            (3, "fashion config_id must be positive")
        );
        let armament = player
            .handle_armament_sync(ArmamentSyncReq {
                armaments: vec![ArmamentInfo {
                    config_id: 8,
                    level: 0,
                    star: 0,
                    grade: 0,
                    skin_id: 0,
                    skill_id: 0,
                }],
                appearance_id: 0,
            })
            .await;
        assert_eq!(
            (armament.code, armament.message.as_str()),
            (3, "armament level is below 1")
        );
        let pet = player
            .handle_pet_sync(PetSyncReq {
                pets: vec![PetInfo {
                    config_id: -1,
                    level: 1,
                    star: 0,
                }],
                active_pet_id: 0,
            })
            .await;
        assert_eq!(
            (pet.code, pet.message.as_str()),
            (3, "pet config_id must be positive")
        );

        let cached = player.selected_character().unwrap();
        assert_eq!(cached.fashions, vec![original_fashion.clone()]);
        assert_eq!(cached.armaments, vec![original_armament.clone()]);
        assert_eq!(cached.armament_appearance_id, 7);
        assert_eq!(cached.pets, vec![original_pet.clone()]);
        assert_eq!(cached.active_pet_id, 3);
        let shared = player.shared.character_for_session(42).unwrap();
        assert_eq!(shared.fashions, vec![original_fashion]);
        assert_eq!(shared.armaments, vec![original_armament]);
        assert_eq!(shared.armament_appearance_id, 7);
        assert_eq!(shared.pets, vec![original_pet]);
        assert_eq!(shared.active_pet_id, 3);
        assert_eq!(
            gateway_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );

        // Empty collections remain valid preflight and still hit PoolClosed at begin.
        assert_eq!(
            (
                player.handle_fashion_wear(fashion_req()).await.code,
                player.handle_armament_sync(armament_req()).await.code,
                player.handle_pet_sync(pet_req()).await.code
            ),
            (-1, -1, -1)
        );
        assert_eq!(
            gateway_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );
    }
}
