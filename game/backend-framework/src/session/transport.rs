use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::BytesMut;
use protocol::gateway_internal::{ForwardToServerReq, ServerPongResp};
use protocol::message_map::{MessageType, decode_message, encode_message};
use tokio::sync::oneshot;
use tracing::{debug, warn};

use super::BackendSession;
use crate::codec::{BackendFrame, encode_frame, try_extract_frame};
use crate::gateway_client::GatewaySender;
use crate::handler::MessageHandler;
use crate::rpc::{PendingOrigin, PendingResponse, ReplyOrigin, RpcError};
use crate::server_source::ServerSource;
use crate::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

impl BackendSession {
    pub(crate) fn current_gateway_generation(&self) -> u64 {
        self.gateway_generation.load(Ordering::SeqCst)
    }

    pub fn set_gateway_tx(&self, tx: GatewaySender) {
        *self.gateway_tx.lock().unwrap() = Some(tx);
    }

    pub fn clear_gateway_tx(&self) {
        *self.gateway_tx.lock().unwrap() = None;
        self.rpc.clear_pending();
    }

    fn try_send_frame_msg(
        &self,
        cmd: u8,
        msg: &MessageType,
        serial: i32,
        session_id: u32,
    ) -> anyhow::Result<()> {
        let (msg_id, payload) =
            encode_message(msg).ok_or_else(|| anyhow::anyhow!("failed to encode message"))?;
        let data = encode_frame(cmd, msg_id as u16, serial, session_id, &payload)?;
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
        self.rpc
            .insert_pending(request_id, PendingOrigin::Gateway, tx);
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
        self.rpc
            .insert_pending(request_id, PendingOrigin::Server(target), tx);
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
        let frame = encode_frame(BACKEND_CMD_BUSINESS, msg_id as u16, serial, 0, &payload)?;
        let forward = MessageType::GatewayInternalForwardToServerReq(ForwardToServerReq {
            target_service_id: target.service_id,
            target_instance_id: target.instance_id,
            payload: frame.to_vec(),
            source_service_id: self.service_id,
            source_instance_id: self.instance_id,
        });
        self.try_send_frame_msg(BACKEND_CMD_CONTROL, &forward, serial, 0)
    }

    /// 关闭期间仍须处理响应，正在收尾的业务任务可能还在等待 RPC。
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
                self.revoke_game_lifetime(push.service_id, push.instance_id);
                debug!(
                    "server online: type={} instance={}",
                    push.service_id, push.instance_id
                );
                if let Some(delegate) = self.delegate() {
                    delegate.on_server_online(push.service_id, push.instance_id);
                }
            }
            MessageType::GatewayInternalServerOfflinePush(push) => {
                self.revoke_game_lifetime(push.service_id, push.instance_id);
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

    /// 服务间响应必须绕过业务队列，否则串行消费者等待的 RPC 无法完成。
    pub(super) fn route_forwarded_frame(&self, req: ForwardToServerReq) {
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

        self.enqueue_server_message(source, inner);
    }
}

impl MessageHandler for BackendSession {
    fn on_gateway_connected(&self, tx: GatewaySender) {
        self.gateway_generation.fetch_add(1, Ordering::SeqCst);
        self.town_game_lifetimes.lock().unwrap().clear();
        self.set_gateway_tx(tx);
        if let Some(delegate) = self.delegate() {
            delegate.on_connected();
        }
    }

    fn on_gateway_disconnected(&self) {
        // 先推进代次，令旧连接排队中的服务间消息在分发时被丢弃。
        self.gateway_generation.fetch_add(1, Ordering::SeqCst);
        self.town_game_lifetimes.lock().unwrap().clear();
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
