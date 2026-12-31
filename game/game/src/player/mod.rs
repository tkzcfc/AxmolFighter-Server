use crate::account::{SelectedCharacter, SelectionRef, Selections};
mod account;

#[cfg(test)]
pub(crate) use account::VerifiedLogin;
pub(crate) mod character;
mod experience;
mod growth;
pub(crate) use growth::SelectionPin;
#[cfg(test)]
pub(crate) use growth::fixtures::IndependentRead;
mod loadout;
pub(crate) mod mainline;
mod mainline_persistence;
pub(crate) mod phase_one_projection {
    pub(crate) use super::mainline_persistence::phase_one::{
        Projection, Publication, effective_history, stage_clear, stage_experience, stage_seal,
    };
    pub(crate) mod first_clear {
        #[allow(unused_imports)] // No serial-history authority is installed.
        pub(crate) use super::super::mainline_persistence::phase_one::first_clear::{
            FirstClearStore, SerialHistory,
        };
    }
}
#[cfg(test)]
pub(crate) use mainline_persistence::phase_one::first_clear::exchange_earliest;
mod mainline_wire;
pub(crate) use mainline_wire::publication::Authority as MainlineAuthority;
#[cfg(test)]
pub(crate) use mainline_wire::publication::Original as MainlineOriginal;
#[cfg(test)]
pub(crate) use mainline_persistence::{OperationId, StoredReceipt};
#[cfg(test)]
mod pg_test_support;
mod profession;
mod progress;
mod reward;
mod story;
mod weapon;

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use protocol::message_map::MessageType;
use protocol::types::CommitStatus;
use tracing::{debug, warn};

use backend_framework::connection_identity::ConnectionIdentity;
#[cfg(test)]
use backend_framework::connection_identity::ConnectionIdentityOwner;
use backend_framework::session_delegate::SessionDelegate;

use crate::game_shared::GameShared;

use crate::account::{AccountPermit, replaced_401};
use progress::WriteFailure;

#[cfg(test)]
mod account_dispatch_tests;
#[cfg(test)]
mod account_pg_tests;

pub(crate) struct PlayerSessionDelegate {
    pub(crate) session_id: u32,
    pub(crate) account_id: Mutex<Option<i64>>,
    pub(crate) shared: Arc<GameShared>,
    pub(crate) identity: ConnectionIdentity,
    mainline_dispatch: mainline_wire::Dispatch,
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
    selection: Option<SelectionRef>,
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

struct CommitMessages {
    operation: &'static str,
    rolled_back: &'static str,
    unknown: &'static str,
    needs_reload: &'static str,
}

/// 只有数据库明确报告事务回滚或约束冲突，才能把 COMMIT 失败视为未提交。
fn failed_commit_status(error: &sqlx::Error) -> CommitStatus {
    let code = error.as_database_error().and_then(|e| e.code());
    match code.as_deref() {
        Some("40001" | "40P01" | "23502" | "23503" | "23505" | "23514" | "23P01") => {
            CommitStatus::Rejected
        }
        _ => CommitStatus::Unknown,
    }
}

impl PlayerSessionDelegate {
    pub(crate) fn new(
        session_id: u32,
        shared: Arc<GameShared>,
        identity: ConnectionIdentity,
    ) -> Self {
        debug_assert_eq!(identity.session_id(), session_id);
        let mainline_dispatch = mainline_wire::Dispatch::for_host(&shared);
        Self {
            session_id,
            account_id: Mutex::new(None),
            shared,
            identity,
            mainline_dispatch,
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

    pub(crate) fn selected_character(&self) -> Option<Arc<SelectedCharacter>> {
        self.ready_selection().map(|(_, value)| value)
    }

    fn ready_selection(&self) -> Option<(SelectionRef, Arc<SelectedCharacter>)> {
        let player_id = self.account_id()?;
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if !self.identity.is_active() || sessions.get(&player_id) != Some(&self.session_id) {
            return None;
        }
        let selections = self.shared.account.selections.lock().unwrap();
        let (identity, value) = selections.ready(self.session_id)?;
        (identity.player_id == player_id).then(|| (identity, Arc::clone(value)))
    }

    /// 只用当前绑定确定账号和角色，请求中的角色号仅用来拒绝过期命令。
    fn write_selection(
        &self,
        character_id: i64,
    ) -> Result<(SelectionRef, Arc<SelectedCharacter>), (i32, &'static str)> {
        if !self
            .account_id()
            .is_some_and(|id| self.live_on_this_session(id))
        {
            return Err((401, "please log in first"));
        }
        let (expected, selected) = self
            .ready_selection()
            .ok_or((2, "please select character first"))?;
        if expected.character_id != character_id {
            return Err((2, "selected character mismatch"));
        }
        Ok((expected, selected))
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

    fn with_live_selection(
        &self,
        expected: SelectionRef,
        commit: impl FnOnce(&mut Selections) -> bool,
    ) -> bool {
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if expected.session_id != self.session_id
            || !self.identity.is_active()
            || self.account_id() != Some(expected.player_id)
            || sessions.get(&expected.player_id) != Some(&self.session_id)
        {
            return false;
        }
        commit(&mut self.shared.account.selections.lock().unwrap())
    }

    fn confirm_selection(
        &self,
        expected: SelectionRef,
        original: &Arc<SelectedCharacter>,
        update: impl FnOnce(&mut SelectedCharacter),
    ) -> bool {
        self.with_live_selection(expected, |records| {
            records.confirm(expected, original, update)
        })
    }

    /// 只允许写入收尾在原账号许可内修复。读请求不能解封待核对记录。
    async fn reload_selection(&self, expected: SelectionRef) -> bool {
        self.reload_selection_from(expected, async {
            self.shared.load_character_snapshot(
                expected.player_id,
                expected.character_id,
                crate::game_shared::SnapshotLoad::ReadOnly,
            ).await.ok().flatten()
        }).await
    }

    #[cfg(test)]
    pub(crate) async fn reload_selection_fixture(
        &self, expected: SelectionRef, snapshot: protocol::types::CharacterSnapshot,
    ) -> bool {
        self.reload_selection_from(expected, std::future::ready(Some(snapshot))).await
    }

    async fn reload_selection_from(
        &self, expected: SelectionRef,
        load: impl Future<Output = Option<protocol::types::CharacterSnapshot>>,
    ) -> bool {
        // Ready -> NeedsReload is exclusive. An existing mainline freeze cannot
        // be claimed here, even when the SQL row is already visible.
        if !self.with_live_selection(expected, |records| records.require_reload(expected)) {
            return false;
        }
        let Some(snapshot) = load.await else { return false };
        if !self.mainline_snapshot_publishable(expected.player_id, expected.character_id, &snapshot).await {
            return false;
        }
        self.with_live_selection(expected, |records| records.restore(expected, snapshot))
    }

    /// 确认必须包含原选角和业务投影。提交不明或投影失配时只重读一次，
    /// 即使恢复成功也不能把原写入答成成功，或重发写入。
    async fn finish_character_write(
        &self,
        expected: SelectionRef,
        commit: Result<(), sqlx::Error>,
        messages: CommitMessages,
        confirm: impl FnOnce() -> bool,
        after_reload: impl FnOnce(),
    ) -> Result<(), WriteFailure> {
        let (status, message) = match commit {
            Ok(()) if confirm() => return Ok(()),
            Ok(()) => (CommitStatus::CommittedNeedsReload, messages.needs_reload),
            Err(error) => {
                warn!("{} commit failed: {error}", messages.operation);
                if failed_commit_status(&error) == CommitStatus::Rejected {
                    return Err(WriteFailure::reject(-1, messages.rolled_back));
                }
                (CommitStatus::Unknown, messages.unknown)
            }
        };
        if self.reload_selection(expected).await {
            after_reload();
        }
        Err(WriteFailure {
            code: 409,
            message,
            status,
        })
    }

    fn captured_selection(&self) -> Option<SelectionRef> {
        self.shared
            .account
            .selection_ref_for_session(self.session_id)
    }

    pub(crate) fn live_on_this_session(&self, account: i64) -> bool {
        self.identity.is_active()
            && self.shared.account.session_for_player(account) == Some(self.session_id)
    }

    fn dispatch_still_matches(&self, captured: &CapturedDispatch) -> bool {
        self.live_on_this_session(captured.account)
            && self.account_id() == Some(captured.account)
            && self.captured_selection() == captured.selection
    }

    fn cleanup_original_if_invalid(&self, captured: &CapturedDispatch) {
        if self.live_on_this_session(captured.account)
            && self.account_id() == Some(captured.account)
        {
            return;
        }
        self.shared
            .cleanup_account_session(captured.account, captured.session);
    }

    async fn dispatch_serial(&self, msg: MessageType) -> anyhow::Result<MessageType> {
        let Some(account) = self.account_id() else {
            return self.dispatch_handler(msg, &mut None).await;
        };
        if !self.live_on_this_session(account) {
            return Ok(self.replaced_response(&msg));
        }
        let captured = CapturedDispatch {
            account,
            session: self.session_id,
            selection: self.captured_selection(),
        };
        let mut permit = Some(self.shared.account.account_gate.acquire(account).await);
        if !self.dispatch_still_matches(&captured) {
            self.cleanup_original_if_invalid(&captured);
            return Ok(self.replaced_response(&msg));
        }
        let resp = self.dispatch_handler(msg, &mut permit).await;
        self.cleanup_original_if_invalid(&captured);
        resp
    }

    fn replaced_response(&self, msg: &MessageType) -> MessageType {
        let mut response = replaced_401(msg);
        if let MessageType::GameMainlineQueryResp(query) = &mut response
            && query.operation_id.is_none()
        {
            query.rule_version = self.shared.tables.mainline().rule_version().0.get();
        }
        response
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
            MessageType::GameReadSelectedCharacterReq(req) => {
                self.handle_read_selected_character(req).await.into()
            }
            MessageType::GameFinishPrologueReq(req) => self.handle_finish_prologue(req).await.into(),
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
            MessageType::GameMainlineQueryReq(req) => {
                self.handle_mainline_query(permit.as_ref(), req).await.into()
            }
            MessageType::GameMainlineWriteReq(req) => {
                self.handle_mainline_write(permit.as_ref(), req).await.into()
            }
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
