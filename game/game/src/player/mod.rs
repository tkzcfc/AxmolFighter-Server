mod account;

pub(crate) use account::{argon2_semaphore, generate_dummy_password_hash};
mod artifact_slot;
mod battle;
mod character;
mod fashion_defaults;
mod party;
mod profession;
mod progress;
mod skill_upgrade;
mod story;
mod town;
pub(crate) use town::town_appearance_from_character;

use std::sync::{Arc, Mutex};

use protocol::message_map::MessageType;
use tracing::{debug, info, warn};

use backend_framework::session_delegate::SessionDelegate;

use crate::game_shared::GameShared;

pub(crate) struct PlayerSessionDelegate {
    pub(crate) session_id: u32,
    pub(crate) account_id: Mutex<Option<i64>>,
    pub(crate) selected_character: Mutex<Option<protocol::types::CharacterInfo>>,
    pub(crate) shared: Arc<GameShared>,
}

impl PlayerSessionDelegate {
    pub(crate) fn new(session_id: u32, shared: Arc<GameShared>) -> Self {
        Self {
            session_id,
            account_id: Mutex::new(None),
            selected_character: Mutex::new(None),
            shared,
        }
    }

    pub(crate) fn account_id(&self) -> Option<i64> {
        *self.account_id.lock().unwrap()
    }

    pub(crate) fn selected_character(&self) -> Option<protocol::types::CharacterInfo> {
        self.selected_character.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl SessionDelegate for PlayerSessionDelegate {
    async fn on_client_request(&self, msg: MessageType) -> anyhow::Result<MessageType> {
        let resp = match msg {
            MessageType::GameLoginReq(req) => self.handle_login(req).await.into(),
            MessageType::GameRegisterReq(req) => self.handle_register(req).await.into(),
            MessageType::GameFetchCharacterListReq(req) => {
                self.handle_fetch_character_list(req).await.into()
            }
            MessageType::GameCreateCharacterReq(req) => {
                self.handle_create_character(req).await.into()
            }
            MessageType::GameSelectCharacterReq(req) => {
                self.handle_select_character(req).await.into()
            }
            MessageType::GameDuelInviteReq(req) => self.handle_duel_invite(req).await.into(),
            MessageType::GameDuelRespondReq(req) => self.handle_duel_respond(req).await.into(),
            MessageType::GamePartyCreateReq(req) => self.handle_party_create(req).await.into(),
            MessageType::GamePartyInviteReq(req) => self.handle_party_invite(req).await.into(),
            MessageType::GamePartyRespondReq(req) => self.handle_party_respond(req).await.into(),
            MessageType::GamePartyLeaveReq(req) => self.handle_party_leave(req).await.into(),
            MessageType::GamePartyKickReq(req) => self.handle_party_kick(req).await.into(),
            MessageType::GamePartyBrowseReq(req) => self.handle_party_browse(req).await.into(),
            MessageType::GamePartyInspectReq(req) => self.handle_party_inspect(req).await.into(),
            MessageType::GamePartyNearbyReq(req) => self.handle_party_nearby(req).await.into(),
            MessageType::GamePartyJoinReq(req) => self.handle_party_join(req).await.into(),
            MessageType::GamePartyJoinRespondReq(req) => {
                self.handle_party_join_respond(req).await.into()
            }
            MessageType::GamePartyTransferCaptainReq(req) => {
                self.handle_party_transfer(req).await.into()
            }
            MessageType::GamePartyEnterDungeonReq(req) => {
                self.handle_party_enter_dungeon(req).await.into()
            }
            MessageType::GameEnterSceneReq(req) => self.handle_enter_scene(req).await.into(),
            MessageType::GameLeaveSceneReq(req) => self.handle_leave_scene(req).await.into(),
            MessageType::GameFashionWearReq(req) => self.handle_fashion_wear(req).await.into(),
            MessageType::GameArmamentSyncReq(req) => self.handle_armament_sync(req).await.into(),
            MessageType::GameSkillSlotsSyncReq(req) => {
                self.handle_skill_slots_sync(req).await.into()
            }
            MessageType::GamePetSyncReq(req) => self.handle_pet_sync(req).await.into(),
            MessageType::GameProfessionChangeReq(req) => {
                self.handle_profession_change(req).await.into()
            }
            MessageType::GameSkillUpgradeReq(req) => self.handle_skill_upgrade(req).await.into(),
            MessageType::GameStoryCompleteReq(req) => self.handle_story_complete(req).await.into(),
            MessageType::GameArtifactSlotSyncReq(req) => {
                self.handle_artifact_slot_sync(req).await.into()
            }
            other => {
                warn!("no request handler for session={}", self.session_id);
                drop(other);
                return Err(anyhow::anyhow!("unhandled message type"));
            }
        };
        Ok(resp)
    }

    async fn on_client_push(&self, msg: MessageType) -> anyhow::Result<()> {
        debug!("unhandled push type session={}", self.session_id);
        drop(msg);
        Ok(())
    }

    async fn on_start(&self) {
        debug!("session {} started", self.session_id);
    }

    async fn on_stop(&self) {
        debug!("session {} stopped", self.session_id);
        // Session-offline is the authoritative disconnect event and preserves the
        // member's party slot. on_stop is later cleanup, never voluntary departure.
        self.shared.clear_session_runtime_state(self.session_id);
        if let Some(account_id) = self.account_id() {
            info!(
                "session {} disconnected, clearing account_id {} from session map",
                self.session_id, account_id
            );
            let mut account_sessions = self.shared.account_sessions.lock().unwrap();
            // 确保只有当前 session 还能持有这个 account_id 时才移除，防止被已登录的新 session 覆盖
            if account_sessions.get(&account_id).copied() == Some(self.session_id) {
                account_sessions.remove(&account_id);
            }
        }
    }
}
