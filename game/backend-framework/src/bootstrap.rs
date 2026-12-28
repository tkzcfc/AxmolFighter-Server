use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::delegate::BackendDelegate;
use crate::gateway_client::GatewayClient;
use crate::lifecycle::{GRACEFUL_SHUTDOWN_TIMEOUT, drain_join_set, join_or_abort};
use crate::session::BackendSession;

/// 后端服务启动配置。
pub struct BackendConfig {
    pub service_id: u32,
    pub instance_id: u32,
    pub gateway_addr: String,
    pub reconnect_interval: Duration,
    pub auth_token: String,
}

/// 启动后的运行时句柄。
pub struct BackendRuntime {
    pub session: Arc<BackendSession>,
    gw_task: JoinHandle<()>,
    server_dispatch_task: JoinHandle<()>,
    shutdown: CancellationToken,
    dispatcher_cancel: CancellationToken,
}

/// 业务层可请求后端运行时退出的轻量句柄。
#[derive(Clone)]
pub struct ShutdownHandle {
    shutdown: CancellationToken,
}

impl ShutdownHandle {
    pub fn new(shutdown: CancellationToken) -> Self {
        Self { shutdown }
    }

    pub fn request_shutdown(&self) {
        self.shutdown.cancel();
    }
}

impl BackendRuntime {
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// 优雅关闭:Closing → 取消 session/dispatcher → 同deadline 回收 → 再停网关 → 最后 on_shutdown 一次。
    pub async fn shutdown(self) {
        self.shutdown_with_timeout(GRACEFUL_SHUTDOWN_TIMEOUT).await;
    }

    async fn shutdown_with_timeout(self, timeout: Duration) {
        let mut join_set = self.session.begin_runtime_close();
        self.dispatcher_cancel.cancel();
        drain_join_set(&mut join_set, Some(self.server_dispatch_task), timeout).await;
        self.shutdown.cancel();
        join_or_abort(self.gw_task, timeout).await;
        self.session.clear_gateway_tx();
        if let Some(delegate) = self.session.delegate().cloned() {
            delegate.on_shutdown().await;
        }
        self.session.mark_stopped();
    }
}

pub fn spawn_backend<F>(config: BackendConfig, delegate_factory: F) -> BackendRuntime
where
    F: FnOnce(Arc<BackendSession>, ShutdownHandle) -> Arc<dyn BackendDelegate>,
{
    let shutdown = CancellationToken::new();
    let session = BackendSession::new(config.service_id, config.instance_id);
    session.set_root_cancel(shutdown.clone());
    let delegate = delegate_factory(session.clone(), ShutdownHandle::new(shutdown.clone()));
    session.set_delegate(delegate);

    let dispatcher_cancel = shutdown.child_token();
    let server_dispatch_task = session.start_server_dispatcher(dispatcher_cancel.clone());

    let gw_client = GatewayClient::new(
        config.gateway_addr,
        config.service_id,
        config.instance_id,
        config.reconnect_interval,
        config.auth_token,
        shutdown.clone(),
    );

    let session_for_task = session.clone();
    let gw_task = tokio::spawn(async move {
        gw_client.run(session_for_task).await;
    });

    BackendRuntime {
        session,
        gw_task,
        server_dispatch_task,
        shutdown,
        dispatcher_cancel,
    }
}

/// 等待关闭信号(Ctrl+C 或 Unix 下的 SIGTERM)。
pub async fn wait_for_shutdown_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => { info!("received Ctrl+C"); }
            _ = sigterm.recv() => { info!("received SIGTERM"); }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        info!("received Ctrl+C");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{BackendFrame, encode_frame};
    use crate::handler::MessageHandler;
    use crate::server_source::ServerSource;
    use crate::session_delegate::SessionDelegate;
    use crate::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
    use async_trait::async_trait;
    use protocol::message_map::{MessageType, encode_message};
    use std::sync::{Mutex, Weak};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    use tokio::sync::mpsc;

    struct DropProbe {
        dropped: Arc<AtomicUsize>,
        inner: Arc<RuntimeInner>,
        label: &'static str,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
            self.inner.events.lock().unwrap().push(self.label);
            self.inner.signal.notify_waiters();
        }
    }

    struct RuntimeInner {
        events: Mutex<Vec<&'static str>>,
        signal: Notify,
        shutdown_count: AtomicUsize,
        block_stop: AtomicUsize,
        block_push: AtomicUsize,
        drops: AtomicUsize,
        session: Mutex<Option<Weak<BackendSession>>>,
    }

    #[derive(Clone)]
    struct RuntimeProbe {
        inner: Arc<RuntimeInner>,
    }

    impl RuntimeProbe {
        fn new() -> Self {
            Self {
                inner: Arc::new(RuntimeInner {
                    events: Mutex::new(Vec::new()),
                    signal: Notify::new(),
                    shutdown_count: AtomicUsize::new(0),
                    block_stop: AtomicUsize::new(0),
                    block_push: AtomicUsize::new(0),
                    drops: AtomicUsize::new(0),
                    session: Mutex::new(None),
                }),
            }
        }

        fn push(&self, event: &'static str) {
            self.inner.events.lock().unwrap().push(event);
            self.inner.signal.notify_waiters();
        }

        fn snapshot(&self) -> Vec<&'static str> {
            self.inner.events.lock().unwrap().clone()
        }

        fn bind_session(&self, session: &Arc<BackendSession>) {
            *self.inner.session.lock().unwrap() = Some(Arc::downgrade(session));
        }

        async fn wait_contains(&self, needle: &'static str) {
            loop {
                let notified = self.inner.signal.notified();
                if self.inner.events.lock().unwrap().iter().any(|e| *e == needle) {
                    return;
                }
                notified.await;
            }
        }
    }

    struct ProbeSession {
        inner: Arc<RuntimeInner>,
    }

    impl Drop for ProbeSession {
        fn drop(&mut self) {
            self.inner.drops.fetch_add(1, Ordering::SeqCst);
            self.inner.events.lock().unwrap().push("session_drop");
            self.inner.signal.notify_waiters();
        }
    }

    #[async_trait]
    impl SessionDelegate for ProbeSession {
        async fn on_start(&self) {
            self.inner.events.lock().unwrap().push("session_start");
            self.inner.signal.notify_waiters();
        }

        async fn on_client_request(&self, _msg: MessageType) -> anyhow::Result<MessageType> {
            Err(anyhow::anyhow!("unused"))
        }

        async fn on_stop(&self) {
            self.inner.events.lock().unwrap().push("session_stop");
            self.inner.signal.notify_waiters();
            if self.inner.block_stop.load(Ordering::SeqCst) != 0 {
                std::future::pending::<()>().await;
            }
        }
    }

    #[async_trait]
    impl BackendDelegate for RuntimeProbe {
        fn create_session_delegate(
            &self,
            _session_id: u32,
            _session: Arc<BackendSession>,
            _identity: crate::connection_identity::ConnectionIdentity,
        ) -> Box<dyn SessionDelegate> {
            Box::new(ProbeSession {
                inner: self.inner.clone(),
            })
        }

        async fn on_server_push(
            &self,
            _source: ServerSource,
            _msg: MessageType,
        ) -> anyhow::Result<()> {
            self.push("dispatcher_enter");
            if self.inner.block_push.load(Ordering::SeqCst) != 0 {
                std::future::pending::<()>().await;
            }
            self.push("dispatcher_push");
            Ok(())
        }

        async fn on_shutdown(&self) {
            let dispatcher_exited = self
                .inner
                .session
                .lock()
                .unwrap()
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|session| session.test_events().contains(&"dispatcher_exit"));
            if dispatcher_exited {
                self.push("dispatcher_exit");
            }
            self.inner.shutdown_count.fetch_add(1, Ordering::SeqCst);
            self.push("on_shutdown");
        }
    }

    fn online_frame(session_id: u32) -> BackendFrame {
        let (msg_id, payload) = encode_message(&MessageType::GatewayInternalSessionOnlinePush(
            protocol::gateway_internal::SessionOnlinePush { session_id },
        ))
        .unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial: 0,
            session_id: 0,
            payload: payload.into(),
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

    fn forwarded_push_frame() -> BackendFrame {
        let inner = appearance_push_frame();
        let req = protocol::gateway_internal::ForwardToServerReq {
            target_service_id: 0,
            target_instance_id: 1,
            payload: encode_frame(
                inner.cmd,
                inner.msg_id,
                inner.serial,
                inner.session_id,
                &inner.payload,
            )
            .unwrap()
            .to_vec(),
            source_service_id: 2,
            source_instance_id: 3,
        };
        let (msg_id, payload) =
            encode_message(&MessageType::GatewayInternalForwardToServerReq(req)).unwrap();
        BackendFrame {
            cmd: BACKEND_CMD_CONTROL,
            msg_id: msg_id as u16,
            serial: 0,
            session_id: 0,
            payload: payload.into(),
        }
    }

    async fn wait_probe(probe: &RuntimeProbe, needle: &'static str) {
        tokio::time::timeout(Duration::from_secs(2), probe.wait_contains(needle))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle}"));
    }

    fn connect(session: &BackendSession) {
        let (tx, _rx) = mpsc::unbounded_channel();
        session.on_gateway_connected(tx);
    }

    fn runtime(
        session: Arc<BackendSession>,
        gw_task: JoinHandle<()>,
        server_dispatch_task: JoinHandle<()>,
        shutdown: CancellationToken,
        dispatcher_cancel: CancellationToken,
    ) -> BackendRuntime {
        BackendRuntime {
            session,
            gw_task,
            server_dispatch_task,
            shutdown,
            dispatcher_cancel,
        }
    }

    #[tokio::test]
    async fn shutdown_hook_last_once_after_session_dispatcher_gateway_stop() {
        let shutdown = CancellationToken::new();
        let session = BackendSession::new(0, 1);
        session.set_root_cancel(shutdown.clone());
        let probe = RuntimeProbe::new();
        probe.bind_session(&session);
        session.set_delegate(Arc::new(probe.clone()));
        connect(&session);
        session.handle_control_frame(online_frame(1));
        wait_probe(&probe, "session_start").await;

        let dispatcher_cancel = shutdown.child_token();
        let dispatcher = session.start_server_dispatcher(dispatcher_cancel.clone());
        let gw_task = tokio::spawn({
            let shutdown = shutdown.clone();
            let inner = probe.inner.clone();
            async move {
                shutdown.cancelled().await;
                inner.events.lock().unwrap().push("gateway_exit");
                inner.signal.notify_waiters();
            }
        });

        runtime(
            session.clone(),
            gw_task,
            dispatcher,
            shutdown,
            dispatcher_cancel,
        )
        .shutdown_with_timeout(Duration::from_secs(2))
        .await;

        let snap = probe.snapshot();
        assert_eq!(
            snap.iter().filter(|e| **e == "on_shutdown").count(),
            1,
            "{snap:?}"
        );
        let session_stop = snap.iter().position(|e| *e == "session_stop").unwrap();
        let dispatcher_exit = snap.iter().position(|e| *e == "dispatcher_exit").unwrap();
        let gateway_exit = snap.iter().position(|e| *e == "gateway_exit").unwrap();
        let hook = snap.iter().position(|e| *e == "on_shutdown").unwrap();
        assert!(session_stop < hook, "{snap:?}");
        assert!(dispatcher_exit < hook, "{snap:?}");
        assert!(gateway_exit < hook, "{snap:?}");
        assert!(session.test_events().contains(&"dispatcher_exit"));
        assert_eq!(probe.inner.shutdown_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shutdown_timeout_aborts_blocked_session_dispatcher_gateway_then_hook_last_once() {
        let shutdown = CancellationToken::new();
        let session = BackendSession::new(0, 1);
        session.set_root_cancel(shutdown.clone());
        let probe = RuntimeProbe::new();
        probe.bind_session(&session);
        probe.inner.block_stop.store(1, Ordering::SeqCst);
        probe.inner.block_push.store(1, Ordering::SeqCst);
        session.set_delegate(Arc::new(probe.clone()));
        connect(&session);
        session.handle_control_frame(online_frame(1));
        wait_probe(&probe, "session_start").await;

        let dispatcher_cancel = shutdown.child_token();
        let dispatcher = session.start_server_dispatcher(dispatcher_cancel.clone());
        session.handle_control_frame(forwarded_push_frame());
        wait_probe(&probe, "dispatcher_enter").await;

        let gw_dropped = Arc::new(AtomicUsize::new(0));
        let gw_probe = DropProbe {
            dropped: gw_dropped.clone(),
            inner: probe.inner.clone(),
            label: "gateway_drop",
        };
        let gw_task = tokio::spawn(async move {
            let _probe = gw_probe;
            std::future::pending::<()>().await;
        });

        runtime(
            session.clone(),
            gw_task,
            dispatcher,
            shutdown,
            dispatcher_cancel,
        )
        .shutdown_with_timeout(Duration::ZERO)
        .await;

        let snap = probe.snapshot();
        assert_eq!(
            snap.iter().filter(|e| **e == "on_shutdown").count(),
            1,
            "{snap:?}"
        );
        let hook = snap.iter().position(|e| *e == "on_shutdown").unwrap();
        let gateway_drop = snap.iter().position(|e| *e == "gateway_drop").unwrap();
        let session_stop = snap.iter().position(|e| *e == "session_stop").unwrap();
        assert!(session_stop < hook, "{snap:?}");
        assert!(gateway_drop < hook, "{snap:?}");
        assert_eq!(probe.inner.shutdown_count.load(Ordering::SeqCst), 1);
        assert!(gw_dropped.load(Ordering::SeqCst) >= 1);
        assert!(probe.inner.drops.load(Ordering::SeqCst) >= 1);
        assert!(!session.test_events().contains(&"dispatcher_exit"));
        assert!(!snap.contains(&"dispatcher_exit"));
    }
}
