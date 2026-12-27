use protocol::types::CharacterInfo;
mod account;

#[cfg(test)]
pub(crate) use account::VerifiedLogin;
mod character;
#[cfg(test)]
mod pg_test_support;
mod profession;
mod progress;
mod story;
mod weapon;

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use protocol::message_map::MessageType;
use tracing::{debug, warn};

use backend_framework::connection_identity::ConnectionIdentity;
#[cfg(test)]
use backend_framework::connection_identity::ConnectionIdentityOwner;
use backend_framework::session_delegate::SessionDelegate;

use crate::game_shared::GameShared;

use crate::account::{AccountPermit, replaced_401};

#[cfg(test)]
mod account_dispatch_tests;
#[cfg(test)]
mod account_pg_tests;

pub(crate) struct PlayerSessionDelegate {
    pub(crate) session_id: u32,
    pub(crate) account_id: Mutex<Option<i64>>,
    pub(crate) selected_character: Mutex<Option<protocol::types::CharacterInfo>>,
    pub(crate) shared: Arc<GameShared>,
    pub(crate) identity: ConnectionIdentity,
    #[cfg(test)]
    identity_owner: Mutex<Option<ConnectionIdentityOwner>>,
    #[cfg(test)]
    handler_entries: AtomicU64,
    #[cfg(test)]
    storage_seam: Mutex<Option<StorageSeam>>,
}

struct CapturedDispatch {
    account: i64,
    session: u32,
    character_id: Option<i64>,
}

#[cfg(test)]
struct StorageSeam {
    accepted: Option<tokio::sync::oneshot::Sender<()>>,
    go: Option<tokio::sync::oneshot::Receiver<()>>,
    done: Option<tokio::sync::oneshot::Sender<()>>,
}

#[cfg(test)]
pub(crate) struct StorageSeamHandles {
    pub accepted: tokio::sync::oneshot::Receiver<()>,
    pub go: tokio::sync::oneshot::Sender<()>,
    pub done: tokio::sync::oneshot::Receiver<()>,
}

/// 只有数据库明确报告事务回滚或约束冲突，才能把 COMMIT 失败视为未提交。
fn failed_commit_status(error: &sqlx::Error) -> protocol::types::CommitStatus {
    use protocol::types::CommitStatus;
    let code = error.as_database_error().and_then(|e| e.code());
    match code.as_deref() {
        Some("40001" | "40P01" | "23502" | "23503" | "23505" | "23514" | "23P01") => CommitStatus::Rejected,
        _ => CommitStatus::Unknown,
    }
}


fn same_selection(c: &CharacterInfo, expected: &CharacterInfo) -> bool {
    c.character_id == expected.character_id
        && c.class_id == expected.class_id
        && c.profession_id == expected.profession_id
        && c.current_weapon_id == expected.current_weapon_id
}

impl PlayerSessionDelegate {
    pub(crate) fn new(
        session_id: u32,
        shared: Arc<GameShared>,
        identity: ConnectionIdentity,
    ) -> Self {
        debug_assert_eq!(identity.session_id(), session_id);
        Self {
            session_id,
            account_id: Mutex::new(None),
            selected_character: Mutex::new(None),
            shared,
            identity,
            #[cfg(test)]
            identity_owner: Mutex::new(None),
            #[cfg(test)]
            handler_entries: AtomicU64::new(0),
            #[cfg(test)]
            storage_seam: Mutex::new(None),
        }
    }

    pub(crate) fn account_id(&self) -> Option<i64> {
        *self.account_id.lock().unwrap()
    }

    pub(crate) fn selected_character(&self) -> Option<protocol::types::CharacterInfo> {
        self.selected_character.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn bind_fixture_identity(&self, owner: ConnectionIdentityOwner) {
        *self.identity_owner.lock().unwrap() = Some(owner);
    }

    #[cfg(test)]
    pub(crate) fn revoke_identity(&self) {
        if let Some(owner) = self.identity_owner.lock().unwrap().as_ref() {
            owner.revoke();
        }
    }

    #[cfg(test)]
    pub(crate) fn handler_entries(&self) -> u64 {
        self.handler_entries.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn install_storage_seam(&self) -> StorageSeamHandles {
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        *self.storage_seam.lock().unwrap() = Some(StorageSeam {
            accepted: Some(accepted_tx),
            go: Some(go_rx),
            done: Some(done_tx),
        });
        StorageSeamHandles {
            accepted: accepted_rx,
            go: go_tx,
            done: done_rx,
        }
    }

    #[cfg(test)]
    async fn run_storage_seam(&self) {
        let seam = self.storage_seam.lock().unwrap().take();
        let Some(mut seam) = seam else {
            return;
        };
        if let Some(accepted) = seam.accepted.take() {
            let _ = accepted.send(());
        }
        if let Some(go) = seam.go.take() {
            let _ = go.await;
        }
        *self.storage_seam.lock().unwrap() = Some(StorageSeam {
            accepted: None,
            go: None,
            done: seam.done.take(),
        });
    }

    #[cfg(test)]
    fn finish_storage_seam(&self) {
        if let Some(mut seam) = self.storage_seam.lock().unwrap().take() {
            if let Some(done) = seam.done.take() {
                let _ = done.send(());
            }
        }
    }

    // 保留其余进度；检查和发布两个镜像必须在同一活会话内完成。
    fn confirm_loadout(
        &self,
        account: i64,
        expected: &CharacterInfo,
        update: impl Fn(&mut CharacterInfo),
    ) -> bool {
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if !self.identity.is_active() || sessions.get(&account) != Some(&self.session_id) {
            return false;
        }
        let mut selected = self.selected_character.lock().unwrap();
        let mut shared = self.shared.account.selected_characters.lock().unwrap();
        let (Some(local), Some(global)) = (selected.as_mut(), shared.get_mut(&self.session_id))
        else {
            return false;
        };
        if expected.current_weapon_id.is_none()
            || !same_selection(local, expected)
            || !same_selection(global, expected)
        {
            return false;
        }
        update(local);
        update(global);
        true
    }

    fn captured_character_id(&self) -> Option<i64> {
        self.selected_character()
            .map(|character| character.character_id)
    }

    pub(crate) fn live_on_this_session(&self, account: i64) -> bool {
        self.identity.is_active()
            && self.shared.account.session_for_player(account) == Some(self.session_id)
    }

    fn dispatch_still_matches(&self, captured: &CapturedDispatch) -> bool {
        self.live_on_this_session(captured.account)
            && self.account_id() == Some(captured.account)
            && self.captured_character_id() == captured.character_id
    }

    fn cleanup_original_if_invalid(&self, captured: &CapturedDispatch) {
        if self.live_on_this_session(captured.account)
            && self.account_id() == Some(captured.account)
        {
            return;
        }
        self.shared
            .cleanup_account_session(captured.account, captured.session);
        if captured.session == self.session_id {
            *self.selected_character.lock().unwrap() = None;
        }
    }

    async fn dispatch_serial(&self, msg: MessageType) -> anyhow::Result<MessageType> {
        let Some(account) = self.account_id() else {
            return self.dispatch_handler(msg, &mut None).await;
        };
        if !self.live_on_this_session(account) {
            return Ok(replaced_401(&msg));
        }
        let captured = CapturedDispatch {
            account,
            session: self.session_id,
            character_id: self.captured_character_id(),
        };
        let mut permit = Some(self.shared.account.account_gate.acquire(account).await);
        if !self.dispatch_still_matches(&captured) {
            self.cleanup_original_if_invalid(&captured);
            return Ok(replaced_401(&msg));
        }
        let resp = self.dispatch_handler(msg, &mut permit).await;
        self.cleanup_original_if_invalid(&captured);
        resp
    }

    async fn dispatch_handler(
        &self,
        msg: MessageType,
        permit: &mut Option<AccountPermit>,
    ) -> anyhow::Result<MessageType> {
        #[cfg(test)]
        self.handler_entries.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        self.run_storage_seam().await;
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
            MessageType::GamePartyLeaveReq(req) => {
                self.handle_party_leave(req, permit).await.into()
            }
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
                self.handle_party_enter_dungeon(req, permit).await.into()
            }
            MessageType::GameEnterSceneReq(req) => self.handle_enter_scene(req).await.into(),
            MessageType::GameLeaveSceneReq(req) => self.handle_leave_scene(req).await.into(),
            MessageType::GameFashionWearReq(req) => self.handle_fashion_wear(req).await.into(),
            MessageType::GameSkillSlotsSyncReq(req) => {
                self.handle_skill_slots_sync(req).await.into()
            }
            MessageType::GamePetSyncReq(req) => self.handle_pet_sync(req).await.into(),
            MessageType::GameProfessionChangeReq(req) => {
                self.handle_profession_change(req).await.into()
            }
            MessageType::GameStoryCompleteReq(req) => self.handle_story_complete(req).await.into(),
            MessageType::GameWeaponSelectReq(req) => self.handle_weapon_select(req).await.into(),
            other => {
                warn!("no request handler for session={}", self.session_id);
                drop(other);
                #[cfg(test)]
                self.finish_storage_seam();
                return Err(anyhow::anyhow!("unhandled message type"));
            }
        };
        #[cfg(test)]
        self.finish_storage_seam();
        Ok(resp)
    }
}

#[async_trait::async_trait]
impl SessionDelegate for PlayerSessionDelegate {
    async fn on_client_request(&self, msg: MessageType) -> anyhow::Result<MessageType> {
        match &msg {
            MessageType::GameLoginReq(_) | MessageType::GameRegisterReq(_) => {
                self.dispatch_handler(msg, &mut None).await
            }
            _ => self.dispatch_serial(msg).await,
        }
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
        // Never await the account gate: an accepted write may still hold the permit.
        if let Some(account_id) = self.account_id()
            && let Some(_permit) = self.shared.account.account_gate.try_acquire(account_id)
        {
            self.shared
                .cleanup_account_session(account_id, self.session_id);
        } else {
            self.shared.clear_session_runtime_state(self.session_id);
        }
    }
}
