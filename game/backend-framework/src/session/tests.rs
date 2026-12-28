use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use prost::Message;
use protocol::gateway_internal::{
    ForwardToServerReq, ServerOfflinePush, ServerOnlinePush, SessionOfflinePush, SessionOnlinePush,
};
use protocol::message_map::{MessageType, decode_message, encode_message};
use tokio::sync::{Barrier, Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::dispatch::CLIENT_MAILBOX_SIZE;
use super::{BackendSession, ServerWork};
use crate::codec::{
    BACKEND_HEADER_SIZE, BackendFrame, COMPRESSION_OFFSET, MAX_PACKET_SIZE, encode_frame,
    try_extract_frame,
};
use crate::connection_identity::ConnectionIdentity;
use crate::delegate::{BackendDelegate, common_error_response};
use crate::handler::MessageHandler;
use crate::lifecycle::drain_join_set;
use crate::rpc::{PendingOrigin, PendingResponse, RpcError};
use crate::server_source::ServerSource;
use crate::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME, SERVICE_ID_TOWN};
use crate::session_delegate::SessionDelegate;
use crate::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};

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

    async fn on_server_push(&self, _source: ServerSource, _msg: MessageType) -> anyhow::Result<()> {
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
    let work = |generation| ServerWork {
        source,
        inner: appearance_push_frame(),
        generation,
        game_lifetime: None,
    };
    let generation = session.gateway_generation.load(Ordering::SeqCst);

    dispatch_tx.send(work(generation)).unwrap();
    wait_for_pushes(&delegate, 1).await;

    session.on_gateway_disconnected();
    dispatch_tx.send(work(generation)).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(delegate.pushes.load(Ordering::SeqCst), 1);

    let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
    session.on_gateway_connected(gateway_tx);
    let generation = session.gateway_generation.load(Ordering::SeqCst);
    dispatch_tx.send(work(generation)).unwrap();
    wait_for_pushes(&delegate, 2).await;

    shutdown.cancel();
    let _ = dispatcher.await;
}

#[test]
fn client_frame_with_response_serial_cannot_resolve_rpc() {
    let session = BackendSession::new(0, 1);
    let request_id = session.rpc.next_request_id();
    let (tx, mut rx) = oneshot::channel::<PendingResponse>();
    session
        .rpc
        .insert_pending(request_id, PendingOrigin::Gateway, tx);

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
    )
    .unwrap();
    ForwardToServerReq {
        target_service_id: 0,
        target_instance_id: 1,
        payload: payload.to_vec(),
        source_service_id: 2,
        source_instance_id: 3,
    }
}

#[test]
fn forwarded_frame_with_unknown_compression_is_not_dispatched_or_resolved() {
    let session = BackendSession::new(0, 1);
    let (dispatch_tx, mut dispatch_rx) = mpsc::unbounded_channel();
    assert!(session.server_dispatch_tx.set(dispatch_tx).is_ok());

    let mut invalid_push = forwarded_push_req();
    invalid_push.payload[COMPRESSION_OFFSET] = 1;
    session.handle_control_frame(control_push_frame(
        MessageType::GatewayInternalForwardToServerReq(invalid_push),
    ));
    assert!(dispatch_rx.try_recv().is_err());

    session.handle_control_frame(control_push_frame(
        MessageType::GatewayInternalForwardToServerReq(forwarded_push_req()),
    ));
    let work = dispatch_rx
        .try_recv()
        .expect("expected valid forwarded push");
    assert_eq!(work.inner.msg_id, appearance_push_frame().msg_id);
    assert_eq!(work.inner.serial, 0);

    let target = ServerSource::new(2, 3);
    let request_id = session.rpc.next_request_id();
    let (reply_tx, mut reply_rx) = oneshot::channel();
    session
        .rpc
        .insert_pending(request_id, PendingOrigin::Server(target), reply_tx);

    let mut invalid_reply = forwarded_push_req();
    let reply = encode_frame(
        BACKEND_CMD_BUSINESS,
        work.inner.msg_id,
        request_id,
        0,
        &work.inner.payload,
    )
    .unwrap();
    invalid_reply.payload = reply.to_vec();
    invalid_reply.payload[COMPRESSION_OFFSET] = 1;
    session.handle_control_frame(control_push_frame(
        MessageType::GatewayInternalForwardToServerReq(invalid_reply),
    ));
    assert!(matches!(
        reply_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    session.handle_control_frame(forwarded_response_frame(
        target,
        request_id,
        appearance_msg(),
    ));
    assert!(matches!(
        reply_rx.try_recv(),
        Ok(PendingResponse::Message(
            MessageType::TownInternalTownUpdateAppearanceReq(_)
        ))
    ));
}

async fn wait_waiting(rx: &mut mpsc::UnboundedReceiver<(u32, u64)>, sid: u32, generation: u64) {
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

async fn wait_completed(rx: &mut mpsc::UnboundedReceiver<(u32, u64)>, sid: u32, generation: u64) {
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
    server_push_release: StdMutex<Option<oneshot::Receiver<()>>>,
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
                server_push_release: StdMutex::new(None),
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
        let barrier = self
            .inner
            .stop_barriers
            .lock()
            .unwrap()
            .get(&self.id)
            .cloned();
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

    fn on_server_offline(&self, service_id: u32, instance_id: u32) {
        self.inner
            .push(format!("server_offline:{service_id}:{instance_id}"));
    }

    async fn on_server_request(
        &self,
        source: ServerSource,
        msg: MessageType,
    ) -> anyhow::Result<MessageType> {
        let MessageType::TownInternalTownEnterSceneReq(req) = msg else {
            anyhow::bail!("unexpected server request");
        };
        self.inner.push(format!(
            "town_enter:{}:{}:{}",
            source.service_id, source.instance_id, req.enter_id
        ));
        Ok(MessageType::TownInternalTownEnterSceneResp(
            Default::default(),
        ))
    }

    async fn on_server_push(&self, _source: ServerSource, msg: MessageType) -> anyhow::Result<()> {
        if matches!(msg, MessageType::BattleInternalBattleResultReq(_)) {
            self.inner.push("battle_result");
            return Ok(());
        }
        let wait = self.inner.server_push_release.lock().unwrap().take();
        if let Some(wait) = wait {
            self.inner.push("server_push_held");
            let _ = wait.await;
            self.inner.push("server_push_released");
        } else {
            self.inner.push("server_push");
        }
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
    session
        .rpc
        .insert_pending(request_id, PendingOrigin::Gateway, tx);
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
    assert!(
        stop < start,
        "stop:{pred} must precede start:{succ}: {events:?}"
    );
}

#[tokio::test]
async fn full_client_mailbox_replies_only_to_requests_with_the_original_error() {
    let session = BackendSession::new(0, 1);
    let probe = LifecycleProbe::new();
    session.set_delegate(probe.clone());
    let (tx, mut replies) = mpsc::unbounded_channel();
    session.on_gateway_connected(tx);
    session.handle_control_frame(online_frame(7));
    wait_probe(&probe, "start:0").await;
    let finish_write = probe.hold_request(&session, 7).await;

    for id in 2..=257 {
        session.dispatch_business_frame(client_request_frame(7, -id));
    }
    assert!(replies.is_empty(), "all 256 requests must fit");
    assert_eq!(session.sessions.get(&7).unwrap().client_tx.capacity(), 0);
    session.dispatch_business_frame(client_request_frame(7, 0));
    session.dispatch_business_frame(client_request_frame(7, -258));
    let sent = replies.try_recv().expect("mailbox full reply");
    let mut buf = BytesMut::from(sent.as_ref());
    let reply = try_extract_frame(&mut buf).unwrap().unwrap();
    assert_eq!(
        (reply.cmd, reply.session_id, reply.serial),
        (BACKEND_CMD_BUSINESS, 7, 258)
    );
    let MessageType::GameCommonErrorResp(error) =
        decode_message(reply.msg_id as u32, &reply.payload).unwrap()
    else {
        panic!("expected CommonErrorResp");
    };
    assert_eq!(error.code, -1);
    assert_eq!(error.message, "internal error: mailbox full");
    assert!(replies.is_empty());

    session.handle_control_frame(offline_frame(7));
    finish_write.send(()).unwrap();
    session.shutdown().await;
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
    assert!(
        mailbox.upgrade().is_some(),
        "offline must retain the sender"
    );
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
    assert!(
        !old.is_active(),
        "sid reuse must not revive the old credential"
    );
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
    assert!(
        !old.is_active(),
        "gateway reconnect must not revive the old credential"
    );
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

#[tokio::test]
async fn oversized_business_frames_and_server_envelopes_are_not_queued() {
    let session = BackendSession::new(0, 1);
    let (tx, mut rx) = mpsc::unbounded_channel();
    session.set_gateway_tx(tx);
    let target = ServerSource::new(2, 3);
    let max_payload = MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE;
    let mut large = protocol::game::CommonErrorResp {
        code: 0,
        message: "x".repeat(max_payload),
    };
    let message_overhead = large.encoded_len() - large.message.len();
    large.message.truncate(max_payload - message_overhead + 1);
    assert_eq!(large.encoded_len(), max_payload + 1);
    session.send_msg(&MessageType::GameCommonErrorResp(large.clone()), 0, 42);
    assert!(rx.is_empty());

    large.message.pop();
    let large = MessageType::GameCommonErrorResp(large);
    let (id, payload) = encode_message(&large).unwrap();
    assert_eq!(
        encode_frame(BACKEND_CMD_BUSINESS, id as u16, 0, 0, &payload)
            .unwrap()
            .len(),
        MAX_PACKET_SIZE as usize
    );
    assert!(session.send_server_msg(target, &large, 0).is_err());
    assert!(rx.is_empty());
    let result = session
        .request_server_timeout(target, large, Duration::from_secs(1))
        .await;
    assert!(matches!(result, Err(RpcError::Send(message)) if message.contains("frame too large")));
    assert!(rx.is_empty());

    session.send_msg(&appearance_msg(), 0, 42);
    let data = rx.try_recv().unwrap();
    let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
        .unwrap()
        .unwrap();
    assert_eq!((frame.cmd, frame.session_id), (BACKEND_CMD_BUSINESS, 42));
    session
        .send_server_msg(target, &appearance_msg(), 0)
        .unwrap();
    let data = rx.try_recv().unwrap();
    let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
        .unwrap()
        .unwrap();
    assert_eq!(frame.cmd, BACKEND_CMD_CONTROL);
    let MessageType::GatewayInternalForwardToServerReq(forwarded) =
        decode_message(frame.msg_id.into(), &frame.payload).unwrap()
    else {
        panic!("expected forward envelope");
    };
    assert_eq!(
        (forwarded.target_service_id, forwarded.target_instance_id),
        (target.service_id, target.instance_id)
    );
    let inner = try_extract_frame(&mut BytesMut::from(forwarded.payload.as_slice()))
        .unwrap()
        .unwrap();
    assert_eq!(inner.cmd, BACKEND_CMD_BUSINESS);
    assert!(matches!(
        decode_message(inner.msg_id.into(), &inner.payload).unwrap(),
        MessageType::TownInternalTownUpdateAppearanceReq(_)
    ));
}

fn forwarded_response_frame(source: ServerSource, serial: i32, msg: MessageType) -> BackendFrame {
    let (msg_id, payload) = encode_message(&msg).unwrap();
    let inner = encode_frame(BACKEND_CMD_BUSINESS, msg_id as u16, serial, 0, &payload).unwrap();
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
    let msg =
        MessageType::GatewayClientGatewayErrorResp(protocol::gateway_client::GatewayErrorResp {
            code,
            message: message.to_string(),
        });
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
    for (code, message) in [
        (1, "no available service"),
        (413, "forwarded frame too large"),
    ] {
        let session = BackendSession::new(0, 1);
        let target = ServerSource::new(2, 3);
        let (join, request_id) = spawn_request_server(&session, target).await;

        session.handle_control_frame(ordinary_control_reply_frame(request_id));
        session.handle_control_frame(gateway_error_control_frame(request_id, code, message));

        match join.await.expect("request task") {
            Err(RpcError::Gateway {
                code: reply_code,
                message: reply_message,
            }) => {
                assert_eq!(reply_code, code);
                assert_eq!(reply_message, message);
            }
            Ok(_) => panic!("ordinary control reply must not complete server pending as success"),
            Err(RpcError::Decode { msg_id, message }) => {
                panic!(
                    "ordinary control decode must not consume server pending msg_id={msg_id} {message}"
                )
            }
            Err(err) => panic!("expected gateway error, got {err}"),
        }
    }
}

#[tokio::test]
async fn queued_town_enter_is_revoked_across_game_offline_and_online_on_the_same_gateway() {
    let session = BackendSession::new(SERVICE_ID_TOWN, 1);
    let probe = LifecycleProbe::new();
    session.set_delegate(probe.clone());
    let (tx, _replies) = mpsc::unbounded_channel();
    session.on_gateway_connected(tx);
    let shutdown = CancellationToken::new();
    let dispatcher = session.start_server_dispatcher(shutdown.clone());
    let (release, wait) = oneshot::channel();
    *probe.inner.server_push_release.lock().unwrap() = Some(wait);

    let forward = |serial, msg: MessageType| {
        let (msg_id, payload) = encode_message(&msg).unwrap();
        let inner = encode_frame(BACKEND_CMD_BUSINESS, msg_id as u16, serial, 0, &payload).unwrap();
        session.handle_control_frame(control_push_frame(
            MessageType::GatewayInternalForwardToServerReq(ForwardToServerReq {
                target_service_id: SERVICE_ID_TOWN,
                target_instance_id: 1,
                source_service_id: SERVICE_ID_GAME,
                source_instance_id: 3,
                payload: inner.to_vec(),
            }),
        ));
    };
    forward(0, appearance_msg());
    wait_probe(&probe, "server_push_held").await;
    let enter = |enter_id| {
        MessageType::TownInternalTownEnterSceneReq(protocol::town_internal::TownEnterSceneReq {
            enter_id,
            ..Default::default()
        })
    };
    forward(-1, enter(42));
    session.handle_control_frame(forwarded_response_frame(
        ServerSource::new(SERVICE_ID_GAME, 4),
        -2,
        enter(43),
    ));
    session.handle_control_frame(control_push_frame(
        MessageType::GatewayInternalServerOfflinePush(ServerOfflinePush {
            service_id: SERVICE_ID_GAME,
            instance_id: 3,
        }),
    ));
    assert_eq!(
        probe.inner.snapshot(),
        ["server_push_held", "server_offline:0:3"]
    );

    session.handle_control_frame(control_push_frame(
        MessageType::GatewayInternalServerOnlinePush(ServerOnlinePush {
            service_id: SERVICE_ID_GAME,
            instance_id: 3,
        }),
    ));
    forward(-3, enter(44));
    release.send(()).unwrap();
    wait_probe(&probe, "town_enter:0:3:44").await;
    assert_eq!(
        probe.inner.snapshot(),
        [
            "server_push_held",
            "server_offline:0:3",
            "server_push_released",
            "town_enter:0:4:43",
            "town_enter:0:3:44"
        ]
    );
    // Exercise the receiver in isolation. After revocation, a gateway-stamped forward
    // starts a fresh lifetime even without an explicit Online in this test.
    session.handle_control_frame(control_push_frame(
        MessageType::GatewayInternalServerOfflinePush(ServerOfflinePush {
            service_id: SERVICE_ID_GAME,
            instance_id: 3,
        }),
    ));
    forward(-4, enter(45));
    wait_probe(&probe, "town_enter:0:3:45").await;
    shutdown.cancel();
    dispatcher.await.unwrap();
}

#[tokio::test]
async fn game_keeps_queued_battle_result_after_battle_offline() {
    let session = BackendSession::new(SERVICE_ID_GAME, 1);
    let probe = LifecycleProbe::new();
    session.set_delegate(probe.clone());
    connect(&session);
    let shutdown = CancellationToken::new();
    let dispatcher = session.start_server_dispatcher(shutdown.clone());
    session.handle_control_frame(forwarded_response_frame(
        ServerSource::new(SERVICE_ID_BATTLE, 3),
        0,
        MessageType::BattleInternalBattleResultReq(Default::default()),
    ));
    session.handle_control_frame(control_push_frame(
        MessageType::GatewayInternalServerOfflinePush(ServerOfflinePush {
            service_id: SERVICE_ID_BATTLE,
            instance_id: 3,
        }),
    ));
    wait_probe(&probe, "battle_result").await;
    assert_eq!(
        probe.inner.snapshot(),
        ["server_offline:1:3", "battle_result"]
    );
    shutdown.cancel();
    dispatcher.await.unwrap();
}

#[tokio::test]
async fn blocked_server_dispatcher_keeps_pushes_serial_while_forwarded_rpc_completes() {
    let session = BackendSession::new(0, 1);
    let probe = LifecycleProbe::new();
    session.set_delegate(probe.clone());
    connect(&session);
    let shutdown = CancellationToken::new();
    let dispatcher = session.start_server_dispatcher(shutdown.clone());
    let (release, wait) = oneshot::channel();
    *probe.inner.server_push_release.lock().unwrap() = Some(wait);
    session.route_forwarded_frame(forwarded_push_req());
    wait_probe(&probe, "server_push_held").await;
    session.route_forwarded_frame(forwarded_push_req());

    let target = ServerSource::new(2, 3);
    let (join, request_id) = spawn_request_server(&session, target).await;
    session.handle_control_frame(forwarded_response_frame(
        target,
        request_id,
        appearance_msg(),
    ));
    assert!(matches!(
        join.await.expect("request task"),
        Ok(MessageType::TownInternalTownUpdateAppearanceReq(_))
    ));
    assert!(!probe.inner.snapshot().iter().any(|e| e == "server_push"));

    release.send(()).unwrap();
    wait_probe(&probe, "server_push").await;
    let events = probe.inner.snapshot();
    assert_eq!(
        events.iter().map(String::as_str).collect::<Vec<_>>(),
        ["server_push_held", "server_push_released", "server_push"]
    );
    shutdown.cancel();
    dispatcher.await.unwrap();
}
