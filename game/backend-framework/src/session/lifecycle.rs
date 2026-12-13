use std::collections::HashMap;
use std::sync::{Mutex, Weak};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use super::dispatch::{CLIENT_MAILBOX_SIZE, run_session_generation};
use super::{BackendSession, SessionHandle};
use crate::codec::BackendFrame;
use crate::connection_identity::ConnectionIdentity;
use crate::lifecycle::{LifecyclePhase, drain_join_set};

pub(super) struct SessionLifecycle {
    /// Lock order: phase → tails → tasks. Commit reject drops phase before tails.
    phase: Mutex<LifecyclePhase>,
    tails: Mutex<TailState>,
    tasks: Mutex<JoinSet<()>>,
    root_cancel: Mutex<CancellationToken>,
}

impl SessionLifecycle {
    pub(super) fn new() -> Self {
        Self {
            phase: Mutex::new(LifecyclePhase::Running),
            tails: Mutex::new(TailState {
                next_generation: 0,
                by_sid: HashMap::new(),
            }),
            tasks: Mutex::new(JoinSet::new()),
            root_cancel: Mutex::new(CancellationToken::new()),
        }
    }
}

struct SidTail {
    /// Generation that currently owns this sid's wait slot.
    generation: u64,
    wait: Option<oneshot::Receiver<()>>,
}

struct TailState {
    /// BackendSession-wide; never reused. Idle sid entries are removed by matching complete/reject.
    next_generation: u64,
    by_sid: HashMap<u32, SidTail>,
}

struct PreparedAdmission {
    sid: u32,
    generation: u64,
    handle: SessionHandle,
    old_generation: Option<u64>,
    complete_tx: oneshot::Sender<()>,
    pred: Option<oneshot::Receiver<()>>,
    client_rx: mpsc::Receiver<BackendFrame>,
}

/// Matching map + matching tail first, then the successor wait.
/// Built before `JoinSet::spawn` so abort-before-poll still completes the chain.
struct CompletionGuard {
    session: Weak<BackendSession>,
    sid: u32,
    generation: u64,
    complete_tx: Option<oneshot::Sender<()>>,
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if let Some(session) = self.session.upgrade() {
            session.complete_generation(self.sid, self.generation);
        }
        if let Some(tx) = self.complete_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl BackendSession {
    pub(crate) fn set_root_cancel(&self, token: CancellationToken) {
        *self.lifecycle.root_cancel.lock().unwrap() = token;
    }

    pub(crate) fn root_cancelled(&self) -> bool {
        self.lifecycle.root_cancel.lock().unwrap().is_cancelled()
    }

    pub(crate) fn phase_is_running(&self) -> bool {
        *self.lifecycle.phase.lock().unwrap() == LifecyclePhase::Running
    }

    pub(super) fn can_admit(&self) -> bool {
        self.phase_is_running() && !self.root_cancelled()
    }

    /// 同步登记:不在控制路径上 await 前代 stop。
    /// 前代离线通知后，在 phase 下 insert 再 spawn，Closing 不能晚发布。
    pub(super) fn spawn_session(&self, sid: u32) {
        if self.delegate().is_none() {
            return;
        }
        let Some(prepared) = self.prepare_admission(sid) else {
            debug!("session {} admission rejected", sid);
            return;
        };

        if let Some(generation) = prepared.old_generation {
            self.notify_replaced(sid, generation);
        }

        #[cfg(test)]
        Self::wait_hold(&self.admission_hold);

        self.commit_admission(prepared);
    }

    fn prepare_admission(&self, sid: u32) -> Option<PreparedAdmission> {
        let phase = self.lifecycle.phase.lock().unwrap();
        if *phase != LifecyclePhase::Running || self.root_cancelled() {
            return None;
        }

        let (generation, pred, complete_tx) = {
            let mut tails = self.lifecycle.tails.lock().unwrap();
            let generation = tails.next_generation;
            tails.next_generation = tails
                .next_generation
                .checked_add(1)
                .expect("session generation overflow");
            let pred = tails.by_sid.get_mut(&sid).and_then(|tail| tail.wait.take());
            let (complete_tx, complete_rx) = oneshot::channel();
            tails.by_sid.insert(
                sid,
                SidTail {
                    generation,
                    wait: Some(complete_rx),
                },
            );
            (generation, pred, complete_tx)
        };

        let (client_tx, client_rx) = mpsc::channel(CLIENT_MAILBOX_SIZE);
        let identity = ConnectionIdentity::issue_admitted(
            sid,
            self.current_gateway_generation(),
            CancellationToken::new(),
            self.self_weak.get().unwrap().clone(),
        );
        let old_generation = self.active_generation(sid);
        drop(phase);

        Some(PreparedAdmission {
            sid,
            generation,
            handle: SessionHandle {
                client_tx,
                cancel_token: CancellationToken::new(),
                identity,
                generation,
            },
            old_generation,
            complete_tx,
            pred,
            client_rx,
        })
    }

    pub(super) fn active_generation(&self, sid: u32) -> Option<u64> {
        self.sessions.get(&sid).map(|h| h.generation)
    }

    /// 下线、替换、关闭和任务清理只能有一方取得这一代的句柄。
    fn take_generation(&self, sid: u32, generation: u64) -> Option<SessionHandle> {
        let (_, handle) = self
            .sessions
            .remove_if(&sid, |_, h| h.generation == generation)?;
        handle.identity.revoke();
        Some(handle)
    }

    fn notify_replaced(&self, sid: u32, generation: u64) {
        let Some(old) = self.take_generation(sid, generation) else {
            return;
        };
        // 已释放 map 锁。保留 sender，避免回调返回前 recv 因通道关闭而提前进入 on_stop。
        if let Some(delegate) = self.delegate() {
            delegate.on_session_offline(sid);
        }
        old.cancel_token.cancel();
        debug!("session {} generation {} cancel signalled", sid, generation);
    }

    fn commit_admission(&self, prepared: PreparedAdmission) {
        let phase = self.lifecycle.phase.lock().unwrap();
        if *phase != LifecyclePhase::Running || self.root_cancelled() {
            drop(phase);
            prepared.handle.identity.revoke();
            prepared.handle.cancel_token.cancel();
            self.remove_matching_tail(prepared.sid, prepared.generation);
            let _ = prepared.complete_tx.send(());
            debug!(
                "session {} generation {} commit rejected",
                prepared.sid, prepared.generation
            );
            return;
        }

        let cancel_for_task = prepared.handle.cancel_token.clone();
        let identity = prepared.handle.identity.clone();
        self.sessions.insert(prepared.sid, prepared.handle);

        let guard = CompletionGuard {
            session: self.self_weak.get().unwrap().clone(),
            sid: prepared.sid,
            generation: prepared.generation,
            complete_tx: Some(prepared.complete_tx),
        };
        let bs = self.arc_self();
        let sid = prepared.sid;
        let generation = prepared.generation;
        let client_rx = prepared.client_rx;
        let pred = prepared.pred;
        let fut = async move {
            let _guard = guard;
            run_session_generation(
                bs,
                sid,
                generation,
                cancel_for_task,
                client_rx,
                pred,
                identity,
            )
            .await;
        };
        {
            let mut tasks = self.lifecycle.tasks.lock().unwrap();
            while tasks.try_join_next().is_some() {}
            tasks.spawn(fut);
        }
        drop(phase);
        debug!("session {} generation {} spawned", sid, generation);
    }

    fn remove_matching_tail(&self, sid: u32, generation: u64) {
        let mut tails = self.lifecycle.tails.lock().unwrap();
        if tails
            .by_sid
            .get(&sid)
            .is_some_and(|tail| tail.generation == generation)
        {
            tails.by_sid.remove(&sid);
        }
    }

    fn complete_generation(&self, sid: u32, generation: u64) {
        #[cfg(test)]
        Self::wait_hold(&self.complete_hold);
        {
            let _phase = self.lifecycle.phase.lock().unwrap();
            let _ = self.take_generation(sid, generation);
            self.remove_matching_tail(sid, generation);
        }
        #[cfg(test)]
        self.emit_completed(sid, generation);
    }

    pub(super) fn stop_session(&self, sid: u32) {
        if let Some(generation) = self.active_generation(sid) {
            self.notify_replaced(sid, generation);
        }
    }

    pub(super) fn stop_all_sessions(&self) {
        let active: Vec<_> = self
            .sessions
            .iter()
            .map(|e| (*e.key(), e.generation))
            .collect();
        for (sid, generation) in active {
            self.notify_replaced(sid, generation);
        }
    }

    fn begin_close(&self) -> JoinSet<()> {
        // Wait chains stay until matching complete; JoinSet is drained by the caller.
        let mut phase = self.lifecycle.phase.lock().unwrap();
        if *phase == LifecyclePhase::Running {
            *phase = LifecyclePhase::Closing;
        }
        let mut tasks = self.lifecycle.tasks.lock().unwrap();
        let taken = std::mem::take(&mut *tasks);
        drop(tasks);
        drop(phase);
        self.stop_all_sessions();
        taken
    }

    pub(crate) fn mark_stopped(&self) {
        *self.lifecycle.phase.lock().unwrap() = LifecyclePhase::Stopped;
    }

    /// 会话任务优雅关闭(不含 dispatcher/gateway,也不调 on_shutdown)。
    pub async fn shutdown(&self) {
        self.shutdown_with_timeout(crate::lifecycle::GRACEFUL_SHUTDOWN_TIMEOUT)
            .await;
    }

    pub(crate) async fn shutdown_with_timeout(&self, timeout: Duration) {
        info!("shutdown: closing session tasks");
        let mut join_set = self.begin_close();
        drain_join_set(&mut join_set, None, timeout).await;
    }

    pub(crate) fn begin_runtime_close(&self) -> JoinSet<()> {
        info!("shutdown: closing, cancelling sessions");
        self.begin_close()
    }

    #[cfg(test)]
    pub(crate) fn pending_tail_count(&self) -> usize {
        self.lifecycle.tails.lock().unwrap().by_sid.len()
    }
}
