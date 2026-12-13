use std::sync::Arc;

use protocol::message_map::{MessageType, decode_message};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use super::{BackendSession, ServerWork, TOWN_GAME_LIFETIME};
use crate::codec::{BackendFrame, response_serial};
use crate::connection_identity::ConnectionIdentity;
use crate::delegate::common_error_response;
use crate::server_source::ServerSource;
use crate::session_delegate::SessionDelegate;

pub(super) const CLIENT_MAILBOX_SIZE: usize = 256;

impl BackendSession {
    pub(super) fn enqueue_server_message(&self, source: ServerSource, inner: BackendFrame) {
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
            let generation = self.current_gateway_generation();
            let game_lifetime = self.capture_game_lifetime(source);
            if tx
                .send(ServerWork {
                    source,
                    inner,
                    generation,
                    game_lifetime,
                })
                .is_err()
            {
                warn!("server dispatch channel closed");
            }
        }
    }

    /// 服务间请求和推送共用一个消费者，前一条业务处理完成后才能分发下一条。
    pub fn start_server_dispatcher(
        self: &Arc<Self>,
        shutdown: CancellationToken,
    ) -> JoinHandle<()> {
        let (tx, mut rx) = mpsc::unbounded_channel::<ServerWork>();
        let _ = self.server_dispatch_tx.set(tx);
        let session = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    item = rx.recv() => {
                        let Some(ServerWork { source, inner, generation, game_lifetime }) = item else { break };
                        if generation != session.current_gateway_generation() {
                            debug!(
                                "dropped server message from previous gateway connection source={}",
                                source
                            );
                            continue;
                        }
                        let work = session.process_server_message(source, inner);
                        if let Some(token) = game_lifetime {
                            if token.strong_count() != 0 {
                                TOWN_GAME_LIFETIME.scope((source.instance_id as u32, token), work).await;
                            }
                        } else {
                            work.await;
                        }
                    }
                }
            }
            debug!("server dispatcher exited");
            #[cfg(test)]
            session.record_test_event("dispatcher_exit");
        })
    }

    fn reply_to_server_work(&self, source: ServerSource, resp: &MessageType, serial: i32) {
        // Order the final check and synchronous reply enqueue against Game revocation.
        let send = || self.send_server_msg(source, resp, serial);
        let result = TOWN_GAME_LIFETIME
            .try_with(|(instance_id, token)| {
                let lifetimes = self.town_game_lifetimes.lock().unwrap();
                if lifetimes
                    .get(instance_id)
                    .is_some_and(|current| Arc::downgrade(current).ptr_eq(token))
                {
                    send()
                } else {
                    Ok(())
                }
            })
            .unwrap_or_else(|_| send());
        if let Err(err) = result {
            warn!("failed to reply server request serial={}: {}", serial, err);
        }
    }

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
                    self.reply_to_server_work(source, &resp, reply_serial);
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
                    self.reply_to_server_work(source, &resp, reply_serial);
                }
            }
        }
    }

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

    pub(super) async fn process_client_frame(&self, d: &dyn SessionDelegate, frame: BackendFrame) {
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
}

/// 等待前代的工作放在新任务中，读循环仍可投递前代 on_stop 所需的 RPC 响应。
pub(super) async fn run_session_generation(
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
            "session {} generation {} skipped factory/start",
            sid, generation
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
