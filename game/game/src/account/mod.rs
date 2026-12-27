use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::Semaphore;

mod auth;
mod gate;
mod login_order;
pub(crate) use login_order::{LoginAttempt, LoginOrders};
mod replaced;

pub(crate) use auth::{
    argon2_semaphore, generate_dummy_password_hash, hash_password, validate_credentials,
    verify_password,
};
pub(crate) use gate::{AccountGate, AccountPermit};
pub(crate) use replaced::replaced_401;

pub(crate) struct AccountRuntime {
    pub(crate) account_sessions: Mutex<HashMap<i64, u32>>,
    pub(crate) login_orders: LoginOrders,
    pub(crate) account_gate: AccountGate,
    session_transitions: Mutex<HashMap<u32, Arc<()>>>,
    pub(crate) selected_characters: Mutex<HashMap<u32, protocol::types::CharacterInfo>>,
    pub(crate) dummy_password_hash: String,
    pub(crate) argon2_limiter: Semaphore,
}

impl AccountRuntime {
    pub(crate) fn new() -> Self {
        Self {
            account_sessions: Mutex::new(HashMap::new()),
            login_orders: LoginOrders::default(),
            account_gate: AccountGate::new(),
            session_transitions: Mutex::new(HashMap::new()),
            selected_characters: Mutex::new(HashMap::new()),
            dummy_password_hash: generate_dummy_password_hash(),
            argon2_limiter: argon2_semaphore(),
        }
    }

    /// 原子地占用一组会话的切换权；任一会话已在切换中则全部不占用并返回 None。
    pub(crate) fn try_begin_transition(&self, sessions: &[u32]) -> Option<TransitionGuard<'_>> {
        let mut busy = self.session_transitions.lock().unwrap();
        if sessions.iter().any(|sid| busy.contains_key(sid)) {
            return None;
        }
        let owner = Arc::new(());
        busy.extend(sessions.iter().copied().map(|sid| (sid, owner.clone())));
        Some(TransitionGuard {
            runtime: self,
            sessions: sessions.to_vec(),
            owner,
        })
    }

    pub(crate) fn clear_session_transitions(&self) {
        self.session_transitions.lock().unwrap().clear();
    }

    #[cfg(test)]
    pub(crate) fn session_transitions_empty(&self) -> bool {
        self.session_transitions.lock().unwrap().is_empty()
    }

    pub(crate) fn session_for_player(&self, player_id: i64) -> Option<u32> {
        self.account_sessions
            .lock()
            .unwrap()
            .get(&player_id)
            .copied()
    }

    pub(crate) fn set_selected_character_for_session(
        &self,
        session_id: u32,
        character: protocol::types::CharacterInfo,
    ) {
        self.selected_characters
            .lock()
            .unwrap()
            .insert(session_id, character);
    }

    pub(crate) fn character_for_session(
        &self,
        session_id: u32,
    ) -> Option<protocol::types::CharacterInfo> {
        self.selected_characters
            .lock()
            .unwrap()
            .get(&session_id)
            .cloned()
    }
}

/// 会话处于场景切换（进出城镇 / 进入决斗）期间持有；同一会话的切换互斥，
/// 防止并发请求把会话同时送进城镇和战斗。drop 时释放。
pub(crate) struct TransitionGuard<'a> {
    runtime: &'a AccountRuntime,
    sessions: Vec<u32>,
    owner: Arc<()>,
}

impl Drop for TransitionGuard<'_> {
    fn drop(&mut self) {
        let mut busy = self.runtime.session_transitions.lock().unwrap();
        for sid in &self.sessions {
            if busy
                .get(sid)
                .is_some_and(|owner| Arc::ptr_eq(owner, &self.owner))
            {
                busy.remove(sid);
            }
        }
    }
}
