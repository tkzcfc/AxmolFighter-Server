use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use protocol::game::*;
use protocol::message_map::MessageType;
use tokio::sync::{Mutex, OwnedMutexGuard};
#[cfg(test)]
use tokio::sync::Notify;

/// Per-account serialization covers admission, SQL and publication. Party dungeon
/// departure and rollback release it before unbounded retries under transition guards.
#[derive(Clone)]
pub(crate) struct AccountGate {
    inner: Arc<AccountGateInner>,
}

struct AccountGateInner {
    slots: DashMap<i64, Arc<AccountSlot>>,
    #[cfg(test)]
    any_wait: Arc<Notify>,
}

struct AccountSlot {
    mutex: Arc<Mutex<()>>,
    /// Holders plus waiters. Recycle only when this reaches 0.
    participants: AtomicUsize,
    waiting: AtomicUsize,
    #[cfg(test)]
    wait_entered: Arc<Notify>,
}

/// One acquire attempt. Drop always leaves waiting and recycles when last.
struct AccountTicket {
    gate: AccountGate,
    account_id: i64,
    slot: Arc<AccountSlot>,
    waiting: bool,
}

/// Drop releases the mutex first, then the ticket, so a concurrent acquire
/// cannot install a second lock.
pub(crate) struct AccountPermit {
    guard: Option<OwnedMutexGuard<()>>,
    ticket: Option<AccountTicket>,
}

impl Drop for AccountPermit {
    fn drop(&mut self) {
        drop(self.guard.take());
        drop(self.ticket.take());
    }
}

impl Drop for AccountTicket {
    fn drop(&mut self) {
        self.clear_waiting();
        self.gate.unregister(self.account_id, &self.slot);
    }
}

impl AccountTicket {
    fn clear_waiting(&mut self) {
        if self.waiting {
            self.waiting = false;
            self.slot.waiting.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl AccountGate {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(AccountGateInner {
                slots: DashMap::new(),
                #[cfg(test)]
                any_wait: Arc::new(Notify::new()),
            }),
        }
    }

    fn new_slot() -> Arc<AccountSlot> {
        Arc::new(AccountSlot {
            mutex: Arc::new(Mutex::new(())),
            participants: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            #[cfg(test)]
            wait_entered: Arc::new(Notify::new()),
        })
    }

    /// Register a participant under the DashMap entry. While any participant
    /// holds or waits, `or_insert` reuses this mutex instead of creating another.
    fn register_participant(&self, account_id: i64) -> Arc<AccountSlot> {
        let slot = {
            let entry = self
                .inner
                .slots
                .entry(account_id)
                .or_insert_with(Self::new_slot);
            entry.participants.fetch_add(1, Ordering::SeqCst);
            entry.clone()
        };
        slot
    }

    fn begin_wait(&self, account_id: i64) -> AccountTicket {
        let slot = {
            let entry = self
                .inner
                .slots
                .entry(account_id)
                .or_insert_with(Self::new_slot);
            entry.participants.fetch_add(1, Ordering::SeqCst);
            entry.waiting.fetch_add(1, Ordering::SeqCst);
            entry.clone()
        };
        #[cfg(test)]
        {
            slot.wait_entered.notify_waiters();
            self.inner.any_wait.notify_waiters();
        }
        AccountTicket {
            gate: self.clone(),
            account_id,
            slot,
            waiting: true,
        }
    }

    fn unregister(&self, account_id: i64, slot: &Arc<AccountSlot>) {
        if slot.participants.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        self.inner.slots.remove_if(&account_id, |_, current| {
            Arc::ptr_eq(current, slot) && current.participants.load(Ordering::SeqCst) == 0
        });
    }

    pub(crate) async fn acquire(&self, account_id: i64) -> AccountPermit {
        let mut ticket = self.begin_wait(account_id);
        let guard = ticket.slot.mutex.clone().lock_owned().await;
        ticket.clear_waiting();
        AccountPermit {
            guard: Some(guard),
            ticket: Some(ticket),
        }
    }

    /// Non-blocking. `on_stop` uses this so disconnect never waits the gate.
    pub(crate) fn try_acquire(&self, account_id: i64) -> Option<AccountPermit> {
        let slot = self.register_participant(account_id);
        match slot.mutex.clone().try_lock_owned() {
            Ok(guard) => Some(AccountPermit {
                guard: Some(guard),
                ticket: Some(AccountTicket {
                    gate: self.clone(),
                    account_id,
                    slot,
                    waiting: false,
                }),
            }),
            Err(_) => {
                self.unregister(account_id, &slot);
                None
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn waiting_count(&self, account_id: i64) -> usize {
        self.inner
            .slots
            .get(&account_id)
            .map(|slot| slot.waiting.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn has_slot(&self, account_id: i64) -> bool {
        self.inner.slots.contains_key(&account_id)
    }

    #[cfg(test)]
    pub(crate) fn slot_count(&self) -> usize {
        self.inner.slots.len()
    }

    #[cfg(test)]
    pub(crate) fn mutex_addr(&self, account_id: i64) -> Option<usize> {
        self.inner
            .slots
            .get(&account_id)
            .map(|slot| Arc::as_ptr(&slot.mutex) as usize)
    }

    #[cfg(test)]
    fn wait_notify(&self, account_id: i64) -> Arc<Notify> {
        self.inner
            .slots
            .get(&account_id)
            .map(|slot| slot.wait_entered.clone())
            .unwrap_or_else(|| self.inner.any_wait.clone())
    }

    /// Completes when this account has at least `n` gate waiters. No timeout:
    /// pair with `select!` against a JoinHandle so a bypassed gate fails by that
    /// task finishing, not by a wait-probe timeout.
    #[cfg(test)]
    pub(crate) async fn wait_until_n_waiting(&self, account_id: i64, n: usize) {
        loop {
            if self.waiting_count(account_id) >= n {
                return;
            }
            // Register the waiter before rechecking the count so notify_waiters
            // cannot be lost between the check and the await.
            let notify = self.wait_notify(account_id);
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.waiting_count(account_id) >= n {
                return;
            }
            notified.await;
        }
    }

    /// Wait until this account has at least `n` gate waiters. The timeout is a
    /// diagnostic only; it is not a production defect reproduction.
    #[cfg(test)]
    pub(crate) async fn wait_until_waiting(&self, account_id: i64, n: usize) {
        if tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.wait_until_n_waiting(account_id, n),
        )
        .await
        .is_err()
        {
            panic!(
                "diagnostic timeout waiting for account {account_id} waiting_count>={n}, last={}; this timeout is not a production defect reproduction",
                self.waiting_count(account_id)
            );
        }
    }
}

/// Centralized 401 for dispatch rejection after a live session was replaced.
/// Unauthenticated requests do not use this path; they keep handler semantics.
pub(crate) fn replaced_401(msg: &MessageType) -> MessageType {
    const MESSAGE: &str = "session is no longer active";
    match msg {
        MessageType::GameFetchCharacterListReq(_) => FetchCharacterListResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameCreateCharacterReq(_) => CreateCharacterResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameSelectCharacterReq(_) => SelectCharacterResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameDuelInviteReq(_) => DuelInviteResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GameDuelRespondReq(_) => DuelRespondResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GamePartyCreateReq(_) => PartyCreateResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyInviteReq(_) => PartyInviteResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyRespondReq(_) => PartyRespondResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyLeaveReq(_) => PartyLeaveResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyKickReq(_) => PartyKickResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyBrowseReq(_) => PartyBrowseResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyInspectReq(_) => PartyInspectResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyNearbyReq(_) => PartyNearbyResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyJoinReq(_) => PartyJoinResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyJoinRespondReq(_) => PartyJoinRespondResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyTransferCaptainReq(_) => PartyTransferCaptainResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyEnterDungeonReq(_) => PartyEnterDungeonResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameEnterSceneReq(req) => EnterSceneResp {
            code: 401,
            message: MESSAGE.to_string(),
            enter_id: req.enter_id,
            ..Default::default()
        }
        .into(),
        MessageType::GameLeaveSceneReq(_) => LeaveSceneResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameFashionWearReq(_) => FashionWearResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GameArmamentSyncReq(_) => ArmamentSyncResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GameSkillSlotsSyncReq(_) => SkillSlotsSyncResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GamePetSyncReq(_) => PetSyncResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GameProfessionChangeReq(_) => ProfessionChangeResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameSkillUpgradeReq(req) => SkillUpgradeResp {
            code: 401,
            message: MESSAGE.to_string(),
            leaf_id: req.leaf_id,
            ..Default::default()
        }
        .into(),
        MessageType::GameStoryCompleteReq(req) => StoryCompleteResp {
            code: 401,
            message: MESSAGE.to_string(),
            story_id: req.story_id,
            ..Default::default()
        }
        .into(),
        MessageType::GameArtifactSlotSyncReq(_) => ArtifactSlotSyncResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        _ => MessageType::GameCommonErrorResp(CommonErrorResp {
            code: 401,
            message: MESSAGE.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::AccountGate;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn released_account_slot_is_recycled_while_other_account_keeps_unique_lock() {
        let gate = AccountGate::new();
        let permit_a = gate.acquire(1).await;
        let permit_b = gate.acquire(2).await;
        let addr_b = gate.mutex_addr(2).unwrap();
        assert_eq!(gate.slot_count(), 2);
        drop(permit_a);
        assert!(!gate.has_slot(1));
        assert!(gate.has_slot(2));
        assert_eq!(gate.mutex_addr(2), Some(addr_b));
        assert_eq!(gate.slot_count(), 1);
        drop(permit_b);
        assert!(!gate.has_slot(2));
        assert_eq!(gate.slot_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_wait_clears_counter_and_recycles_slot() {
        let gate = AccountGate::new();
        let permit = gate.acquire(7).await;
        let waiter_gate = gate.clone();
        let waiter = tokio::spawn(async move { waiter_gate.acquire(7).await });
        gate.wait_until_waiting(7, 1).await;
        assert_eq!(gate.waiting_count(7), 1);
        assert!(gate.has_slot(7));
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(gate.waiting_count(7), 0);
        assert!(gate.has_slot(7));
        drop(permit);
        assert!(!gate.has_slot(7));
        assert_eq!(gate.slot_count(), 0);
        assert_eq!(gate.waiting_count(7), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_account_holder_and_waiter_share_one_mutex() {
        let gate = AccountGate::new();
        let permit = gate.acquire(3).await;
        let addr = gate.mutex_addr(3).unwrap();
        let waiter_gate = gate.clone();
        let waiter = tokio::spawn(async move { waiter_gate.acquire(3).await });
        gate.wait_until_waiting(3, 1).await;
        assert_eq!(gate.mutex_addr(3), Some(addr));
        assert_eq!(gate.slot_count(), 1);
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(gate.mutex_addr(3), Some(addr));
        drop(permit);
        assert_eq!(gate.slot_count(), 0);
    }
}
