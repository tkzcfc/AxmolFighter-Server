use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use bytes::BytesMut;
use dashmap::DashMap;
use protocol::gateway_internal::{ForwardToServerReq, ServerPongResp};
use protocol::message_map::{MessageType, decode_message, encode_message};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::codec::{BackendFrame, encode_frame, response_serial, try_extract_frame};
use crate::connection_identity::ConnectionIdentity;
use crate::delegate::{BackendDelegate, common_error_response};
use crate::gateway_client::GatewaySender;
use crate::handler::MessageHandler;
use crate::lifecycle::{LifecyclePhase, drain_join_set};
use crate::rpc::{PendingOrigin, PendingResponse, ReplyOrigin, RpcError, RpcManager};
use crate::server_source::ServerSource;
use crate::session_delegate::SessionDelegate;
use crate::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};

const CLIENT_MAILBOX_SIZE: usize = 256;
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

// ═══════════════════════════════════════════════════════════════
// BackendSession — 后端会话(网络收发 + 协议路由 + session 管理)
//
// 框架管理:
// - generation: 本 BackendSession 全局 checked_add，不按 sid 复用; 前代 on_stop 完成后后代才 factory/start
// - 先登记 active map 再 spawn; Closing 下的 commit 不再发布; 匹配代次的 idle tail 在 complete/reject 时释放
// - server_dispatcher task:串行处理服务间消息(on_server_request/push)
// - 读循环内联路由:控制帧(会话上下线、ping)内联;服务间帧入队;RPC 响应内联解析
// ═══════════════════════════════════════════════════════════════

struct SessionHandle {
    client_tx: mpsc::Sender<BackendFrame>,
    cancel_token: CancellationToken,
    identity: ConnectionIdentity,
    generation: u64,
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

pub struct BackendSession {
    gateway_tx: Mutex<Option<GatewaySender>>,
    rpc: RpcManager,
    delegate: OnceLock<Arc<dyn BackendDelegate>>,
    service_id: u32,
    instance_id: u32,
    /// 获取 Arc<Self>(init_weak 后可用)
    self_weak: OnceLock<Weak<Self>>,
    /// 当前代的 mailbox / cancel。尾部 generation 链与 JoinSet 分开。
    sessions: DashMap<u32, SessionHandle>,
    /// Lock order: phase → tails → tasks. Commit reject drops phase before tails.
    phase: Mutex<LifecyclePhase>,
    tails: Mutex<TailState>,
    tasks: Mutex<JoinSet<()>>,
    root_cancel: Mutex<CancellationToken>,
    /// 服务间消息分发通道。每条消息携带入队时的网关连接代次。
    server_dispatch_tx: OnceLock<mpsc::UnboundedSender<(ServerSource, BackendFrame, u64)>>,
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
                phase: Mutex::new(LifecyclePhase::Running),
                tails: Mutex::new(TailState {
                    next_generation: 0,
                    by_sid: HashMap::new(),
                }),
                tasks: Mutex::new(JoinSet::new()),
                root_cancel: Mutex::new(CancellationToken::new()),
                server_dispatch_tx: OnceLock::new(),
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

    fn arc_self(&self) -> Arc<Self> {
        self.self_weak.get().unwrap().upgrade().unwrap()
    }

    pub fn set_delegate(&self, delegate: Arc<dyn BackendDelegate>) {
        let _ = self.delegate.set(delegate);
    }

    pub(crate) fn delegate(&self) -> Option<&Arc<dyn BackendDelegate>> {
        self.delegate.get()
    }

    pub(crate) fn set_root_cancel(&self, token: CancellationToken) {
        *self.root_cancel.lock().unwrap() = token;
    }

    pub(crate) fn root_cancelled(&self) -> bool {
        self.root_cancel.lock().unwrap().is_cancelled()
    }

    pub(crate) fn phase_is_running(&self) -> bool {
        *self.phase.lock().unwrap() == LifecyclePhase::Running
    }

    pub(crate) fn current_gateway_generation(&self) -> u64 {
        self.gateway_generation.load(Ordering::SeqCst)
    }

    fn can_admit(&self) -> bool {
        self.phase_is_running() && !self.root_cancelled()
    }

    /// 启动服务间分发任务(对标 net_session::run)。
    pub fn start_server_dispatcher(
        self: &Arc<Self>,
        shutdown: CancellationToken,
    ) -> JoinHandle<()> {
        let (tx, mut rx) = mpsc::unbounded_channel::<(ServerSource, BackendFrame, u64)>();
        let _ = self.server_dispatch_tx.set(tx);
        let session = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased; // 加了 biased 后改为按书写顺序轮询——上面的分支优先
                    _ = shutdown.cancelled() => break,
                    item = rx.recv() => {
                        let Some((source, inner, generation)) = item else { break };
                        if generation != session.gateway_generation.load(Ordering::SeqCst) {
                            debug!(
                                "dropped server message from previous gateway connection source={}",
                                source
                            );
                            continue;
                        }
                        session.process_server_message(source, inner).await;
                    }
                }
            }
            debug!("server dispatcher exited");
            #[cfg(test)]
            session.record_test_event("dispatcher_exit");
        })
    }

    /// 服务间消息处理(由 server_dispatcher 调用)。
    /// 解帧 → 调 delegate → 框架自动回包(request)或打日志(push)。
    async fn process_server_message(&self, source: ServerSource, inner: BackendFrame) {
        let serial = inner.serial;
        if serial == i32::MIN {
            // -i32::MIN 溢出，无法构造响应 serial。
            warn!(
                "dropped server message with invalid serial={} msg_id={} source={}",
                serial, inner.msg_id, source
            );
            return;
        }
        match decode_message(inner.msg_id as u32, &inner.payload) {
            Ok(msg) => {
                let Some(delegate) = self.delegate() else {
                    return;
                };
                if let Some(reply_serial) = response_serial(serial) {
                    let resp = match delegate.on_server_request(source, msg).await {
                        Ok(resp) => resp,
                        Err(err) => {
                            error!("server request failed source={} : {}", source, err);
                            common_error_response(err)
                        }
                    };
                    if let Err(err) = self.send_server_msg(source, &resp, reply_serial) {
                        warn!("failed to reply server request serial={}: {}", serial, err);
                    }
                } else if serial > 0 {
                    // RPC 响应已在 read_loop 内联解析,不应到这里
                    debug!(
                        "ignored unmatched server push response serial={} source={}",
                        serial, source
                    );
                } else if let Err(err) = delegate.on_server_push(source, msg).await {
                    error!("server push failed source={}: {}", source, err);
                }
            }
            Err(err) => {
                error!(
                    "failed to decode server message msg_id={} source={}: {}",
                    inner.msg_id, source, err
                );
                // 只有请求需要回包；serial>0 的响应若回包会变成一个新的“请求”。
                if let Some(reply_serial) = response_serial(serial) {
                    let resp =
                        common_error_response(format!("decode server message failed: {err}"));
                    let _ = self.send_server_msg(source, &resp, reply_serial);
                }
            }
        }
    }

    // ── per-session 管理 ───────────────────────────────────

    /// 同步登记:不在控制路径上 await 前代 stop。
    /// 前代离线通知后，在 phase 下 insert 再 spawn，Closing 不能晚发布。
    fn spawn_session(&self, sid: u32) {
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
        let phase = self.phase.lock().unwrap();
        if *phase != LifecyclePhase::Running || self.root_cancelled() {
            return None;
        }

        let (generation, pred, complete_tx) = {
            let mut tails = self.tails.lock().unwrap();
            let generation = tails.next_generation;
            tails.next_generation = tails
                .next_generation
                .checked_add(1)
                .expect("session generation overflow");
            let pred = tails
                .by_sid
                .get_mut(&sid)
                .and_then(|tail| tail.wait.take());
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

    fn active_generation(&self, sid: u32) -> Option<u64> {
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
        let phase = self.phase.lock().unwrap();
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
            run_session_generation(bs, sid, generation, cancel_for_task, client_rx, pred, identity)
                .await;
        };
        {
            let mut tasks = self.tasks.lock().unwrap();
            while tasks.try_join_next().is_some() {}
            tasks.spawn(fut);
        }
        drop(phase);
        debug!("session {} generation {} spawned", sid, generation);
    }

    fn remove_matching_tail(&self, sid: u32, generation: u64) {
        let mut tails = self.tails.lock().unwrap();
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
            let _phase = self.phase.lock().unwrap();
            let _ = self.take_generation(sid, generation);
            self.remove_matching_tail(sid, generation);
        }
        #[cfg(test)]
        self.emit_completed(sid, generation);
    }

    fn stop_session(&self, sid: u32) {
        if let Some(generation) = self.active_generation(sid) {
            self.notify_replaced(sid, generation);
        }
    }

    fn stop_all_sessions(&self) {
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
        let mut phase = self.phase.lock().unwrap();
        if *phase == LifecyclePhase::Running {
            *phase = LifecyclePhase::Closing;
        }
        let mut tasks = self.tasks.lock().unwrap();
        let taken = std::mem::take(&mut *tasks);
        drop(tasks);
        drop(phase);
        self.stop_all_sessions();
        taken
    }

    pub(crate) fn mark_stopped(&self) {
        *self.phase.lock().unwrap() = LifecyclePhase::Stopped;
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

    /// 处理 per-session task 收到的客户端帧。
    /// 解帧 → 调 delegate → 框架自动回包(request)或打日志(push)。
    async fn process_client_frame(&self, d: &dyn SessionDelegate, frame: BackendFrame) {
        match decode_message(frame.msg_id as u32, &frame.payload) {
            Ok(msg) => {
                if frame.serial == 0 {
                    if let Err(err) = d.on_client_push(msg).await {
                        warn!(
                            "client push error session={} msg_id={}: {}",
                            frame.session_id, frame.msg_id, err
                        );
                    }
                } else {
                    // dispatch_business_frame 已拒绝 serial>0 与 i32::MIN，这里只剩合法请求。
                    let Some(reply_serial) = response_serial(frame.serial) else {
                        warn!(
                            "dropped client frame with invalid serial={} session={} msg_id={}",
                            frame.serial, frame.session_id, frame.msg_id
                        );
                        return;
                    };
                    let resp = match d.on_client_request(msg).await {
                        Ok(resp) => resp,
                        Err(err) => {
                            warn!(
                                "client request error session={} msg_id={}: {}",
                                frame.session_id, frame.msg_id, err
                            );
                            common_error_response(err)
                        }
                    };
                    self.send_msg(&resp, reply_serial, frame.session_id);
                }
            }
            Err(err) => {
                warn!(
                    "failed to decode client msg msg_id={} session={}: {}",
                    frame.msg_id, frame.session_id, err
                );
                // 合法请求仍须回错误；push(0) 与非法 positive/MIN 经 response_serial 判定不回包。
                if let Some(reply_serial) = response_serial(frame.serial) {
                    self.send_msg(
                        &common_error_response(format!("decode client message failed: {err}")),
                        reply_serial,
                        frame.session_id,
                    );
                }
            }
        }
    }

    // ── 连接生命周期 ────────────────────────────────────────

    pub fn set_gateway_tx(&self, tx: GatewaySender) {
        *self.gateway_tx.lock().unwrap() = Some(tx);
    }

    pub fn clear_gateway_tx(&self) {
        *self.gateway_tx.lock().unwrap() = None;
        self.rpc.clear_pending();
    }

    // ── 发送 ────────────────────────────────────────────────

    fn try_send_frame_msg(
        &self,
        cmd: u8,
        msg: &MessageType,
        serial: i32,
        session_id: u32,
    ) -> anyhow::Result<()> {
        let (msg_id, payload) =
            encode_message(msg).ok_or_else(|| anyhow::anyhow!("failed to encode message"))?;
        let data = encode_frame(cmd, msg_id as u16, serial, session_id, &payload);
        let tx = self.gateway_tx.lock().unwrap();
        let sender = tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("gateway not connected"))?;
        sender
            .send(data)
            .map_err(|_| anyhow::anyhow!("gateway channel closed"))?;
        Ok(())
    }

    pub fn send_msg(&self, msg: &MessageType, serial: i32, session_id: u32) {
        if let Err(err) = self.try_send_frame_msg(BACKEND_CMD_BUSINESS, msg, serial, session_id) {
            warn!("failed to send business message: {}", err);
        }
    }

    pub fn send_control_msg(&self, msg: &MessageType, serial: i32) -> anyhow::Result<()> {
        self.try_send_frame_msg(BACKEND_CMD_CONTROL, msg, serial, 0)
    }

    pub async fn request_gateway_timeout(
        &self,
        msg: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        let request_id = self.rpc.next_request_id();
        let (tx, rx) = oneshot::channel::<PendingResponse>();
        self.rpc.insert_pending(request_id, PendingOrigin::Gateway, tx);
        if let Err(err) = self.try_send_frame_msg(BACKEND_CMD_CONTROL, &msg, -request_id, 0) {
            self.rpc.remove_pending(request_id);
            return Err(RpcError::Send(err.to_string()));
        }
        self.rpc.wait_response(request_id, rx, timeout).await
    }

    pub async fn request_server_timeout(
        &self,
        target: ServerSource,
        msg: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        let request_id = self.rpc.next_request_id();
        let (tx, rx) = oneshot::channel::<PendingResponse>();
        self.rpc.insert_pending(request_id, PendingOrigin::Server(target), tx);
        if let Err(err) = self.send_server_msg(target, &msg, -request_id) {
            self.rpc.remove_pending(request_id);
            return Err(RpcError::Send(err.to_string()));
        }
        self.rpc.wait_response(request_id, rx, timeout).await
    }

    /// 向网关发 RPC 请求并等待回复(默认超时 10s)。
    pub async fn request_gateway(&self, msg: MessageType) -> Result<MessageType, RpcError> {
        self.request_gateway_timeout(msg, DEFAULT_RPC_TIMEOUT).await
    }

    /// 向其他服务发 RPC 请求并等待回复(默认超时 10s)。
    pub async fn request_server(
        &self,
        target: ServerSource,
        msg: MessageType,
    ) -> Result<MessageType, RpcError> {
        self.request_server_timeout(target, msg, DEFAULT_RPC_TIMEOUT)
            .await
    }

    pub fn send_server_msg(
        &self,
        target: ServerSource,
        msg: &MessageType,
        serial: i32,
    ) -> anyhow::Result<()> {
        let (msg_id, payload) =
            encode_message(msg).ok_or_else(|| anyhow::anyhow!("failed to encode inner message"))?;
        let frame = encode_frame(BACKEND_CMD_BUSINESS, msg_id as u16, serial, 0, &payload);
        let forward = MessageType::GatewayInternalForwardToServerReq(ForwardToServerReq {
            target_service_id: target.service_id,
            target_instance_id: target.instance_id,
            payload: frame.to_vec(),
            source_service_id: self.service_id,
            source_instance_id: self.instance_id,
        });
        self.try_send_frame_msg(BACKEND_CMD_CONTROL, &forward, serial, 0)
    }

    // ── 控制帧处理(读循环内联,同步) ────────────────────────

    pub fn handle_control_frame(&self, frame: BackendFrame) {
        if frame.serial > 0 {
            if !self.rpc.resolve_pending_response(
                frame.serial,
                frame.msg_id,
                frame.payload,
                ReplyOrigin::GatewayControl,
            ) {
                debug!(
                    "ignored unmatched gateway control response serial={} msg_id={}",
                    frame.serial, frame.msg_id
                );
            }
            return;
        }

        let msg = match decode_message(frame.msg_id as u32, &frame.payload) {
            Ok(msg) => msg,
            Err(err) => {
                debug!(
                    "failed to decode gateway control msg_id={}: {}",
                    frame.msg_id, err
                );
                return;
            }
        };

        match msg {
            MessageType::GatewayInternalSessionOnlinePush(push) => {
                self.spawn_session(push.session_id);
            }
            MessageType::GatewayInternalSessionOfflinePush(push) => {
                self.stop_session(push.session_id);
            }
            MessageType::GatewayInternalServerOnlinePush(push) => {
                debug!(
                    "server online: type={} instance={}",
                    push.service_id, push.instance_id
                );
                if let Some(delegate) = self.delegate() {
                    delegate.on_server_online(push.service_id, push.instance_id);
                }
            }
            MessageType::GatewayInternalServerOfflinePush(push) => {
                debug!(
                    "server offline: type={} instance={}",
                    push.service_id, push.instance_id
                );
                if let Some(delegate) = self.delegate() {
                    delegate.on_server_offline(push.service_id, push.instance_id);
                }
            }
            MessageType::GatewayInternalForwardToServerReq(req) => {
                self.route_forwarded_frame(req);
            }
            MessageType::GatewayInternalServerPingReq(ping) => {
                let msg = MessageType::GatewayInternalServerPongResp(ServerPongResp {
                    nonce: ping.nonce,
                });
                if let Err(err) =
                    self.try_send_frame_msg(BACKEND_CMD_CONTROL, &msg, 0, frame.session_id)
                {
                    warn!("failed to reply gateway ping nonce={}: {}", ping.nonce, err);
                }
            }
            other => {
                debug!("unhandled gateway control message");
                drop(other);
            }
        }
    }

    /// 拆解 ForwardToServerReq:内层 serial>0 → 内联 RPC 响应解析;
    /// 内层 serial≤0 → 入队给 server_dispatcher。
    fn route_forwarded_frame(&self, req: ForwardToServerReq) {
        let source = ServerSource::new(req.source_service_id, req.source_instance_id as i32);
        let mut buf = BytesMut::from(req.payload.as_slice());
        let Ok(Some(inner)) = try_extract_frame(&mut buf) else {
            debug!("invalid forwarded backend frame from {}", source);
            return;
        };

        if inner.serial > 0 {
            if !self.rpc.resolve_pending_response(
                inner.serial,
                inner.msg_id,
                inner.payload,
                ReplyOrigin::Forwarded(source),
            ) {
                debug!(
                    "ignored unmatched server response serial={} source={}",
                    inner.serial, source
                );
            }
            return;
        }

        if !self.can_admit() {
            #[cfg(test)]
            self.record_test_event("server_business_rejected");
            debug!(
                "dropped server business message during shutdown source={}",
                source
            );
            return;
        }

        if let Some(tx) = self.server_dispatch_tx.get() {
            let generation = self.gateway_generation.load(Ordering::SeqCst);
            if tx.send((source, inner, generation)).is_err() {
                warn!("server dispatch channel closed");
            }
        }
    }

    // ── 业务帧处理(读循环内联,同步) ────────────────────────

    pub fn dispatch_business_frame(&self, frame: BackendFrame) {
        // 业务帧只承载客户端消息；服务间响应走 ForwardToServerReq 控制帧，网关响应走控制帧。
        // 客户端没有合法的响应(serial>0)可发，若交给 RPC 表就能伪造服务间 RPC 回复，必须拒绝。
        // i32::MIN 无法取反成响应 serial，同样拒绝。
        if frame.serial > 0 || frame.serial == i32::MIN {
            warn!(
                "rejected client frame with invalid serial={} session={} msg_id={}",
                frame.serial, frame.session_id, frame.msg_id
            );
            return;
        }

        let sid = frame.session_id;
        if let Some(result) = self.sessions.get(&sid).map(|h| h.client_tx.try_send(frame)) {
            match result {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(frame)) => {
                    warn!("session {} mailbox full", sid);
                    if let Some(reply_serial) = response_serial(frame.serial) {
                        self.send_msg(&common_error_response("mailbox full"), reply_serial, sid);
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    debug!("session {} channel closed", sid);
                }
            }
        } else {
            warn!("dropped client frame for unknown session {}", sid);
        }
    }

    #[cfg(test)]
    fn emit_waiting(&self, sid: u32, generation: u64) {
        if let Some(tx) = self.waiting_tx.lock().unwrap().as_ref() {
            let _ = tx.send((sid, generation));
        }
    }

    #[cfg(test)]
    pub(crate) fn subscribe_generation_waiting(&self) -> mpsc::UnboundedReceiver<(u32, u64)> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.waiting_tx.lock().unwrap() = Some(tx);
        rx
    }

    #[cfg(test)]
    fn emit_completed(&self, sid: u32, generation: u64) {
        if let Some(tx) = self.completed_tx.lock().unwrap().as_ref() {
            let _ = tx.send((sid, generation));
        }
    }

    #[cfg(test)]
    pub(crate) fn subscribe_generation_completed(&self) -> mpsc::UnboundedReceiver<(u32, u64)> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.completed_tx.lock().unwrap() = Some(tx);
        rx
    }

    #[cfg(test)]
    fn record_test_event(&self, event: &'static str) {
        self.test_events.lock().unwrap().push(event);
    }

    #[cfg(test)]
    pub(crate) fn test_events(&self) -> Vec<&'static str> {
        self.test_events.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn active_session_count(&self) -> usize {
        self.sessions.len()
    }

    #[cfg(test)]
    pub(crate) fn pending_tail_count(&self) -> usize {
        self.tails.lock().unwrap().by_sid.len()
    }

    #[cfg(test)]
    pub(crate) fn hold_next_admission(&self) -> GenerationHold {
        Self::arm_hold(&self.admission_hold)
    }

    #[cfg(test)]
    pub(crate) fn hold_next_complete(&self) -> GenerationHold {
        Self::arm_hold(&self.complete_hold)
    }

    #[cfg(test)]
    fn arm_hold(slot: &Mutex<Option<HoldPair>>) -> GenerationHold {
        let enter = Arc::new(std::sync::Barrier::new(2));
        let exit = Arc::new(std::sync::Barrier::new(2));
        *slot.lock().unwrap() = Some(HoldPair {
            enter: enter.clone(),
            exit: exit.clone(),
        });
        GenerationHold { enter, exit }
    }

    #[cfg(test)]
    fn wait_hold(slot: &Mutex<Option<HoldPair>>) {
        if let Some(hold) = slot.lock().unwrap().take() {
            hold.enter.wait();
            hold.exit.wait();
        }
    }
}

async fn run_session_generation(
    bs: Arc<BackendSession>,
    sid: u32,
    generation: u64,
    cancel_token: CancellationToken,
    mut client_rx: mpsc::Receiver<BackendFrame>,
    pred: Option<oneshot::Receiver<()>>,
    identity: ConnectionIdentity,
) {
    #[cfg(test)]
    bs.emit_waiting(sid, generation);

    if let Some(pred) = pred {
        let _ = pred.await;
    }

    // 前代停止期间可能已被认领下线，但同步离线回调尚未返回，cancel 还没发出。
    if cancel_token.is_cancelled() || !identity.is_active() {
        debug!(
            "session {} generation {} skipped factory/start", sid, generation
        );
        return;
    }

    let Some(delegate) = bs.delegate() else {
        return;
    };
    let session_delegate = delegate.create_session_delegate(sid, bs.clone(), identity.clone());

    session_delegate.on_start().await;
    loop {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => break,
            frame = client_rx.recv() => {
                let Some(frame) = frame else { break };
                // 丢弃撤销前排队的帧，等待回调后的 cancel。已经开始的写仍要处理完。
                if !identity.is_active() {
                    continue;
                }
                bs.process_client_frame(&*session_delegate, frame).await;
            }
        }
    }
    session_delegate.on_stop().await;
}

// ═══════════════════════════════════════════════════════════════
// MessageHandler 实现
// ═══════════════════════════════════════════════════════════════

impl MessageHandler for BackendSession {
    fn on_gateway_connected(&self, tx: GatewaySender) {
        self.gateway_generation.fetch_add(1, Ordering::SeqCst);
        self.set_gateway_tx(tx);
        if let Some(delegate) = self.delegate() {
            delegate.on_connected();
        }
    }

    fn on_gateway_disconnected(&self) {
        // 先推进代次，令旧连接排队中的服务间消息在分发时被丢弃。
        self.gateway_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(delegate) = self.delegate() {
            delegate.on_disconnected();
        }
        self.stop_all_sessions();
        self.clear_gateway_tx();
    }

    fn on_gateway_control_frame(&self, frame: BackendFrame) {
        self.handle_control_frame(frame);
    }

    fn on_business_frame(&self, frame: BackendFrame) {
        self.dispatch_business_frame(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use bytes::Bytes;
    use protocol::gateway_internal::{SessionOfflinePush, SessionOnlinePush};
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use tokio::sync::{Barrier, Notify};

    struct PushCounter {
        pushes: AtomicUsize,
    }

    #[async_trait]
    impl BackendDelegate for PushCounter {
        fn create_session_delegate(
            &self,
            _session_id: u32,
            _session: Arc<BackendSession>,
            _identity: ConnectionIdentity,
        ) -> Box<dyn SessionDelegate> {
            unreachable!("test does not create client sessions")
        }

        async fn on_server_push(
            &self,
            _source: ServerSource,
            _msg: MessageType,
        ) -> anyhow::Result<()> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn appearance_push_frame() -> BackendFrame {
        let (msg_id, payload) = encode_message(&MessageType::TownInternalTownUpdateAppearanceReq(
            Default::default(),
        ))
        .unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_BUSINESS,
            msg_id: msg_id as u16,
            serial: 0,
            session_id: 0,
            payload: payload.into(),
        }
    }

    async fn wait_for_pushes(delegate: &PushCounter, expected: usize) {
        for _ in 0..200 {
            if delegate.pushes.load(Ordering::SeqCst) >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "expected {expected} pushes, got {}",
            delegate.pushes.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn stale_server_messages_are_dropped_after_gateway_disconnect() {
        let session = BackendSession::new(0, 1);
        let delegate = Arc::new(PushCounter {
            pushes: AtomicUsize::new(0),
        });
        session.set_delegate(delegate.clone());
        let shutdown = CancellationToken::new();
        let dispatcher = session.start_server_dispatcher(shutdown.clone());

        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        session.on_gateway_connected(gateway_tx);
        let dispatch_tx = session.server_dispatch_tx.get().unwrap().clone();
        let source = ServerSource::new(0, 1);
        let generation = session.gateway_generation.load(Ordering::SeqCst);

        dispatch_tx
            .send((source, appearance_push_frame(), generation))
            .unwrap();
        wait_for_pushes(&delegate, 1).await;

        session.on_gateway_disconnected();
        dispatch_tx
            .send((source, appearance_push_frame(), generation))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(delegate.pushes.load(Ordering::SeqCst), 1);

        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        session.on_gateway_connected(gateway_tx);
        let generation = session.gateway_generation.load(Ordering::SeqCst);
        dispatch_tx
            .send((source, appearance_push_frame(), generation))
            .unwrap();
        wait_for_pushes(&delegate, 2).await;

        shutdown.cancel();
        let _ = dispatcher.await;
    }

    #[test]
    fn client_frame_with_response_serial_cannot_resolve_rpc() {
        let session = BackendSession::new(0, 1);
        let request_id = session.rpc.next_request_id();
        let (tx, mut rx) = oneshot::channel::<PendingResponse>();
        session.rpc.insert_pending(request_id, PendingOrigin::Gateway, tx);

        for serial in [request_id, i32::MIN] {
            session.dispatch_business_frame(BackendFrame {
                cmd: BACKEND_CMD_BUSINESS,
                msg_id: 1,
                serial,
                session_id: 42,
                payload: Bytes::new(),
            });
        }

        // pending 仍在等待，说明客户端帧没有被当成 RPC 响应。
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    struct DecodeErrorDelegate;

    #[async_trait]
    impl SessionDelegate for DecodeErrorDelegate {
        async fn on_client_request(&self, _msg: MessageType) -> anyhow::Result<MessageType> {
            panic!("decode error must not reach session delegate request handler");
        }

        async fn on_client_push(&self, _msg: MessageType) -> anyhow::Result<()> {
            panic!("decode error must not reach session delegate push handler");
        }
    }

    fn undecodable_client_frame(serial: i32, session_id: u32) -> BackendFrame {
        BackendFrame {
            cmd: BACKEND_CMD_BUSINESS,
            msg_id: u16::MAX,
            serial,
            session_id,
            payload: Bytes::from_static(&[0x00]),
        }
    }

    async fn sent_after_decode_error(serial: i32) -> Vec<Bytes> {
        let session = BackendSession::new(0, 1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        session.set_gateway_tx(tx);
        session
            .process_client_frame(&DecodeErrorDelegate, undecodable_client_frame(serial, 42))
            .await;
        let mut sent = Vec::new();
        while let Ok(data) = rx.try_recv() {
            sent.push(data);
        }
        sent
    }

    #[tokio::test]
    async fn client_decode_error_on_legal_request_serial_replies_common_error() {
        let sent = sent_after_decode_error(-7).await;
        assert_eq!(sent.len(), 1);
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&sent[0]);
        let frame = try_extract_frame(&mut buf).unwrap().expect("error reply");
        assert_eq!(frame.serial, 7);
        assert_eq!(frame.session_id, 42);
        assert_eq!(frame.cmd, BACKEND_CMD_BUSINESS);
        match decode_message(frame.msg_id as u32, &frame.payload).unwrap() {
            MessageType::GameCommonErrorResp(resp) => {
                assert_eq!(resp.code, -1);
                assert!(resp.message.contains("decode client message failed"));
            }
            _ => panic!("expected CommonErrorResp"),
        }
        assert!(try_extract_frame(&mut buf).unwrap().is_none());
    }

    #[tokio::test]
    async fn client_decode_error_on_push_serial_does_not_reply() {
        assert!(sent_after_decode_error(0).await.is_empty());
    }

    #[tokio::test]
    async fn client_decode_error_on_positive_serial_does_not_reply() {
        assert!(sent_after_decode_error(7).await.is_empty());
    }

    #[tokio::test]
    async fn client_decode_error_on_min_serial_does_not_reply() {
        assert!(sent_after_decode_error(i32::MIN).await.is_empty());
    }

    fn control_push_frame(msg: MessageType) -> BackendFrame {
        let (msg_id, payload) = encode_message(&msg).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial: 0,
            session_id: 0,
            payload: payload.into(),
        }
    }

    fn online_frame(session_id: u32) -> BackendFrame {
        control_push_frame(MessageType::GatewayInternalSessionOnlinePush(
            SessionOnlinePush { session_id },
        ))
    }

    fn offline_frame(session_id: u32) -> BackendFrame {
        control_push_frame(MessageType::GatewayInternalSessionOfflinePush(
            SessionOfflinePush { session_id },
        ))
    }

    fn client_request_frame(session_id: u32, serial: i32) -> BackendFrame {
        BackendFrame {
            session_id,
            serial,
            ..appearance_push_frame()
        }
    }

    fn forwarded_push_req() -> ForwardToServerReq {
        let inner = appearance_push_frame();
        let payload = encode_frame(
            inner.cmd,
            inner.msg_id,
            inner.serial,
            inner.session_id,
            &inner.payload,
        );
        ForwardToServerReq {
            target_service_id: 0,
            target_instance_id: 1,
            payload: payload.to_vec(),
            source_service_id: 2,
            source_instance_id: 3,
        }
    }

    async fn wait_waiting(
        rx: &mut mpsc::UnboundedReceiver<(u32, u64)>,
        sid: u32,
        generation: u64,
    ) {
        loop {
            let (got_sid, got_gen) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("timed out waiting for generation wait point")
                .expect("waiting channel closed");
            if got_sid == sid && got_gen == generation {
                return;
            }
        }
    }

    async fn wait_next_waiting(rx: &mut mpsc::UnboundedReceiver<(u32, u64)>, sid: u32) -> u64 {
        loop {
            let (got_sid, got_gen) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("timed out waiting for generation wait point")
                .expect("waiting channel closed");
            if got_sid == sid {
                return got_gen;
            }
        }
    }

    async fn wait_completed(
        rx: &mut mpsc::UnboundedReceiver<(u32, u64)>,
        sid: u32,
        generation: u64,
    ) {
        loop {
            let (got_sid, got_gen) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("timed out waiting for generation complete")
                .expect("completed channel closed");
            if got_sid == sid && got_gen == generation {
                return;
            }
        }
    }

    struct ProbeInner {
        events: StdMutex<Vec<String>>,
        signal: Notify,
        next_id: AtomicUsize,
        factory_count: AtomicUsize,
        offline_count: AtomicUsize,
        offline_release: StdMutex<Option<oneshot::Receiver<()>>>,
        request_release: StdMutex<Option<oneshot::Receiver<()>>>,
        shutdown_count: AtomicUsize,
        block_stop: StdMutex<HashSet<usize>>,
        stop_barriers: StdMutex<HashMap<usize, Arc<Barrier>>>,
        drops: AtomicUsize,
        block_server_push: AtomicUsize,
        identities: StdMutex<Vec<ConnectionIdentity>>,
    }

    impl ProbeInner {
        fn push(&self, event: impl Into<String>) {
            self.events.lock().unwrap().push(event.into());
            self.signal.notify_waiters();
        }

        fn snapshot(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }

        async fn wait_contains(&self, needle: &str) {
            loop {
                let notified = self.signal.notified();
                if self.events.lock().unwrap().iter().any(|e| e == needle) {
                    return;
                }
                notified.await;
            }
        }
    }

    struct LifecycleProbe {
        inner: Arc<ProbeInner>,
    }

    impl LifecycleProbe {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(ProbeInner {
                    events: StdMutex::new(Vec::new()),
                    signal: Notify::new(),
                    next_id: AtomicUsize::new(0),
                    factory_count: AtomicUsize::new(0),
                    offline_count: AtomicUsize::new(0),
                    offline_release: StdMutex::new(None),
                    request_release: StdMutex::new(None),
                    shutdown_count: AtomicUsize::new(0),
                    block_stop: StdMutex::new(HashSet::new()),
                    stop_barriers: StdMutex::new(HashMap::new()),
                    drops: AtomicUsize::new(0),
                    block_server_push: AtomicUsize::new(0),
                    identities: StdMutex::new(Vec::new()),
                }),
            })
        }

        fn hold_stop(&self, id: usize) -> Arc<Barrier> {
            let barrier = Arc::new(Barrier::new(2));
            self.inner
                .stop_barriers
                .lock()
                .unwrap()
                .insert(id, barrier.clone());
            barrier
        }

        async fn hold_offline(
            &self,
            session: &Arc<BackendSession>,
            sid: u32,
        ) -> (oneshot::Sender<()>, JoinHandle<()>) {
            let (release, wait) = oneshot::channel();
            *self.inner.offline_release.lock().unwrap() = Some(wait);
            let session = session.clone();
            let task = tokio::task::spawn_blocking(move || {
                session.handle_control_frame(offline_frame(sid));
            });
            wait_probe(self, "offline_held").await;
            (release, task)
        }

        async fn hold_request(&self, session: &BackendSession, sid: u32) -> oneshot::Sender<()> {
            let (release, wait) = oneshot::channel();
            *self.inner.request_release.lock().unwrap() = Some(wait);
            session.dispatch_business_frame(client_request_frame(sid, -1));
            wait_probe(self, "request_held").await;
            release
        }

        fn block_stop(&self, id: usize) {
            self.inner.block_stop.lock().unwrap().insert(id);
        }

        fn identity_at(&self, index: usize) -> ConnectionIdentity {
            self.inner.identities.lock().unwrap()[index].clone()
        }
    }

    struct ProbeSession {
        id: usize,
        inner: Arc<ProbeInner>,
    }

    impl Drop for ProbeSession {
        fn drop(&mut self) {
            self.inner.drops.fetch_add(1, Ordering::SeqCst);
            self.inner.push(format!("drop:{}", self.id));
        }
    }

    #[async_trait]
    impl SessionDelegate for ProbeSession {
        async fn on_start(&self) {
            self.inner.push(format!("start:{}", self.id));
        }

        async fn on_client_request(&self, _msg: MessageType) -> anyhow::Result<MessageType> {
            let wait = self.inner.request_release.lock().unwrap().take();
            if let Some(wait) = wait {
                self.inner.push("request_held");
                let _ = wait.await;
            }
            self.inner.push("write_complete");
            Ok(common_error_response("probe"))
        }

        async fn on_stop(&self) {
            self.inner.push(format!("stop:{}", self.id));
            let block = self.inner.block_stop.lock().unwrap().contains(&self.id);
            let barrier = self.inner.stop_barriers.lock().unwrap().get(&self.id).cloned();
            if block {
                std::future::pending::<()>().await;
            } else if let Some(barrier) = barrier {
                barrier.wait().await;
            }
        }
    }

    #[async_trait]
    impl BackendDelegate for LifecycleProbe {
        fn create_session_delegate(
            &self,
            _session_id: u32,
            _session: Arc<BackendSession>,
            identity: ConnectionIdentity,
        ) -> Box<dyn SessionDelegate> {
            let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
            self.inner.factory_count.fetch_add(1, Ordering::SeqCst);
            self.inner.identities.lock().unwrap().push(identity);
            self.inner.push(format!("factory:{}", id));
            Box::new(ProbeSession {
                id,
                inner: self.inner.clone(),
            })
        }

        fn on_session_offline(&self, session_id: u32) {
            let any_active = self
                .inner
                .identities
                .lock()
                .unwrap()
                .iter()
                .filter(|identity| identity.session_id() == session_id)
                .any(ConnectionIdentity::is_active);
            if any_active {
                self.inner.push(format!("offline_active:{session_id}"));
            } else {
                self.inner.push(format!("offline_inactive:{session_id}"));
            }
            self.inner.offline_count.fetch_add(1, Ordering::SeqCst);
            self.inner.push(format!("offline:{session_id}"));
            // 只阻塞第一个回调。并发关闭仍可进入探针，测试失败时丢弃 sender 也能解锁。
            let wait = self.inner.offline_release.lock().unwrap().take();
            if let Some(wait) = wait {
                self.inner.push("offline_held");
                let _ = wait.blocking_recv();
                self.inner.push("offline_return");
            }
        }

        async fn on_server_push(
            &self,
            _source: ServerSource,
            _msg: MessageType,
        ) -> anyhow::Result<()> {
            if self.inner.block_server_push.load(Ordering::SeqCst) != 0 {
                std::future::pending::<()>().await;
            }
            self.inner.push("server_push");
            Ok(())
        }

        async fn on_shutdown(&self) {
            self.inner.shutdown_count.fetch_add(1, Ordering::SeqCst);
            self.inner.push("on_shutdown");
        }
    }

    async fn wait_probe(probe: &LifecycleProbe, needle: &str) {
        tokio::time::timeout(Duration::from_secs(2), probe.inner.wait_contains(needle))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle}"));
    }

    fn connect(session: &BackendSession) {
        let (tx, _rx) = mpsc::unbounded_channel();
        session.on_gateway_connected(tx);
    }

    fn resolve_control_rpc(session: &BackendSession) {
        let request_id = session.rpc.next_request_id();
        let (tx, mut rx) = oneshot::channel::<PendingResponse>();
        session.rpc.insert_pending(request_id, PendingOrigin::Gateway, tx);
        session.handle_control_frame(BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: 1,
            serial: request_id,
            session_id: 0,
            payload: Bytes::new(),
        });
        assert!(
            !matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
            "read loop must resolve RPC without waiting for session stop"
        );
    }

    fn assert_stop_before_start(events: &[String], pred: usize, succ: usize) {
        let stop = events
            .iter()
            .position(|e| e == &format!("stop:{pred}"))
            .unwrap_or_else(|| panic!("missing stop:{pred} in {events:?}"));
        let start = events
            .iter()
            .position(|e| e == &format!("start:{succ}"))
            .unwrap_or_else(|| panic!("missing start:{succ} in {events:?}"));
        assert!(stop < start, "stop:{pred} must precede start:{succ}: {events:?}");
    }

    #[tokio::test]
    async fn offline_and_shutdown_claim_once_and_finish_the_in_flight_write() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let (tx, mut replies) = mpsc::unbounded_channel();
        session.on_gateway_connected(tx);
        session.handle_control_frame(online_frame(7));
        wait_probe(&probe, "start:0").await;
        let (cancel, mailbox) = {
            let handle = session.sessions.get(&7).unwrap();
            (handle.cancel_token.clone(), handle.client_tx.downgrade())
        };
        let finish_write = probe.hold_request(&session, 7).await;
        let (release, offline) = probe.hold_offline(&session, 7).await;
        assert!(!probe.identity_at(0).is_active());

        let closing = session.clone();
        let close = tokio::task::spawn_blocking(move || closing.begin_runtime_close());
        let mut tasks = tokio::time::timeout(Duration::from_secs(2), close)
            .await
            .expect("offline callback must not hold the map or phase lock")
            .unwrap();
        assert_eq!(probe.inner.offline_count.load(Ordering::SeqCst), 1);
        assert_eq!(session.active_session_count(), 0);
        assert!(mailbox.upgrade().is_some(), "offline must retain the sender");
        assert!(!cancel.is_cancelled());
        resolve_control_rpc(&session);

        release.send(()).unwrap();
        offline.await.unwrap();
        assert!(cancel.is_cancelled());
        finish_write.send(()).unwrap();
        wait_probe(&probe, "stop:0").await;
        drain_join_set(&mut tasks, None, Duration::from_secs(2)).await;
        let sent = replies.try_recv().expect("in-flight request must reply");
        let mut buf = BytesMut::from(sent.as_ref());
        let reply = try_extract_frame(&mut buf).unwrap().unwrap();
        assert_eq!((reply.session_id, reply.serial), (7, 1));
        let events = probe.inner.snapshot();
        let index = |name: &str| events.iter().position(|e| e == name).unwrap();
        assert!(index("offline_return") < index("write_complete"));
        assert!(index("write_complete") < index("stop:0"));
        assert_eq!(session.pending_tail_count(), 0);
    }

    #[tokio::test]
    async fn revoked_waiter_skips_factory_before_offline_callback_returns() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        let mut completed = session.subscribe_generation_completed();
        connect(&session);
        session.handle_control_frame(online_frame(7));
        wait_probe(&probe, "start:0").await;
        let finish_stop = probe.hold_stop(0);
        session.handle_control_frame(online_frame(7));
        wait_probe(&probe, "stop:0").await;
        wait_waiting(&mut waiting, 7, 1).await;
        let cancel = session.sessions.get(&7).unwrap().cancel_token.clone();

        let (release, offline) = probe.hold_offline(&session, 7).await;
        finish_stop.wait().await;
        wait_completed(&mut completed, 7, 1).await;
        assert!(!cancel.is_cancelled());
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);
        assert_eq!(session.pending_tail_count(), 0);
        release.send(()).unwrap();
        offline.await.unwrap();
        assert!(cancel.is_cancelled());
        assert_eq!(probe.inner.offline_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn revoked_session_discards_queued_frames_without_stopping_during_offline() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let (tx, replies) = mpsc::unbounded_channel();
        session.on_gateway_connected(tx);
        session.handle_control_frame(online_frame(7));
        wait_probe(&probe, "start:0").await;
        let finish_write = probe.hold_request(&session, 7).await;
        session.dispatch_business_frame(client_request_frame(7, -2));
        let mailbox = session.sessions.get(&7).unwrap().client_tx.clone();
        assert_eq!(mailbox.capacity(), CLIENT_MAILBOX_SIZE - 1);

        let (release, offline) = probe.hold_offline(&session, 7).await;
        session.dispatch_business_frame(client_request_frame(7, -3));
        assert_eq!(mailbox.capacity(), CLIENT_MAILBOX_SIZE - 1);
        finish_write.send(()).unwrap();
        // 全部容量可用说明第二帧已经出队，此时仍在离线回调中。
        let permits = tokio::time::timeout(
            Duration::from_secs(2),
            mailbox.reserve_many(CLIENT_MAILBOX_SIZE),
        )
        .await
        .expect("queued frame must be discarded before cancellation")
        .expect("mailbox must stay open until offline returns");
        drop(permits);
        drop(mailbox);
        assert!(!probe.inner.snapshot().iter().any(|e| e == "stop:0"));
        release.send(()).unwrap();
        offline.await.unwrap();
        wait_probe(&probe, "stop:0").await;
        let events = probe.inner.snapshot();
        assert_eq!(replies.len(), 1, "only the in-flight request may reply");
        let offline_return = events.iter().position(|e| e == "offline_return").unwrap();
        let stop = events.iter().position(|e| e == "stop:0").unwrap();
        assert!(offline_return < stop);
    }

    #[tokio::test]
    async fn successor_waits_predecessor_stop_before_start_while_read_loop_resolves_rpc() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(7));
        wait_waiting(&mut waiting, 7, 0).await;
        wait_probe(&probe, "start:0").await;

        let release = probe.hold_stop(0);
        session.handle_control_frame(offline_frame(7));
        wait_probe(&probe, "stop:0").await;
        assert_eq!(probe.inner.offline_count.load(Ordering::SeqCst), 1);

        session.handle_control_frame(online_frame(7));
        wait_waiting(&mut waiting, 7, 1).await;
        resolve_control_rpc(&session);
        assert!(
            !probe.inner.snapshot().iter().any(|e| e == "start:1"),
            "successor must not start while predecessor on_stop is held"
        );

        release.wait().await;
        wait_probe(&probe, "start:1").await;
        assert_stop_before_start(&probe.inner.snapshot(), 0, 1);
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn duplicate_online_and_cancelled_intermediate_generation_preserve_chain() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(3));
        wait_waiting(&mut waiting, 3, 0).await;
        wait_probe(&probe, "start:0").await;

        let release_a = probe.hold_stop(0);
        session.handle_control_frame(online_frame(3));
        wait_waiting(&mut waiting, 3, 1).await;
        wait_probe(&probe, "stop:0").await;
        assert!(
            !probe.inner.snapshot().iter().any(|e| e == "start:1"),
            "duplicate online must not start before predecessor stop"
        );

        session.handle_control_frame(offline_frame(3));
        session.handle_control_frame(online_frame(3));
        wait_waiting(&mut waiting, 3, 2).await;
        assert!(
            !probe.inner.snapshot().iter().any(|e| e == "factory:1"),
            "cancelled intermediate generation must not factory/start"
        );
        assert!(
            !probe.inner.snapshot().iter().any(|e| e == "start:1"),
            "C must still be waiting; B must not have published completion early"
        );

        release_a.wait().await;
        wait_probe(&probe, "start:1").await;
        let events = probe.inner.snapshot();
        assert_stop_before_start(&events, 0, 1);
        // Factory ids increment only when create_session_delegate runs, so A=0 and C=1 when B skips.
        assert!(
            events.iter().any(|e| e == "factory:0") && events.iter().any(|e| e == "start:0"),
            "A must factory/start: {events:?}"
        );
        assert!(
            events.iter().any(|e| e == "factory:1") && events.iter().any(|e| e == "start:1"),
            "C must factory/start after A (id 1 because B skipped): {events:?}"
        );
        assert!(
            !events.iter().any(|e| e == "factory:2" || e == "start:2"),
            "B must not factory/start: {events:?}"
        );
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reconnect_preserves_tail_and_waits_predecessor() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(9));
        wait_waiting(&mut waiting, 9, 0).await;
        wait_probe(&probe, "start:0").await;

        let release_a = probe.hold_stop(0);
        session.on_gateway_disconnected();
        wait_probe(&probe, "stop:0").await;

        connect(&session);
        session.handle_control_frame(online_frame(9));
        wait_waiting(&mut waiting, 9, 1).await;
        assert!(!probe.inner.snapshot().iter().any(|e| e == "start:1"));

        release_a.wait().await;
        wait_probe(&probe, "start:1").await;
        assert_stop_before_start(&probe.inner.snapshot(), 0, 1);
    }

    #[tokio::test]
    async fn closing_rejects_admission_after_close_keeps_prior_tracked_and_resolves_rpc() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        let root = CancellationToken::new();
        session.set_root_cancel(root.clone());
        connect(&session);
        let dispatcher_cancel = CancellationToken::new();
        let dispatcher = session.start_server_dispatcher(dispatcher_cancel.clone());

        session.handle_control_frame(online_frame(4));
        wait_waiting(&mut waiting, 4, 0).await;
        wait_probe(&probe, "start:0").await;
        assert_eq!(session.active_session_count(), 1);
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);

        root.cancel();
        session.handle_control_frame(online_frame(8));
        assert_eq!(
            probe.inner.factory_count.load(Ordering::SeqCst),
            1,
            "root cancellation must reject admission"
        );

        probe.block_stop(0);
        let mut join_set = session.begin_runtime_close();
        wait_probe(&probe, "stop:0").await;
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);

        session.handle_control_frame(online_frame(4));
        session.handle_control_frame(online_frame(5));
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);

        resolve_control_rpc(&session);
        session.route_forwarded_frame(forwarded_push_req());
        assert!(
            session.test_events().contains(&"server_business_rejected"),
            "closing must reject server business enqueue"
        );
        assert!(!probe.inner.snapshot().iter().any(|e| e == "server_push"));

        drain_join_set(&mut join_set, None, Duration::ZERO).await;
        dispatcher_cancel.cancel();
        let _ = dispatcher.await;
        assert!(probe.inner.drops.load(Ordering::SeqCst) >= 1);
        assert_eq!(probe.inner.shutdown_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn shutdown_timeout_aborts_retired_waiting_with_empty_active_map() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(1));
        let _gen_1a = wait_next_waiting(&mut waiting, 1).await;
        wait_probe(&probe, "start:0").await;
        probe.block_stop(0);
        session.handle_control_frame(online_frame(1));
        let _gen_1b = wait_next_waiting(&mut waiting, 1).await;
        wait_probe(&probe, "stop:0").await;
        session.handle_control_frame(offline_frame(1));

        session.handle_control_frame(online_frame(2));
        let _gen_2a = wait_next_waiting(&mut waiting, 2).await;
        wait_probe(&probe, "start:1").await;
        probe.block_stop(1);
        session.handle_control_frame(online_frame(2));
        let _gen_2b = wait_next_waiting(&mut waiting, 2).await;
        wait_probe(&probe, "stop:1").await;
        session.handle_control_frame(offline_frame(2));

        assert_eq!(session.active_session_count(), 0);
        assert_eq!(
            probe.inner.factory_count.load(Ordering::SeqCst),
            2,
            "waiting generations must not factory before drain"
        );
        session.shutdown_with_timeout(Duration::ZERO).await;
        assert!(
            probe.inner.drops.load(Ordering::SeqCst) >= 2,
            "retired on_stop tasks must be aborted and joined"
        );
        assert_eq!(
            probe.inner.factory_count.load(Ordering::SeqCst),
            2,
            "waiting generations must not factory after abort"
        );
        assert_eq!(session.active_session_count(), 0);
        assert_eq!(probe.inner.shutdown_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fast_generation_complete_does_not_remove_successor_route() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(7));
        wait_waiting(&mut waiting, 7, 0).await;
        wait_probe(&probe, "start:0").await;
        assert_eq!(session.active_generation(7), Some(0));

        let hold = session.hold_next_complete();
        session.handle_control_frame(offline_frame(7));
        wait_probe(&probe, "stop:0").await;
        hold.enter.wait();
        assert_eq!(session.active_session_count(), 0);

        session.handle_control_frame(online_frame(7));
        let successor_gen = session
            .active_generation(7)
            .expect("successor must be in the map before predecessor cleanup");
        assert_ne!(successor_gen, 0, "generation must not be reused");
        assert_eq!(session.active_session_count(), 1);

        hold.exit.wait();
        wait_waiting(&mut waiting, 7, successor_gen).await;
        wait_probe(&probe, "start:1").await;
        assert_eq!(session.active_generation(7), Some(successor_gen));
        assert_eq!(session.active_session_count(), 1);
        assert_stop_before_start(&probe.inner.snapshot(), 0, 1);
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_cannot_late_publish_admitted_handle() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        connect(&session);

        let hold = session.hold_next_admission();
        let admitted = session.clone();
        let join = tokio::task::spawn_blocking(move || {
            admitted.handle_control_frame(online_frame(11));
        });
        hold.enter.wait();
        let mut join_set = session.begin_runtime_close();
        hold.exit.wait();
        join.await.expect("admission thread");

        assert_eq!(session.active_session_count(), 0);
        assert_eq!(session.active_generation(11), None);
        assert_eq!(session.pending_tail_count(), 0);
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 0);
        drain_join_set(&mut join_set, None, Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn completed_distinct_sids_release_tail_entries() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        let mut completed = session.subscribe_generation_completed();
        connect(&session);

        session.handle_control_frame(online_frame(10));
        let gen_a = wait_next_waiting(&mut waiting, 10).await;
        wait_probe(&probe, "start:0").await;
        assert_eq!(session.pending_tail_count(), 1);

        session.handle_control_frame(offline_frame(10));
        wait_probe(&probe, "stop:0").await;
        wait_completed(&mut completed, 10, gen_a).await;
        assert_eq!(session.pending_tail_count(), 0);
        assert_eq!(session.active_session_count(), 0);

        session.handle_control_frame(online_frame(11));
        let gen_b = wait_next_waiting(&mut waiting, 11).await;
        wait_probe(&probe, "start:1").await;
        assert_ne!(gen_a, gen_b, "generations are session-wide unique");
        assert_eq!(session.pending_tail_count(), 1);

        session.handle_control_frame(offline_frame(11));
        wait_probe(&probe, "stop:1").await;
        wait_completed(&mut completed, 11, gen_b).await;
        assert_eq!(session.pending_tail_count(), 0);
        assert_eq!(session.active_session_count(), 0);
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn factory_receives_identity_for_admitted_sid() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(7));
        wait_waiting(&mut waiting, 7, 0).await;
        wait_probe(&probe, "start:0").await;

        let identity = probe.identity_at(0);
        assert_eq!(identity.session_id(), 7);
        assert!(identity.is_active());
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn identity_revoked_before_offline_callback_and_successor_factory() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(7));
        wait_waiting(&mut waiting, 7, 0).await;
        wait_probe(&probe, "start:0").await;
        let old = probe.identity_at(0);
        assert!(old.is_active());

        let release = probe.hold_stop(0);
        session.handle_control_frame(offline_frame(7));
        wait_probe(&probe, "offline:7").await;
        assert!(
            probe
                .inner
                .snapshot()
                .iter()
                .any(|e| e == "offline_inactive:7"),
            "identity must be inactive before on_session_offline: {:?}",
            probe.inner.snapshot()
        );
        assert!(
            !probe
                .inner
                .snapshot()
                .iter()
                .any(|e| e == "offline_active:7"),
            "revoked identity must not be active during offline callback"
        );
        assert!(!old.is_active());
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);

        session.handle_control_frame(online_frame(7));
        wait_waiting(&mut waiting, 7, 1).await;
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);
        assert!(!old.is_active());

        release.wait().await;
        wait_probe(&probe, "start:1").await;
        let successor = probe.identity_at(1);
        assert_eq!(successor.session_id(), 7);
        assert!(successor.is_active());
        assert!(!old.is_active());
        assert_stop_before_start(&probe.inner.snapshot(), 0, 1);
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn old_identity_cannot_revive_after_sid_reuse() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        let mut completed = session.subscribe_generation_completed();
        connect(&session);

        session.handle_control_frame(online_frame(9));
        wait_waiting(&mut waiting, 9, 0).await;
        wait_probe(&probe, "start:0").await;
        let old = probe.identity_at(0);

        session.handle_control_frame(offline_frame(9));
        wait_probe(&probe, "stop:0").await;
        wait_completed(&mut completed, 9, 0).await;
        assert!(!old.is_active());

        session.handle_control_frame(online_frame(9));
        wait_waiting(&mut waiting, 9, 1).await;
        wait_probe(&probe, "start:1").await;
        let reused = probe.identity_at(1);
        assert_eq!(reused.session_id(), old.session_id());
        assert!(reused.is_active());
        assert!(!old.is_active(), "sid reuse must not revive the old credential");
    }

    #[tokio::test]
    async fn old_identity_cannot_revive_after_gateway_reconnect() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        connect(&session);

        session.handle_control_frame(online_frame(9));
        wait_waiting(&mut waiting, 9, 0).await;
        wait_probe(&probe, "start:0").await;
        let old = probe.identity_at(0);
        assert!(old.is_active());

        let release = probe.hold_stop(0);
        session.on_gateway_disconnected();
        wait_probe(&probe, "offline:9").await;
        assert!(!old.is_active());
        assert!(
            probe
                .inner
                .snapshot()
                .iter()
                .any(|e| e == "offline_inactive:9")
        );

        connect(&session);
        session.handle_control_frame(online_frame(9));
        wait_waiting(&mut waiting, 9, 1).await;
        assert!(!old.is_active());
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);

        release.wait().await;
        wait_probe(&probe, "start:1").await;
        let successor = probe.identity_at(1);
        assert_eq!(successor.session_id(), 9);
        assert!(successor.is_active());
        assert!(!old.is_active(), "gateway reconnect must not revive the old credential");
    }

    #[tokio::test]
    async fn old_identity_cannot_revive_after_root_shutdown() {
        let session = BackendSession::new(0, 1);
        let probe = LifecycleProbe::new();
        session.set_delegate(probe.clone());
        let mut waiting = session.subscribe_generation_waiting();
        let root = CancellationToken::new();
        session.set_root_cancel(root.clone());
        connect(&session);

        session.handle_control_frame(online_frame(4));
        wait_waiting(&mut waiting, 4, 0).await;
        wait_probe(&probe, "start:0").await;
        let identity = probe.identity_at(0);
        assert!(identity.is_active());

        root.cancel();
        assert!(
            !identity.is_active(),
            "root cancel must deactivate the issued identity before close drain"
        );

        let mut join_set = session.begin_runtime_close();
        wait_probe(&probe, "offline:4").await;
        assert!(!identity.is_active());
        assert!(
            probe
                .inner
                .snapshot()
                .iter()
                .any(|e| e == "offline_inactive:4")
        );
        session.handle_control_frame(online_frame(4));
        assert_eq!(probe.inner.factory_count.load(Ordering::SeqCst), 1);
        assert!(!identity.is_active());
        drain_join_set(&mut join_set, None, Duration::from_secs(2)).await;
        assert!(!identity.is_active());
    }

    fn appearance_msg() -> MessageType {
        MessageType::TownInternalTownUpdateAppearanceReq(Default::default())
    }

    fn forwarded_response_frame(source: ServerSource, serial: i32, msg: MessageType) -> BackendFrame {
        let (msg_id, payload) = encode_message(&msg).unwrap();
        let inner = encode_frame(
            BACKEND_CMD_BUSINESS,
            msg_id as u16,
            serial,
            0,
            &payload,
        );
        control_push_frame(MessageType::GatewayInternalForwardToServerReq(
            ForwardToServerReq {
                target_service_id: 0,
                target_instance_id: 1,
                payload: inner.to_vec(),
                source_service_id: source.service_id,
                source_instance_id: source.instance_id as u32,
            },
        ))
    }

    fn gateway_error_control_frame(serial: i32, code: u32, message: &str) -> BackendFrame {
        let msg = MessageType::GatewayClientGatewayErrorResp(
            protocol::gateway_client::GatewayErrorResp {
                code,
                message: message.to_string(),
            },
        );
        let (msg_id, payload) = encode_message(&msg).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    fn ordinary_control_reply_frame(serial: i32) -> BackendFrame {
        let (msg_id, payload) = encode_message(&appearance_msg()).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial,
            session_id: 0,
            payload: payload.into(),
        }
    }

    async fn spawn_request_server(
        session: &Arc<BackendSession>,
        target: ServerSource,
    ) -> (tokio::task::JoinHandle<Result<MessageType, RpcError>>, i32) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        session.set_gateway_tx(tx);
        let join = tokio::spawn({
            let session = session.clone();
            async move {
                session
                    .request_server_timeout(target, appearance_msg(), Duration::from_secs(2))
                    .await
            }
        });
        let sent = rx.recv().await.expect("server request should be sent");
        let mut buf = BytesMut::from(sent.as_ref());
        let frame = try_extract_frame(&mut buf)
            .unwrap()
            .expect("outer control frame");
        assert!(frame.serial < 0, "request serial must be negative");
        (join, -frame.serial)
    }

    #[tokio::test]
    async fn request_server_rejects_wrong_forwarded_source_then_completes_on_matching_source() {
        let session = BackendSession::new(0, 1);
        let target = ServerSource::new(2, 3);
        let (join, request_id) = spawn_request_server(&session, target).await;

        session.handle_control_frame(forwarded_response_frame(
            ServerSource::new(2, 99),
            request_id,
            MessageType::GatewayClientGatewayErrorResp(protocol::gateway_client::GatewayErrorResp {
                code: 2,
                message: "unreachable".to_string(),
            }),
        ));

        session.handle_control_frame(forwarded_response_frame(
            target,
            request_id,
            appearance_msg(),
        ));

        let result = join.await.expect("request task");
        assert!(matches!(
            result,
            Ok(MessageType::TownInternalTownUpdateAppearanceReq(_))
        ));
    }

    #[tokio::test]
    async fn request_server_rejects_ordinary_control_reply_but_completes_on_gateway_error() {
        let session = BackendSession::new(0, 1);
        let target = ServerSource::new(2, 3);
        let (join, request_id) = spawn_request_server(&session, target).await;

        session.handle_control_frame(ordinary_control_reply_frame(request_id));
        session.handle_control_frame(gateway_error_control_frame(
            request_id,
            1,
            "no available service",
        ));

        match join.await.expect("request task") {
            Err(RpcError::Gateway { code, message }) => {
                assert_eq!(code, 1);
                assert_eq!(message, "no available service");
            }
            Ok(_) => panic!("ordinary control reply must not complete server pending as success"),
            Err(RpcError::Decode { msg_id, message }) => {
                panic!("ordinary control decode must not consume server pending msg_id={msg_id} {message}")
            }
            Err(err) => panic!("expected gateway error, got {err}"),
        }
    }
}
