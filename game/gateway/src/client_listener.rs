use std::net::SocketAddr;
use std::time::Duration;

use ::protocol::gateway_client::{
    GatewayErrorResp, ServerStatusPush, ServiceStatus as GatewayServiceStatus,
};
use ::protocol::gateway_internal::{SessionOfflinePush, SessionOnlinePush};
use ::protocol::message_map::{MessageType, decode_message};
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use base::net::{WriterMessage, session_delegate::SessionDelegate};

use crate::codec::{
    ClientFrame, encode_backend_frame, encode_control_frame, encode_gateway_message,
    response_serial,
};
use crate::context::GatewayContext;
use crate::frame_cmd::{BACKEND_CMD_BUSINESS, CMD_BUSINESS, CMD_GATEWAY_MESSAGE};
use crate::router::RouteTarget;

const SERVER_STATUS_REQ_MSG_ID: u16 =
    ::protocol::gateway_client::server_status_req::MsgId::Id as u16;
const SERVER_STATUS_PUSH_MSG_ID: u16 =
    ::protocol::gateway_client::server_status_push::MsgId::Id as u16;
const GATEWAY_ERROR_RESP_MSG_ID: u16 =
    ::protocol::gateway_client::gateway_error_resp::MsgId::Id as u16;
const GATEWAY_PING_REQ_MSG_ID: u16 = ::protocol::gateway_client::gateway_ping_req::MsgId::Id as u16;
const GATEWAY_PING_RESP_MSG_ID: u16 =
    ::protocol::gateway_client::gateway_ping_resp::MsgId::Id as u16;

// 网关内部控制协议(gateway_internal.proto)的 msg_id 段，落在 game 路由范围内，
// 客户端发送会被路由到 game 服当作内部控制消息处理，必须拦截。
const GATEWAY_INTERNAL_MSG_ID_FIRST: u16 =
    ::protocol::gateway_internal::server_reg_req::MsgId::Id as u16;
const GATEWAY_INTERNAL_MSG_ID_LAST: u16 =
    ::protocol::gateway_internal::server_pong_resp::MsgId::Id as u16;
// 60000 起是服务间内部协议(game<->battle、game<->town 等)，只能经 ForwardToServerReq 在服务间流转。
const SERVICE_INTERNAL_MSG_ID_FIRST: u16 = 60000;

/// 客户端永远不能发送的 msg_id。
/// ServerStatusPush / GatewayErrorResp 是网关仅出站，落在 game 路由段内，不拦截会被当业务转发。
fn is_client_forbidden_msg_id(msg_id: u16) -> bool {
    msg_id == SERVER_STATUS_PUSH_MSG_ID
        || msg_id == GATEWAY_ERROR_RESP_MSG_ID
        || msg_id == GATEWAY_PING_RESP_MSG_ID
        || (GATEWAY_INTERNAL_MSG_ID_FIRST..=GATEWAY_INTERNAL_MSG_ID_LAST).contains(&msg_id)
        || msg_id >= SERVICE_INTERNAL_MSG_ID_FIRST
}

/// 客户端只能发推送(0)或请求(-id)。serial>0 是响应，客户端没有可回应的请求；
/// i32::MIN 无法取反成响应 serial。
fn is_client_serial_valid(serial: i32) -> bool {
    serial <= 0 && serial != i32::MIN
}

// 客户端业务帧和网关消息帧不能混用。
const GATEWAY_ERR_INVALID_CMD: u32 = 1;
// 路由命中了服务类型，但当前没有可用实例。
const GATEWAY_ERR_SERVICE_UNAVAILABLE: u32 = 2;
// 这条消息需要先绑定服务实例。
const GATEWAY_ERR_SERVICE_NOT_BOUND: u32 = 3;
// msg_id 没有命中 gateway.toml 里的任何路由。
const GATEWAY_ERR_UNKNOWN_ROUTE: u32 = 4;
// 客户端还没有请求服务器状态，不能转发业务消息。
const GATEWAY_ERR_UNAUTHENTICATED: u32 = 5;

pub struct ClientDelegate {
    ctx: GatewayContext,
    session_id: u32,
    tx: Option<mpsc::UnboundedSender<WriterMessage>>,
}

impl ClientDelegate {
    pub fn new(ctx: GatewayContext) -> Self {
        Self {
            ctx,
            session_id: 0,
            tx: None,
        }
    }

    fn service_visible_to_session(&self, service_id: u8, instance_id: u32) -> bool {
        self.ctx.router.service_has_unbound_route(service_id)
            || self
                .ctx
                .router
                .bound_instance(self.session_id, service_id)
                .is_some_and(|bound_instance_id| bound_instance_id == instance_id)
    }

    fn build_status(&self) -> ServerStatusPush {
        let services = self
            .ctx
            .registry
            .service_statuses()
            .into_iter()
            .filter(|(service_id, instance_id)| {
                self.service_visible_to_session(*service_id, *instance_id)
            })
            .map(|(service_id, instance_id)| GatewayServiceStatus {
                service_id: service_id as u32,
                instance_id,
                online: true,
            })
            .collect();

        ServerStatusPush { services }
    }

    fn start_auth_timeout(&self, session_id: u32, tx: mpsc::UnboundedSender<WriterMessage>) {
        let sessions = self.ctx.sessions.clone();
        let timeout = Duration::from_secs(self.ctx.config.gateway.client_auth_timeout_secs);

        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            if !sessions.is_authenticated(session_id) {
                warn!(
                    "client session {} auth timeout after {}s",
                    session_id,
                    timeout.as_secs()
                );
                let _ = tx.send(WriterMessage::Close);
            }
        });
    }

    fn handle_server_status_request(&self, serial: i32) -> anyhow::Result<()> {
        // 第一次请求服务器状态时，才把连接视为真正的游戏客户端。
        if self.ctx.sessions.authenticate(self.session_id) {
            let notify = MessageType::GatewayInternalSessionOnlinePush(SessionOnlinePush {
                session_id: self.session_id,
            });
            self.ctx
                .registry
                .broadcast(encode_control_frame(notify, 0, self.session_id)?);
        }

        if let Some(tx) = &self.tx {
            let status = MessageType::GatewayClientServerStatusPush(self.build_status());
            let data = encode_gateway_message(status, response_serial(serial).unwrap_or(0))?;
            let _ = tx.send(WriterMessage::Send(data, true));
        }
        Ok(())
    }

    fn reply_error_if_request(&self, _msg_id: u16, serial: i32, code: u32, message: &str) {
        let Some(reply_serial) = response_serial(serial) else {
            warn!(
                "client session {} sent non-request serial {}, ignoring error reply",
                self.session_id, serial
            );
            return;
        };

        if let Some(tx) = &self.tx {
            let resp = GatewayErrorResp {
                code,
                message: message.to_string(),
            };
            let data = match encode_gateway_message(
                MessageType::GatewayClientGatewayErrorResp(resp),
                reply_serial,
            ) {
                Ok(data) => data,
                Err(err) => {
                    warn!("failed to encode gateway error response: {err}");
                    return;
                }
            };
            let _ = tx.send(WriterMessage::Send(data, true));
        }
    }

    /// 协议违规的客户端直接断开，不回错误包，避免给探测者反馈。
    fn close_for_violation(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WriterMessage::Close);
        }
    }
}

#[async_trait]
impl SessionDelegate for ClientDelegate {
    async fn on_session_start(
        &mut self,
        session_id: u32,
        _addr: &SocketAddr,
        tx: mpsc::UnboundedSender<WriterMessage>,
    ) -> anyhow::Result<()> {
        self.session_id = session_id;
        self.tx = Some(tx.clone());
        self.ctx.sessions.add(session_id, tx.clone());
        self.start_auth_timeout(session_id, tx);

        debug!("client session {} connected", session_id);
        Ok(())
    }

    async fn on_session_close(&mut self) -> anyhow::Result<()> {
        debug!("client session {} disconnected", self.session_id);

        let was_authenticated = self.ctx.sessions.remove(self.session_id);
        self.ctx.router.cleanup_session(self.session_id);

        if was_authenticated {
            let notify = MessageType::GatewayInternalSessionOfflinePush(SessionOfflinePush {
                session_id: self.session_id,
            });
            let data = encode_control_frame(notify, 0, self.session_id)?;
            self.ctx.registry.broadcast(data);
        }

        Ok(())
    }

    async fn on_try_extract_frame(
        &mut self,
        buffer: &mut BytesMut,
    ) -> anyhow::Result<Option<Bytes>> {
        ClientFrame::try_split_wire(buffer)
    }

    async fn on_recv_frame(&mut self, frame: Bytes) -> anyhow::Result<()> {
        let ClientFrame {
            cmd,
            msg_id,
            serial,
            payload,
        } = ClientFrame::from_validated_wire(frame)?;

        if !is_client_serial_valid(serial) {
            warn!(
                "client session {} sent invalid serial={} msg_id={}, closing",
                self.session_id, serial, msg_id
            );
            self.close_for_violation();
            return Ok(());
        }

        if is_client_forbidden_msg_id(msg_id) {
            warn!(
                "client session {} sent internal msg_id={}, closing",
                self.session_id, msg_id
            );
            self.close_for_violation();
            return Ok(());
        }

        if msg_id == SERVER_STATUS_REQ_MSG_ID {
            if cmd != CMD_GATEWAY_MESSAGE {
                warn!(
                    "client session {} sent server status request with cmd={}, ignored",
                    self.session_id, cmd
                );
                self.reply_error_if_request(
                    msg_id,
                    serial,
                    GATEWAY_ERR_INVALID_CMD,
                    "gateway message command is required",
                );
                return Ok(());
            }

            match decode_message(msg_id as u32, &payload) {
                Ok(MessageType::GatewayClientServerStatusReq(_)) => {
                    self.handle_server_status_request(serial)?;
                }
                Ok(_) | Err(_) => {
                    self.reply_error_if_request(
                        msg_id,
                        serial,
                        GATEWAY_ERR_UNKNOWN_ROUTE,
                        "invalid server status request",
                    );
                }
            }
            return Ok(());
        }

        if msg_id == GATEWAY_PING_REQ_MSG_ID {
            if cmd != CMD_GATEWAY_MESSAGE {
                self.reply_error_if_request(
                    msg_id,
                    serial,
                    GATEWAY_ERR_INVALID_CMD,
                    "gateway message command is required",
                );
                return Ok(());
            }
            if !self.ctx.sessions.is_authenticated(self.session_id) {
                self.reply_error_if_request(
                    msg_id,
                    serial,
                    GATEWAY_ERR_UNAUTHENTICATED,
                    "client is not authenticated",
                );
                return Ok(());
            }
            let Some(reply_serial) = response_serial(serial) else {
                return Ok(());
            };
            if !matches!(
                decode_message(msg_id as u32, &payload),
                Ok(MessageType::GatewayClientGatewayPingReq(_))
            ) {
                self.reply_error_if_request(
                    msg_id,
                    serial,
                    GATEWAY_ERR_UNKNOWN_ROUTE,
                    "invalid gateway ping request",
                );
                return Ok(());
            }
            if let Some(tx) = &self.tx {
                let data = encode_gateway_message(
                    ::protocol::gateway_client::GatewayPingResp {}.into(),
                    reply_serial,
                )?;
                let _ = tx.send(WriterMessage::Send(data, true));
            }
            return Ok(());
        }

        if cmd != CMD_BUSINESS {
            warn!(
                "client session {} sent non-business cmd={}, ignored",
                self.session_id, cmd
            );
            self.reply_error_if_request(
                msg_id,
                serial,
                GATEWAY_ERR_INVALID_CMD,
                "business command is required",
            );
            return Ok(());
        }

        if !self.ctx.sessions.is_authenticated(self.session_id) {
            warn!(
                "client session {} sent business msg_id={} before auth",
                self.session_id, msg_id
            );
            self.reply_error_if_request(
                msg_id,
                serial,
                GATEWAY_ERR_UNAUTHENTICATED,
                "client is not authenticated",
            );
            return Ok(());
        }

        // 转发多出 session_id。拒绝不能放入后端帧的请求，只关闭发件客户端。
        let data = match encode_backend_frame(
            BACKEND_CMD_BUSINESS,
            msg_id,
            serial,
            self.session_id,
            &payload,
        ) {
            Ok(data) => data,
            Err(err) => {
                warn!(
                    "client session {} sent invalid business msg_id={msg_id}, closing: {err}",
                    self.session_id
                );
                self.close_for_violation();
                return Ok(());
            }
        };

        match self.ctx.router.resolve(msg_id, self.session_id) {
            RouteTarget::Service(service_id) => {
                if let Some(tx) = self.ctx.registry.find_by_service(service_id) {
                    let _ = tx.send(WriterMessage::Send(data, true));
                } else {
                    warn!(
                        "no service registered, service_id={}, msg_id={}",
                        service_id, msg_id
                    );
                    self.reply_error_if_request(
                        msg_id,
                        serial,
                        GATEWAY_ERR_SERVICE_UNAVAILABLE,
                        "target service unavailable",
                    );
                }
            }
            RouteTarget::BoundService {
                service_id,
                instance_id,
            } => {
                if let Some(tx) = self.ctx.registry.find_by_instance(service_id, instance_id) {
                    let _ = tx.send(WriterMessage::Send(data, true));
                } else {
                    warn!(
                        "service instance not found, service_id={}, instance_id={}, msg_id={}",
                        service_id, instance_id, msg_id
                    );
                    self.reply_error_if_request(
                        msg_id,
                        serial,
                        GATEWAY_ERR_SERVICE_UNAVAILABLE,
                        "bound service instance unavailable",
                    );
                }
            }
            RouteTarget::ServiceNotBound(service_id) => {
                warn!(
                    "session {} has no binding for service_id={}, dropping msg_id={}",
                    self.session_id, service_id, msg_id
                );
                self.reply_error_if_request(
                    msg_id,
                    serial,
                    GATEWAY_ERR_SERVICE_NOT_BOUND,
                    "session has no bound service instance",
                );
            }
            RouteTarget::Unknown => {
                warn!(
                    "unknown route for msg_id={} from session {}",
                    msg_id, self.session_id
                );
                self.reply_error_if_request(
                    msg_id,
                    serial,
                    GATEWAY_ERR_UNKNOWN_ROUTE,
                    "unknown route",
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{encode_client_frame, try_extract_backend_frame, try_extract_client_frame};
    use crate::config::{GatewayConfig, GatewaySection, RouteEntry};
    use ::protocol::gateway_client::ServerStatusReq;
    use ::protocol::message_map::{decode_message, encode_message};
    use backend_framework::codec::{BACKEND_HEADER_SIZE, CLIENT_HEADER_SIZE, MAX_PACKET_SIZE};

    fn test_context() -> GatewayContext {
        test_context_with_timeout(30)
    }

    fn test_context_with_timeout(client_auth_timeout_secs: u64) -> GatewayContext {
        GatewayContext::new(GatewayConfig {
            gateway: GatewaySection {
                client_listen: "127.0.0.1:0".to_string(),
                internal_listen: "127.0.0.1:0".to_string(),
                client_auth_timeout_secs,
                auth_token: "test-token".to_string(),
            },
            route: vec![
                RouteEntry {
                    service_id: 0,
                    range: [1, 19999],
                    require_binding: false,
                },
                RouteEntry {
                    service_id: 2,
                    range: [30000, 39999],
                    require_binding: true,
                },
            ],
        })
    }

    fn inbound_client_frame(msg_id: u16, serial: i32, payload: &[u8]) -> Bytes {
        encode_client_frame(CMD_BUSINESS, msg_id, serial, payload).unwrap()
    }

    fn inbound_gateway_frame(msg_id: u16, serial: i32, payload: &[u8]) -> Bytes {
        encode_client_frame(CMD_GATEWAY_MESSAGE, msg_id, serial, payload).unwrap()
    }

    fn recv_backend_message(rx: &mut mpsc::UnboundedReceiver<WriterMessage>) -> MessageType {
        let WriterMessage::Send(data, _) = rx.try_recv().expect("expected backend frame") else {
            panic!("expected backend send");
        };
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_backend_frame(&mut buf).unwrap().unwrap();
        decode_message(frame.msg_id as u32, &frame.payload).unwrap()
    }

    fn recv_client_message(rx: &mut mpsc::UnboundedReceiver<WriterMessage>) -> (i32, MessageType) {
        let WriterMessage::Send(data, _) = rx.try_recv().expect("expected client frame") else {
            panic!("expected client send");
        };
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_client_frame(&mut buf).unwrap().unwrap();
        (
            frame.serial,
            decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
        )
    }

    #[tokio::test]
    async fn connect_does_not_notify_backend_until_status_request() {
        let ctx = test_context();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        ctx.registry.register(100, 0, 1, backend_tx);

        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx.clone());
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        delegate
            .on_session_start(42, &addr, client_tx)
            .await
            .unwrap();

        assert!(backend_rx.try_recv().is_err());
        assert!(client_rx.try_recv().is_err());
        assert!(!ctx.sessions.is_authenticated(42));
    }

    #[tokio::test]
    async fn auth_timeout_closes_unauthenticated_client() {
        let ctx = test_context_with_timeout(0);
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx);
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        delegate
            .on_session_start(42, &addr, client_tx)
            .await
            .unwrap();

        let close = tokio::time::timeout(Duration::from_millis(50), client_rx.recv())
            .await
            .unwrap();
        assert!(matches!(close, Some(WriterMessage::Close)));
    }

    #[tokio::test]
    async fn unauthenticated_business_is_not_forwarded() {
        let ctx = test_context();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        ctx.registry.register(100, 0, 1, backend_tx);

        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx.clone());
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        delegate
            .on_session_start(42, &addr, client_tx)
            .await
            .unwrap();

        delegate
            .on_recv_frame(inbound_client_frame(200, -3, &[]))
            .await
            .unwrap();

        assert!(backend_rx.try_recv().is_err());
        assert!(matches!(
            recv_client_message(&mut client_rx),
            (3, MessageType::GatewayClientGatewayErrorResp(resp))
                if resp.code == GATEWAY_ERR_UNAUTHENTICATED
        ));
    }

    #[tokio::test]
    async fn server_status_request_requires_gateway_command() {
        let ctx = test_context();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        ctx.registry.register(100, 0, 1, backend_tx);

        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx.clone());
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        delegate
            .on_session_start(42, &addr, client_tx)
            .await
            .unwrap();

        let (msg_id, payload) = encode_message(&MessageType::GatewayClientServerStatusReq(
            ServerStatusReq {},
        ))
        .unwrap();
        delegate
            .on_recv_frame(inbound_client_frame(msg_id as u16, -7, &payload))
            .await
            .unwrap();

        assert!(!ctx.sessions.is_authenticated(42));
        assert!(backend_rx.try_recv().is_err());
        assert!(matches!(
            recv_client_message(&mut client_rx),
            (7, MessageType::GatewayClientGatewayErrorResp(resp))
                if resp.code == GATEWAY_ERR_INVALID_CMD
        ));
    }

    #[tokio::test]
    async fn first_status_request_authenticates_and_notifies_backend_once() {
        let ctx = test_context();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        ctx.registry.register(100, 0, 1, backend_tx);

        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx.clone());
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        delegate
            .on_session_start(42, &addr, client_tx)
            .await
            .unwrap();

        let (msg_id, payload) = encode_message(&MessageType::GatewayClientServerStatusReq(
            ServerStatusReq {},
        ))
        .unwrap();
        delegate
            .on_recv_frame(inbound_gateway_frame(msg_id as u16, -7, &payload))
            .await
            .unwrap();

        assert!(ctx.sessions.is_authenticated(42));
        assert!(matches!(
            recv_backend_message(&mut backend_rx),
            MessageType::GatewayInternalSessionOnlinePush(push) if push.session_id == 42
        ));
        assert!(matches!(
            recv_client_message(&mut client_rx),
            (7, MessageType::GatewayClientServerStatusPush(push)) if push.services.len() == 1
        ));

        delegate
            .on_recv_frame(inbound_gateway_frame(msg_id as u16, -8, &payload))
            .await
            .unwrap();

        assert!(backend_rx.try_recv().is_err());
        assert!(matches!(
            recv_client_message(&mut client_rx),
            (8, MessageType::GatewayClientServerStatusPush(_))
        ));
    }

    async fn authenticated_delegate(
        ctx: &GatewayContext,
    ) -> (
        ClientDelegate,
        mpsc::UnboundedReceiver<WriterMessage>,
        mpsc::UnboundedReceiver<WriterMessage>,
    ) {
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        ctx.registry.register(100, 0, 1, backend_tx);
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx.clone());
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        delegate
            .on_session_start(42, &addr, client_tx)
            .await
            .unwrap();
        let (msg_id, payload) = encode_message(&MessageType::GatewayClientServerStatusReq(
            ServerStatusReq {},
        ))
        .unwrap();
        delegate
            .on_recv_frame(inbound_gateway_frame(msg_id as u16, -1, &payload))
            .await
            .unwrap();
        let _ = recv_backend_message(&mut backend_rx);
        let _ = recv_client_message(&mut client_rx);
        (delegate, backend_rx, client_rx)
    }

    #[tokio::test]
    async fn client_response_serial_is_rejected_and_closed() {
        let ctx = test_context();
        let (mut delegate, mut backend_rx, mut client_rx) = authenticated_delegate(&ctx).await;

        for serial in [5, i32::MIN] {
            delegate
                .on_recv_frame(inbound_client_frame(200, serial, &[]))
                .await
                .unwrap();
            assert!(backend_rx.try_recv().is_err());
            assert!(matches!(client_rx.try_recv(), Ok(WriterMessage::Close)));
        }
    }

    #[tokio::test]
    async fn client_internal_msg_ids_are_rejected_and_closed() {
        let ctx = test_context();
        let (mut delegate, mut backend_rx, mut client_rx) = authenticated_delegate(&ctx).await;

        for msg_id in [
            SERVER_STATUS_PUSH_MSG_ID,
            GATEWAY_ERROR_RESP_MSG_ID,
            GATEWAY_PING_RESP_MSG_ID,
            GATEWAY_INTERNAL_MSG_ID_FIRST,
            GATEWAY_INTERNAL_MSG_ID_LAST,
            SERVICE_INTERNAL_MSG_ID_FIRST,
            u16::MAX,
        ] {
            delegate
                .on_recv_frame(inbound_client_frame(msg_id, -3, &[]))
                .await
                .unwrap();
            assert!(backend_rx.try_recv().is_err());
            assert!(matches!(client_rx.try_recv(), Ok(WriterMessage::Close)));
        }
    }

    #[tokio::test]
    async fn client_request_in_game_range_is_forwarded() {
        let ctx = test_context();
        let (mut delegate, mut backend_rx, _client_rx) = authenticated_delegate(&ctx).await;

        let payload = vec![0x5a; MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE];
        let data = inbound_client_frame(200, -3, &payload);
        let mut buf = BytesMut::from(data.as_ref());
        let start = buf.as_ptr();
        let inbound = delegate
            .on_try_extract_frame(&mut buf)
            .await
            .unwrap()
            .unwrap();
        assert!(buf.is_empty());
        assert_eq!(inbound.as_ptr(), start);
        assert_eq!(inbound, data);
        delegate.on_recv_frame(inbound).await.unwrap();
        let WriterMessage::Send(data, true) = backend_rx.try_recv().unwrap() else {
            panic!("expected forwarded frame");
        };
        assert_eq!(data.len(), MAX_PACKET_SIZE as usize);
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_backend_frame(&mut buf).unwrap().unwrap();
        assert_eq!(
            (frame.cmd, frame.msg_id, frame.serial, frame.session_id),
            (BACKEND_CMD_BUSINESS, 200, -3, 42)
        );
        assert_eq!(frame.payload.as_ref(), payload.as_slice());
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn scene_ping_gateway_requires_auth_command_and_request_serial_without_refreshing_state()
    {
        let ctx = test_context();
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx.clone());
        delegate
            .on_session_start(42, &"127.0.0.1:12345".parse().unwrap(), client_tx)
            .await
            .unwrap();
        delegate
            .on_recv_frame(inbound_gateway_frame(GATEWAY_PING_REQ_MSG_ID, -2, &[]))
            .await
            .unwrap();
        assert!(matches!(recv_client_message(&mut client_rx),
            (2, MessageType::GatewayClientGatewayErrorResp(resp)) if resp.code == GATEWAY_ERR_UNAUTHENTICATED));
        assert!(!ctx.sessions.is_authenticated(42));

        let (mut delegate, mut backend_rx, mut client_rx) = authenticated_delegate(&ctx).await;
        delegate
            .on_recv_frame(inbound_client_frame(GATEWAY_PING_REQ_MSG_ID, -3, &[]))
            .await
            .unwrap();
        assert!(matches!(recv_client_message(&mut client_rx),
            (3, MessageType::GatewayClientGatewayErrorResp(resp)) if resp.code == GATEWAY_ERR_INVALID_CMD));
        delegate
            .on_recv_frame(inbound_gateway_frame(GATEWAY_PING_REQ_MSG_ID, 0, &[]))
            .await
            .unwrap();
        assert!(client_rx.try_recv().is_err());
        delegate
            .on_recv_frame(inbound_gateway_frame(GATEWAY_PING_REQ_MSG_ID, -4, &[0x80]))
            .await
            .unwrap();
        assert!(matches!(
            recv_client_message(&mut client_rx),
            (4, MessageType::GatewayClientGatewayErrorResp(_))
        ));
        for serial in [5, 6] {
            delegate
                .on_recv_frame(inbound_gateway_frame(GATEWAY_PING_REQ_MSG_ID, -serial, &[]))
                .await
                .unwrap();
            assert!(matches!(recv_client_message(&mut client_rx),
                (reply, MessageType::GatewayClientGatewayPingResp(_)) if reply == serial));
        }
        assert!(backend_rx.try_recv().is_err());
        assert!(client_rx.try_recv().is_err());
        assert!(ctx.sessions.is_authenticated(42));
    }

    #[tokio::test]
    async fn scene_ping_town_uses_existing_bound_route_and_backend_response_serial() {
        use crate::internal_listener::InternalDelegate;
        use ::protocol::gateway_internal::ServerRegReq;
        let ctx = test_context();
        let (mut delegate, _game_rx, mut client_rx) = authenticated_delegate(&ctx).await;
        let (town_tx, mut town_rx) = mpsc::unbounded_channel();
        let mut town = InternalDelegate::new(ctx.clone());
        town.on_session_start(101, &"127.0.0.1:12346".parse().unwrap(), town_tx)
            .await
            .unwrap();
        let (id, payload) = encode_message(
            &ServerRegReq {
                service_id: 2,
                instance_id: 7,
                accepting_bindings: true,
                auth_token: "test-token".into(),
                ..Default::default()
            }
            .into(),
        )
        .unwrap();
        town.on_recv_frame(
            encode_backend_frame(
                crate::frame_cmd::BACKEND_CMD_CONTROL,
                id as u16,
                -1,
                0,
                &payload,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        while town_rx.try_recv().is_ok() {}
        let request = ::protocol::town::town_ping_req::MsgId::Id as u16;
        let response = ::protocol::town::town_ping_resp::MsgId::Id as u16;
        delegate
            .on_recv_frame(inbound_client_frame(request, -8, &[]))
            .await
            .unwrap();
        assert!(matches!(recv_client_message(&mut client_rx),
            (8, MessageType::GatewayClientGatewayErrorResp(resp)) if resp.code == GATEWAY_ERR_SERVICE_NOT_BOUND));
        assert!(town_rx.try_recv().is_err());
        ctx.router.bind_service(42, 2, 7);
        delegate
            .on_recv_frame(inbound_client_frame(request, -9, &[]))
            .await
            .unwrap();
        let WriterMessage::Send(data, _) = town_rx.try_recv().unwrap() else {
            panic!("expected town request");
        };
        let frame = try_extract_backend_frame(&mut data.as_ref().into())
            .unwrap()
            .unwrap();
        assert_eq!(
            (frame.cmd, frame.msg_id, frame.serial, frame.session_id),
            (BACKEND_CMD_BUSINESS, request, -9, 42)
        );
        assert!(matches!(
            decode_message(frame.msg_id.into(), &frame.payload).unwrap(),
            MessageType::TownTownPingReq(_)
        ));
        town.on_recv_frame(
            encode_backend_frame(BACKEND_CMD_BUSINESS, response, 9, 42, &[]).unwrap(),
        )
        .await
        .unwrap();
        assert!(matches!(
            recv_client_message(&mut client_rx),
            (9, MessageType::TownTownPingResp(_))
        ));
        assert!(client_rx.try_recv().is_err());
        assert!(town_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn client_request_too_large_to_forward_is_closed() {
        let ctx = test_context();
        let (mut delegate, mut backend_rx, mut client_rx) = authenticated_delegate(&ctx).await;

        let payload = vec![0x5a; MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE + 1];
        let data = encode_client_frame(CMD_BUSINESS, 200, -3, &payload).unwrap();
        assert_eq!(data.len(), CLIENT_HEADER_SIZE + payload.len());
        assert!(data.len() <= MAX_PACKET_SIZE as usize);
        let mut buf = BytesMut::from(data.as_ref());
        let inbound = delegate
            .on_try_extract_frame(&mut buf)
            .await
            .unwrap()
            .unwrap();
        delegate.on_recv_frame(inbound).await.unwrap();
        assert!(backend_rx.try_recv().is_err());
        assert!(matches!(client_rx.try_recv(), Ok(WriterMessage::Close)));
    }

    #[tokio::test]
    async fn authenticated_close_notifies_backend_offline() {
        let ctx = test_context();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        ctx.registry.register(100, 0, 1, backend_tx);

        let (client_tx, _client_rx) = mpsc::unbounded_channel();
        let mut delegate = ClientDelegate::new(ctx.clone());
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        delegate
            .on_session_start(42, &addr, client_tx)
            .await
            .unwrap();

        let (msg_id, payload) = encode_message(&MessageType::GatewayClientServerStatusReq(
            ServerStatusReq {},
        ))
        .unwrap();
        delegate
            .on_recv_frame(inbound_gateway_frame(msg_id as u16, -7, &payload))
            .await
            .unwrap();
        let _ = recv_backend_message(&mut backend_rx);

        delegate.on_session_close().await.unwrap();

        assert!(matches!(
            recv_backend_message(&mut backend_rx),
            MessageType::GatewayInternalSessionOfflinePush(push) if push.session_id == 42
        ));
    }
}
