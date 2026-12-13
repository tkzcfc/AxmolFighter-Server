mod dispatch;
mod lifecycle;
mod transport;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use dashmap::DashMap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use self::lifecycle::SessionLifecycle;
use crate::codec::BackendFrame;
use crate::connection_identity::ConnectionIdentity;
use crate::delegate::BackendDelegate;
use crate::gateway_client::GatewaySender;
use crate::rpc::RpcManager;
use crate::server_source::ServerSource;
use crate::service_id::{SERVICE_ID_GAME, SERVICE_ID_TOWN};

struct ServerWork {
    source: ServerSource,
    inner: BackendFrame,
    generation: u64,
    game_lifetime: Option<Weak<()>>,
}

tokio::task_local! {
    static TOWN_GAME_LIFETIME: (u32, Weak<()>);
}

/// Check inside the same scene lock used by offline cleanup. Only the dispatcher scopes
/// Game-to-Town work, and Town handles it directly without spawning child tasks.
pub fn town_game_work_is_current() -> bool {
    TOWN_GAME_LIFETIME
        .try_with(|(_, token)| token.strong_count() != 0)
        .unwrap_or(true)
}

struct SessionHandle {
    client_tx: mpsc::Sender<BackendFrame>,
    cancel_token: CancellationToken,
    identity: ConnectionIdentity,
    generation: u64,
}

#[cfg(test)]
struct HoldPair {
    enter: Arc<std::sync::Barrier>,
    exit: Arc<std::sync::Barrier>,
}

#[cfg(test)]
pub(crate) struct GenerationHold {
    pub enter: Arc<std::sync::Barrier>,
    pub exit: Arc<std::sync::Barrier>,
}

/// 网关读循环与各业务任务共享同一个会话入口。
pub struct BackendSession {
    gateway_tx: Mutex<Option<GatewaySender>>,
    rpc: RpcManager,
    delegate: OnceLock<Arc<dyn BackendDelegate>>,
    service_id: u32,
    instance_id: u32,
    self_weak: OnceLock<Weak<Self>>,
    /// 当前代的 mailbox / cancel。尾部 generation 链与 JoinSet 分开。
    sessions: DashMap<u32, SessionHandle>,
    lifecycle: SessionLifecycle,
    /// 服务间消息分发通道。每条消息携带入队时的网关连接代次。
    server_dispatch_tx: OnceLock<mpsc::UnboundedSender<ServerWork>>,
    /// Town owns the only strong reference per sending Game instance. Queued work cannot extend it.
    town_game_lifetimes: Mutex<HashMap<u32, Arc<()>>>,
    /// 网关连接代次：断开/重连时递增，用于丢弃旧连接遗留的排队消息。
    gateway_generation: AtomicU64,
    #[cfg(test)]
    waiting_tx: Mutex<Option<mpsc::UnboundedSender<(u32, u64)>>>,
    #[cfg(test)]
    completed_tx: Mutex<Option<mpsc::UnboundedSender<(u32, u64)>>>,
    #[cfg(test)]
    test_events: Mutex<Vec<&'static str>>,
    #[cfg(test)]
    admission_hold: Mutex<Option<HoldPair>>,
    #[cfg(test)]
    complete_hold: Mutex<Option<HoldPair>>,
}

impl BackendSession {
    pub fn new(service_id: u32, instance_id: u32) -> Arc<Self> {
        Arc::new_cyclic(|weak| {
            let s = Self {
                gateway_tx: Mutex::new(None),
                rpc: RpcManager::new(),
                delegate: OnceLock::new(),
                service_id,
                instance_id,
                self_weak: OnceLock::new(),
                sessions: DashMap::new(),
                lifecycle: SessionLifecycle::new(),
                server_dispatch_tx: OnceLock::new(),
                town_game_lifetimes: Mutex::new(HashMap::new()),
                gateway_generation: AtomicU64::new(0),
                #[cfg(test)]
                waiting_tx: Mutex::new(None),
                #[cfg(test)]
                completed_tx: Mutex::new(None),
                #[cfg(test)]
                test_events: Mutex::new(Vec::new()),
                #[cfg(test)]
                admission_hold: Mutex::new(None),
                #[cfg(test)]
                complete_hold: Mutex::new(None),
            };
            s.self_weak.set(weak.clone()).ok();
            s
        })
    }

    fn capture_game_lifetime(&self, source: ServerSource) -> Option<Weak<()>> {
        if self.service_id != SERVICE_ID_TOWN || source.service_id != SERVICE_ID_GAME {
            return None;
        }
        let mut games = self.town_game_lifetimes.lock().unwrap();
        Some(Arc::downgrade(
            games.entry(source.instance_id as u32).or_default(),
        ))
    }

    fn revoke_game_lifetime(&self, service_id: u32, instance_id: u32) {
        if self.service_id == SERVICE_ID_TOWN && service_id == SERVICE_ID_GAME {
            // The gateway orders Offline before re-registration. A forwarded frame can be
            // the first observation of a Game that was already online when Town connected.
            self.town_game_lifetimes
                .lock()
                .unwrap()
                .remove(&instance_id);
        }
    }

    fn arc_self(&self) -> Arc<Self> {
        self.self_weak.get().unwrap().upgrade().unwrap()
    }

    pub fn set_delegate(&self, delegate: Arc<dyn BackendDelegate>) {
        let _ = self.delegate.set(delegate);
    }

    pub(crate) fn delegate(&self) -> Option<&Arc<dyn BackendDelegate>> {
        self.delegate.get()
    }
}

#[cfg(test)]
impl BackendSession {
    fn emit_waiting(&self, sid: u32, generation: u64) {
        if let Some(tx) = self.waiting_tx.lock().unwrap().as_ref() {
            let _ = tx.send((sid, generation));
        }
    }

    pub(crate) fn subscribe_generation_waiting(&self) -> mpsc::UnboundedReceiver<(u32, u64)> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.waiting_tx.lock().unwrap() = Some(tx);
        rx
    }

    fn emit_completed(&self, sid: u32, generation: u64) {
        if let Some(tx) = self.completed_tx.lock().unwrap().as_ref() {
            let _ = tx.send((sid, generation));
        }
    }

    pub(crate) fn subscribe_generation_completed(&self) -> mpsc::UnboundedReceiver<(u32, u64)> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.completed_tx.lock().unwrap() = Some(tx);
        rx
    }

    fn record_test_event(&self, event: &'static str) {
        self.test_events.lock().unwrap().push(event);
    }

    pub(crate) fn test_events(&self) -> Vec<&'static str> {
        self.test_events.lock().unwrap().clone()
    }

    pub(crate) fn active_session_count(&self) -> usize {
        self.sessions.len()
    }

    pub(crate) fn hold_next_admission(&self) -> GenerationHold {
        Self::arm_hold(&self.admission_hold)
    }

    pub(crate) fn hold_next_complete(&self) -> GenerationHold {
        Self::arm_hold(&self.complete_hold)
    }

    fn arm_hold(slot: &Mutex<Option<HoldPair>>) -> GenerationHold {
        let enter = Arc::new(std::sync::Barrier::new(2));
        let exit = Arc::new(std::sync::Barrier::new(2));
        *slot.lock().unwrap() = Some(HoldPair {
            enter: enter.clone(),
            exit: exit.clone(),
        });
        GenerationHold { enter, exit }
    }

    fn wait_hold(slot: &Mutex<Option<HoldPair>>) {
        if let Some(hold) = slot.lock().unwrap().take() {
            hold.enter.wait();
            hold.exit.wait();
        }
    }
}
