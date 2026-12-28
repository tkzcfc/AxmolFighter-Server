use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::protocol::gateway_client::{
    GatewayErrorResp, ServerStatusPush, ServiceStatus as GatewayServiceStatus,
};
use ::protocol::gateway_internal::{
    ServerOfflinePush, ServerOnlinePush, ServerPingReq, ServerRegResp, ServiceEndpoint,
    SessionOnlinePush,
};
use ::protocol::message_map::{MessageType, decode_message, encode_message};
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use backend_framework::server_source::validate_instance_id;
use base::net::{WriterMessage, session_delegate::SessionDelegate};

use crate::bind_manager::BindRequester;
use crate::codec::{
    encode_backend_frame, encode_client_frame, encode_control_frame, encode_gateway_message,
    response_serial, try_extract_backend_frame,
};
use crate::context::GatewayContext;
use crate::frame_cmd::*;
use crate::server_registry::{RegisterResult, service_id_from_wire};

// 注册成功
const SERVER_REG_OK: u32 = 0;
// 注册失败,同一连接更换注册身份
const SERVER_REG_ERR_SESSION_ALREADY_REGISTERED: u32 = 1;
// 注册失败,服务实例已被其他连接注册
const SERVER_REG_ERR_INSTANCE_ALREADY_REGISTERED: u32 = 2;
// 注册失败,service_id 超出网关支持的范围(u8)
const SERVER_REG_ERR_INVALID_SERVICE_ID: u32 = 3;
// 注册失败,auth_token 不匹配
const SERVER_REG_ERR_AUTH: u32 = 4;

// 转发失败,目标 service_id 超出范围
const FORWARD_ERR_INVALID_SERVICE_ID: u32 = 4;
// 网关写入实际转发身份后，封套超过帧长上限。
const FORWARD_ERR_FRAME_TOO_LARGE: u32 = 413;

// 解绑失败,service_id 超出范围
const UNBIND_ERR_INVALID_SERVICE_ID: u32 = 1;

const SERVER_REG_REQ_MSG_ID: u16 = ::protocol::gateway_internal::server_reg_req::MsgId::Id as u16;
const SERVER_PONG_RESP_MSG_ID: u16 =
    ::protocol::gateway_internal::server_pong_resp::MsgId::Id as u16;

// 心跳间隔时间
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
// 心跳超时时间
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
struct PendingPing {
    nonce: u64,
    sent_at: Instant,
}

#[derive(Default)]
struct HeartbeatState {
    pending: Option<PendingPing>,
}

impl HeartbeatState {
    fn mark_sent(&mut self, nonce: u64, sent_at: Instant) {
        self.pending = Some(PendingPing { nonce, sent_at });
    }

    fn acknowledge(&mut self, nonce: u64, now: Instant) -> Option<u32> {
        let pending = self.pending?;
        if pending.nonce != nonce {
            return None;
        }

        self.pending = None;
        Some(
            now.duration_since(pending.sent_at)
                .as_millis()
                .min(u32::MAX as u128) as u32,
        )
    }

    fn timed_out(&self, now: Instant, timeout: Duration) -> bool {
        self.pending
            .is_some_and(|pending| now.duration_since(pending.sent_at) >= timeout)
    }

    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

pub struct InternalDelegate {
    ctx: GatewayContext,
    session_id: u32,
    tx: Option<mpsc::UnboundedSender<WriterMessage>>,
    registered: Option<(u8, u32)>,
    heartbeat: Arc<Mutex<HeartbeatState>>,
    heartbeat_task: Option<JoinHandle<()>>,
    #[cfg(test)]
    after_remove: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl InternalDelegate {
    pub fn new(ctx: GatewayContext) -> Self {
        Self {
            ctx,
            session_id: 0,
            tx: None,
            registered: None,
            heartbeat: Arc::new(Mutex::new(HeartbeatState::default())),
            heartbeat_task: None,
            #[cfg(test)]
            after_remove: None,
        }
    }

    fn close(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WriterMessage::Close);
        }
    }

    fn service_visible_to_session(
        &self,
        session_id: u32,
        service_id: u8,
        instance_id: u32,
    ) -> bool {
        self.ctx.router.service_has_unbound_route(service_id)
            || self
                .ctx
                .router
                .bound_instance(session_id, service_id)
                .is_some_and(|bound_instance_id| bound_instance_id == instance_id)
    }

    fn send_service_status_to_session(
        &self,
        session_id: u32,
        service_id: u8,
        instance_id: u32,
        online: bool,
    ) {
        if !self.ctx.sessions.is_authenticated(session_id) {
            return;
        }

        match Self::service_status_frame(service_id, instance_id, online) {
            Ok(data) => {
                self.ctx.sessions.send_to_client(session_id, data);
            }
            Err(err) => warn!("failed to encode service status: {err}"),
        }
    }

    fn service_status_frame(
        service_id: u8,
        instance_id: u32,
        online: bool,
    ) -> anyhow::Result<Bytes> {
        let push = ServerStatusPush {
            services: vec![GatewayServiceStatus {
                service_id: service_id as u32,
                instance_id,
                online,
            }],
        };
        encode_gateway_message(MessageType::GatewayClientServerStatusPush(push), 0)
    }

    fn push_service_status(&self, service_id: u8, instance_id: u32, online: bool) {
        let mut frame = None;
        for session_id in self.ctx.sessions.authenticated_sessions() {
            if self.service_visible_to_session(session_id, service_id, instance_id)
                && self.ctx.sessions.is_authenticated(session_id)
            {
                let data = match frame.get_or_insert_with(|| {
                    Self::service_status_frame(service_id, instance_id, online)
                }) {
                    Ok(data) => data,
                    Err(err) => {
                        warn!("failed to encode service status: {err}");
                        return;
                    }
                };
                self.ctx.sessions.send_to_client(session_id, data.clone());
            }
        }
    }

    fn reply_control_error_if_request(&self, serial: i32, code: u32, message: &str) {
        let Some(response_serial) = response_serial(serial) else {
            if serial != 0 {
                warn!(
                    "internal session {} sent non-request serial {}, ignoring error reply",
                    self.session_id, serial
                );
            }
            return;
        };

        let Some(tx) = &self.tx else {
            warn!(
                "failed to reply control error before writer is ready, serial={}",
                serial
            );
            return;
        };

        let resp = MessageType::GatewayClientGatewayErrorResp(GatewayErrorResp {
            code,
            message: message.to_string(),
        });
        match encode_control_frame(resp, response_serial, 0) {
            Ok(data) => {
                let _ = tx.send(WriterMessage::Send(data, true));
            }
            Err(err) => warn!("failed to encode control error reply serial={serial}: {err}"),
        }
    }

    fn start_heartbeat(&mut self, tx: mpsc::UnboundedSender<WriterMessage>) {
        let session_id = self.session_id;
        let heartbeat = self.heartbeat.clone();

        self.heartbeat_task = Some(tokio::spawn(async move {
            let mut nonce = 0u64;

            loop {
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;

                let now = Instant::now();
                {
                    let state = heartbeat.lock().await;
                    if state.timed_out(now, HEARTBEAT_TIMEOUT) {
                        warn!(
                            "internal session {} heartbeat timeout after {}s",
                            session_id,
                            HEARTBEAT_TIMEOUT.as_secs()
                        );
                        let _ = tx.send(WriterMessage::Close);
                        break;
                    }

                    if state.has_pending() {
                        continue;
                    }
                }

                nonce = nonce.wrapping_add(1);
                let message = MessageType::GatewayInternalServerPingReq(ServerPingReq { nonce });
                let data = match encode_control_frame(message, 0, 0) {
                    Ok(data) => data,
                    Err(err) => {
                        warn!("failed to encode ServerPingReq: {err}");
                        continue;
                    }
                };

                {
                    let mut state = heartbeat.lock().await;
                    state.mark_sent(nonce, Instant::now());
                }

                if tx.send(WriterMessage::Send(data, true)).is_err() {
                    break;
                }
            }
        }));
    }
}

#[async_trait]
impl SessionDelegate for InternalDelegate {
    async fn on_session_start(
        &mut self,
        session_id: u32,
        addr: &SocketAddr,
        tx: mpsc::UnboundedSender<WriterMessage>,
    ) -> anyhow::Result<()> {
        self.session_id = session_id;
        self.tx = Some(tx.clone());
        self.start_heartbeat(tx);
        info!("internal connection {} from {}", session_id, addr);
        Ok(())
    }

    async fn on_session_close(&mut self) -> anyhow::Result<()> {
        debug!("internal connection {} closed", self.session_id);
        if let Some(task) = self.heartbeat_task.take() {
            task.abort();
        }

        let _publication = self.ctx.registry.lock_publication();
        if let Some((service_id, instance_id)) = self.ctx.registry.remove(self.session_id) {
            #[cfg(test)]
            if let Some(after_remove) = self.after_remove.take() {
                after_remove();
            }
            info!(
                "backend service_id={} instance {} unregistered (disconnected)",
                service_id, instance_id
            );

            let notify = MessageType::GatewayInternalServerOfflinePush(ServerOfflinePush {
                service_id: service_id as u32,
                instance_id,
            });
            match encode_control_frame(notify, 0, 0) {
                Ok(data) => self.ctx.registry.broadcast_except(self.session_id, data),
                Err(err) => warn!("failed to encode ServerOfflinePush: {err}"),
            }

            // 先通知相关客户端，再清理绑定关系。
            self.push_service_status(service_id, instance_id, false);
            self.ctx
                .router
                .unbind_all_by_instance(service_id, instance_id);
        }

        Ok(())
    }

    async fn on_try_extract_frame(
        &mut self,
        buffer: &mut BytesMut,
    ) -> anyhow::Result<Option<Bytes>> {
        match try_extract_backend_frame(buffer)? {
            Some(frame) => {
                // 进程内记录使用 11 字节头，省略已由解码器验证的长度和压缩类型。
                let mut out = BytesMut::with_capacity(11 + frame.payload.len());
                out.extend_from_slice(&[frame.cmd]);
                out.extend_from_slice(&frame.msg_id.to_be_bytes());
                out.extend_from_slice(&frame.serial.to_be_bytes());
                out.extend_from_slice(&frame.session_id.to_be_bytes());
                out.extend_from_slice(&frame.payload);
                Ok(Some(out.freeze()))
            }
            None => Ok(None),
        }
    }

    async fn on_recv_frame(&mut self, frame: Bytes) -> anyhow::Result<()> {
        if frame.len() < 11 {
            return Ok(());
        }

        let cmd = frame[0];
        let msg_id = u16::from_be_bytes([frame[1], frame[2]]);
        let serial = i32::from_be_bytes([frame[3], frame[4], frame[5], frame[6]]);
        let session_id = u32::from_be_bytes([frame[7], frame[8], frame[9], frame[10]]);
        let payload = frame.slice(11..);

        // 未完成注册的连接只允许发注册请求和心跳回包；其余帧(尤其是发往客户端的业务帧)
        // 一律视为非法连接直接断开，避免任何能连上内部端口的进程向客户端注入消息。
        let pre_registration_allowed = cmd == BACKEND_CMD_CONTROL
            && (msg_id == SERVER_REG_REQ_MSG_ID || msg_id == SERVER_PONG_RESP_MSG_ID);
        if self.registered.is_none() && !pre_registration_allowed {
            warn!(
                "internal session {} sent cmd={} msg_id={} before registration, closing",
                self.session_id, cmd, msg_id
            );
            self.close();
            return Ok(());
        }

        // 后端回客户端的业务包，网关只按 session 转回去。
        if cmd == BACKEND_CMD_BUSINESS {
            let client_data = encode_client_frame(CMD_BUSINESS, msg_id, serial, &payload)?;
            if !self.ctx.sessions.send_to_client(session_id, client_data) {
                debug!(
                    "client session {} not found, dropping response msg_id={}",
                    session_id, msg_id
                );
            }
            return Ok(());
        }

        self.handle_internal(cmd, msg_id, serial, session_id, payload)
            .await
    }
}

impl InternalDelegate {
    async fn handle_internal(
        &mut self,
        cmd: u8,
        msg_id: u16,
        serial: i32,
        _session_id: u32,
        payload: Bytes,
    ) -> anyhow::Result<()> {
        if cmd != BACKEND_CMD_CONTROL {
            debug!("unhandled internal cmd={}", cmd);
            return Ok(());
        }

        let message = match decode_message(msg_id as u32, &payload) {
            Ok(message) => message,
            Err(err) => {
                warn!(
                    "failed to decode internal control msg_id={} serial={} session_id={}: {}",
                    msg_id, serial, self.session_id, err
                );
                return Ok(());
            }
        };

        match message {
            MessageType::GatewayInternalServerRegReq(req) => {
                info!(
                    "received register request service_id={} instance_id={} from internal session {}",
                    req.service_id, req.instance_id, self.session_id
                );
                // 注册是请求/响应握手。unbind/kick/bind 对非法 serial 仍执行副作用、只跳过回复；
                // 注册成功却发不出合法 +id 回复，会让对端停在等待 ServerRegResp，同时网关已登记，形成幽灵注册。
                let Some(reply_serial) = response_serial(serial) else {
                    warn!(
                        "internal session {} sent register with non-request serial {}, ignoring",
                        self.session_id, serial
                    );
                    return Ok(());
                };
                let Some(tx) = self.tx.clone() else {
                    // 这种情况理论上不应该发生，因为注册请求来自连接的服务实例，而连接成功的前提是 writer 已经准备好。
                    warn!(
                        "register requested before writer is ready, internal session {}",
                        self.session_id
                    );
                    return Ok(());
                };

                if !auth_token_matches(&req.auth_token, &self.ctx.config.gateway.auth_token) {
                    warn!(
                        "rejected register with invalid auth_token from internal session {}",
                        self.session_id
                    );
                    let resp = ServerRegResp {
                        code: SERVER_REG_ERR_AUTH,
                        servers: Vec::new(),
                    };
                    let data = encode_control_frame(
                        MessageType::GatewayInternalServerRegResp(resp),
                        reply_serial,
                        0,
                    )?;
                    let _ = tx.send(WriterMessage::Send(data, true));
                    let _ = tx.send(WriterMessage::Close);
                    return Ok(());
                }

                let Some(service_id) = service_id_from_wire(req.service_id) else {
                    warn!(
                        "rejected register with out-of-range service_id={} from internal session {}",
                        req.service_id, self.session_id
                    );
                    let resp = ServerRegResp {
                        code: SERVER_REG_ERR_INVALID_SERVICE_ID,
                        servers: Vec::new(),
                    };
                    let data = encode_control_frame(
                        MessageType::GatewayInternalServerRegResp(resp),
                        reply_serial,
                        0,
                    )?;
                    let _ = tx.send(WriterMessage::Send(data, true));
                    let _ = tx.send(WriterMessage::Close);
                    return Ok(());
                };

                if let Err(err) = validate_instance_id(req.instance_id) {
                    // ServerRegResp 没有实例 ID 越界的错误码，直接断开并跳过登记和上线通知。
                    warn!(
                        "rejected register from internal session {}: {}",
                        self.session_id, err
                    );
                    self.close();
                    return Ok(());
                }

                // Publish the reply and Online in the same order as registry ownership changes.
                let publication = self.ctx.registry.lock_publication();
                let register_result = self.ctx.registry.register(
                    self.session_id,
                    service_id,
                    req.instance_id,
                    tx.clone(),
                );
                let (code, should_broadcast_online) = match register_result {
                    RegisterResult::Registered => {
                        self.ctx.registry.update_load(
                            self.session_id,
                            service_id,
                            req.instance_id,
                            req.load_score,
                            req.accepting_bindings,
                            req.load_message.clone(),
                        );
                        self.registered = Some((service_id, req.instance_id));

                        info!(
                            "backend service_id={} instance {} registered",
                            req.service_id, req.instance_id
                        );

                        (SERVER_REG_OK, true)
                    }
                    RegisterResult::AlreadyRegistered => {
                        // AlreadyRegistered 表示之前已经注册过一次了,又重复发送了注册请求但注册信息和第一次的一模一样
                        // 允许重复注册,重复注册只更新负载信息，不重复广播上线事件。
                        self.ctx.registry.update_load(
                            self.session_id,
                            service_id,
                            req.instance_id,
                            req.load_score,
                            req.accepting_bindings,
                            req.load_message.clone(),
                        );
                        self.registered = Some((service_id, req.instance_id));

                        debug!(
                            "backend service_id={} instance {} registration refreshed",
                            req.service_id, req.instance_id
                        );

                        (SERVER_REG_OK, false)
                    }
                    RegisterResult::SessionAlreadyRegistered => {
                        // SessionAlreadyRegistered 表示之前已经注册过一次了,又重复发送了注册请求并且注册信息和第一次的还不一样
                        // 同一连接上不允许注册多个服务实例，避免同一连接上既有游戏服又有聊天服等情况
                        warn!(
                            "internal session {} tried to register a second identity service_id={} instance {}",
                            self.session_id, req.service_id, req.instance_id
                        );

                        (SERVER_REG_ERR_SESSION_ALREADY_REGISTERED, false)
                    }
                    RegisterResult::InstanceAlreadyRegistered => {
                        // InstanceAlreadyRegistered 表示这个服务信息已经被其他连接注册过了,又重复发送了注册请求
                        // 可能是服务端重试了注册请求或者之前的连接断了但还没被网关清理掉,也可能是服务配置重复了,
                        // 总之同一服务实例不允许重复注册，避免重复绑定和负载计算错误
                        warn!(
                            "rejected duplicate backend service_id={} instance {} from internal session {}",
                            req.service_id, req.instance_id, self.session_id
                        );

                        (SERVER_REG_ERR_INSTANCE_ALREADY_REGISTERED, false)
                    }
                };

                // 注册结果回复
                let resp = ServerRegResp {
                    code,
                    servers: self
                        .ctx
                        .registry
                        .list_all_except(self.session_id)
                        .into_iter()
                        .map(|(service_id, instance_id)| ServiceEndpoint {
                            service_id: service_id as u32,
                            instance_id,
                        })
                        .collect(),
                };
                let data = encode_control_frame(
                    MessageType::GatewayInternalServerRegResp(resp),
                    reply_serial,
                    0,
                )?;
                let _ = tx.send(WriterMessage::Send(data, true));

                if !should_broadcast_online {
                    return Ok(());
                }

                let notify = MessageType::GatewayInternalServerOnlinePush(ServerOnlinePush {
                    service_id: req.service_id,
                    instance_id: req.instance_id,
                });
                let broadcast_data = encode_control_frame(notify, 0, 0)?;
                self.ctx
                    .registry
                    .broadcast_except(self.session_id, broadcast_data);

                self.push_service_status(service_id, req.instance_id, true);
                drop(publication);

                for sid in self.ctx.sessions.authenticated_sessions() {
                    let online = MessageType::GatewayInternalSessionOnlinePush(SessionOnlinePush {
                        session_id: sid,
                    });
                    let notify_data = encode_control_frame(online, 0, sid)?;
                    if let Some(tx) = &self.tx {
                        let _ = tx.send(WriterMessage::Send(notify_data, true));
                    }
                }
            }

            MessageType::GatewayInternalBindServiceReq(req) => {
                let Some(tx) = self.tx.clone() else {
                    // 这种情况理论上不应该发生，因为绑定请求来自已注册的服务实例，而注册成功的前提是 writer 已经准备好。
                    // 但万一发生了，也只能记录日志了。
                    warn!(
                        "bind requested before writer is ready, internal session {}",
                        self.session_id
                    );
                    return Ok(());
                };

                let Some((_requester_service_id, _requester_instance_id)) = self.registered else {
                    // 服务没有注册，无法处理绑定请求。
                    warn!(
                        "bind requested by unregistered internal session {}",
                        self.session_id
                    );
                    self.ctx.binds.reject_request(
                        &tx,
                        serial,
                        &req,
                        crate::bind_manager::REQUESTER_SERVICE_NOT_REGISTERED,
                        "requester not registered",
                    );
                    return Ok(());
                };

                self.ctx.binds.start(
                    &self.ctx,
                    BindRequester { serial, tx },
                    req,
                    |session_id, service_id, instance_id| {
                        self.send_service_status_to_session(
                            session_id,
                            service_id,
                            instance_id,
                            true,
                        );
                    },
                );
            }

            MessageType::GatewayInternalServiceLoadReportPush(report) => {
                let Some((service_id, instance_id)) = self.registered else {
                    warn!(
                        "ignored load report from unregistered session {}",
                        self.session_id
                    );
                    return Ok(());
                };

                // 负载来源以注册连接为准，避免服务端误填身份。
                let updated = self.ctx.registry.update_load(
                    self.session_id,
                    service_id,
                    instance_id,
                    report.load_score,
                    report.accepting_bindings,
                    report.message,
                );
                if !updated {
                    warn!(
                        "ignored load report from session {} service_id={} instance_id={}",
                        self.session_id, service_id, instance_id
                    );
                }
            }

            MessageType::GatewayInternalServerPongResp(pong) => {
                let latency_ms = {
                    let mut heartbeat = self.heartbeat.lock().await;
                    heartbeat.acknowledge(pong.nonce, Instant::now())
                };

                if let Some(latency_ms) = latency_ms {
                    if self
                        .ctx
                        .registry
                        .update_latency(self.session_id, latency_ms)
                    {
                        debug!(
                            "backend session {} latency updated: {}ms",
                            self.session_id, latency_ms
                        );
                    }
                } else {
                    debug!(
                        "ignored unmatched pong nonce={} from internal session {}",
                        pong.nonce, self.session_id
                    );
                }
            }

            MessageType::GatewayInternalUnbindServiceReq(req) => {
                let session_id = req.session_id;
                let (code, message) = match service_id_from_wire(req.service_id) {
                    Some(service_id) => {
                        let instance_id = self.ctx.router.unbind_service(session_id, service_id);
                        debug!(
                            "unbound session {} from service_id={}",
                            session_id, service_id
                        );
                        if let Some(instance_id) = instance_id {
                            self.send_service_status_to_session(
                                session_id,
                                service_id,
                                instance_id,
                                false,
                            );
                        }
                        (0, String::new())
                    }
                    None => {
                        warn!(
                            "rejected unbind with out-of-range service_id={} from internal session {}",
                            req.service_id, self.session_id
                        );
                        (
                            UNBIND_ERR_INVALID_SERVICE_ID,
                            "invalid service id".to_string(),
                        )
                    }
                };
                if let Some(response_serial) = response_serial(serial) {
                    let resp = MessageType::GatewayInternalUnbindServiceResp(
                        protocol::gateway_internal::UnbindServiceResp {
                            session_id,
                            service_id: req.service_id,
                            code,
                            message,
                        },
                    );
                    let data = encode_control_frame(resp, response_serial, 0)?;
                    if let Some(tx) = &self.tx {
                        let _ = tx.send(WriterMessage::Send(data, true));
                    }
                }
            }

            MessageType::GatewayInternalKickSessionReq(req) => {
                self.ctx.sessions.kick(req.session_id);
                self.ctx.router.cleanup_session(req.session_id);
                debug!("kicked session {}", req.session_id);
                if let Some(response_serial) = response_serial(serial) {
                    let resp = MessageType::GatewayInternalKickSessionRsp(
                        protocol::gateway_internal::KickSessionRsp {
                            session_id: req.session_id,
                            code: 0,
                        },
                    );
                    let data = encode_control_frame(resp, response_serial, 0)?;
                    if let Some(tx) = &self.tx {
                        let _ = tx.send(WriterMessage::Send(data, true));
                    }
                }
            }

            MessageType::GatewayInternalForwardToServerReq(req) => {
                self.handle_server_forward(serial, req);
            }

            _ => {
                debug!("unhandled gateway control msg_id={}", msg_id);
            }
        }

        Ok(())
    }

    fn handle_server_forward(
        &self,
        serial: i32,
        mut req: ::protocol::gateway_internal::ForwardToServerReq,
    ) {
        let Some((source_service_id, source_instance_id)) = self.registered else {
            warn!(
                "forward requested by unregistered internal session {}",
                self.session_id
            );
            self.reply_control_error_if_request(serial, 3, "requester service not registered");
            return;
        };

        let Some(target_service_id) = service_id_from_wire(req.target_service_id) else {
            warn!(
                "rejected forward with out-of-range target service_id={} from internal session {}",
                req.target_service_id, self.session_id
            );
            self.reply_control_error_if_request(
                serial,
                FORWARD_ERR_INVALID_SERVICE_ID,
                "invalid target service id",
            );
            return;
        };
        let selected = if req.target_instance_id >= 0 {
            let instance_id = req.target_instance_id as u32;
            self.ctx
                .registry
                .find_by_instance(target_service_id, instance_id)
                .map(|tx| (instance_id, tx))
                .ok_or((2, "target service instance unreachable"))
        } else {
            self.ctx
                .registry
                .select_lowest_load_instance(target_service_id, |id| {
                    self.ctx.router.binding_counts(id)
                })
                .map(|candidate| (candidate.instance_id, candidate.tx))
                .ok_or((1, "no available service"))
        };

        match selected {
            Ok((instance_id, tx)) => {
                // 来源只信网关记录，不能信调用方自己填。
                req.target_instance_id = instance_id as i32;
                req.source_service_id = source_service_id as u32;
                req.source_instance_id = source_instance_id;
                let Some((forward_msg_id, forward_payload)) =
                    encode_message(&MessageType::GatewayInternalForwardToServerReq(req))
                else {
                    warn!("failed to encode ForwardToServerReq");
                    return;
                };
                // 转发帧的实际请求序号由接收服务从内帧解析。
                let forward_data = match encode_backend_frame(
                    BACKEND_CMD_CONTROL,
                    forward_msg_id as u16,
                    0,
                    0,
                    &forward_payload,
                ) {
                    Ok(data) => data,
                    Err(err) => {
                        warn!(
                            "forward from service_id={} instance_id={} to service_id={} instance_id={} failed: {err}",
                            source_service_id, source_instance_id, target_service_id, instance_id
                        );
                        self.reply_control_error_if_request(
                            serial,
                            FORWARD_ERR_FRAME_TOO_LARGE,
                            "forwarded frame too large",
                        );
                        return;
                    }
                };

                if tx.send(WriterMessage::Send(forward_data, true)).is_err() {
                    warn!(
                        "forward to service_id={} instance_id={} failed: channel closed",
                        target_service_id, instance_id
                    );
                    self.reply_control_error_if_request(
                        serial,
                        2,
                        "target service instance unreachable",
                    );
                }
            }
            Err((code, message)) => {
                warn!(
                    "forward target service_id={} instance {} failed: code={} {}",
                    req.target_service_id, req.target_instance_id, code, message
                );
                self.reply_control_error_if_request(serial, code, message);
            }
        }
    }
}

fn auth_token_matches(provided: &str, expected: &str) -> bool {
    provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{try_extract_backend_frame, try_extract_client_frame};
    use crate::config::{GatewayConfig, GatewaySection};
    use ::protocol::gateway_internal::{ForwardToServerReq, UnbindServiceReq};
    use ::protocol::message_map::{MessageType, decode_message, encode_message};
    use backend_framework::codec::{BACKEND_HEADER_SIZE, MAX_PACKET_SIZE};
    use prost::Message;

    #[test]
    fn heartbeat_acknowledges_matching_nonce() {
        let start = Instant::now();
        let mut heartbeat = HeartbeatState::default();
        heartbeat.mark_sent(7, start);

        assert_eq!(
            heartbeat.acknowledge(7, start + Duration::from_millis(42)),
            Some(42)
        );
        assert!(!heartbeat.has_pending());
    }

    #[test]
    fn heartbeat_ignores_unmatched_nonce() {
        let start = Instant::now();
        let mut heartbeat = HeartbeatState::default();
        heartbeat.mark_sent(7, start);

        assert_eq!(
            heartbeat.acknowledge(8, start + Duration::from_millis(42)),
            None
        );
        assert!(heartbeat.has_pending());
    }

    #[test]
    fn heartbeat_detects_timeout() {
        let start = Instant::now();
        let mut heartbeat = HeartbeatState::default();
        heartbeat.mark_sent(7, start);

        assert!(!heartbeat.timed_out(start + Duration::from_secs(14), HEARTBEAT_TIMEOUT));
        assert!(heartbeat.timed_out(start + Duration::from_secs(15), HEARTBEAT_TIMEOUT));
    }

    fn test_context() -> GatewayContext {
        GatewayContext::new(GatewayConfig {
            gateway: GatewaySection {
                client_listen: "127.0.0.1:0".to_string(),
                internal_listen: "127.0.0.1:0".to_string(),
                client_auth_timeout_secs: 30,
                auth_token: "test-token".to_string(),
            },
            route: vec![],
        })
    }

    #[test]
    fn broadcast_shares_ordered_status_frames_only_with_visible_authenticated_sessions() {
        let ctx = test_context();
        let delegate = InternalDelegate::new(ctx.clone());
        let client = |sid, authenticated, instance| {
            let (tx, rx) = mpsc::unbounded_channel();
            ctx.sessions.add(sid, tx);
            if authenticated {
                assert!(ctx.sessions.authenticate(sid));
            }
            ctx.router.bind_service(sid, 1, instance);
            rx
        };
        let mut first = client(10, true, 7);
        let mut second = client(11, true, 7);
        let hidden = client(12, true, 8);
        let unauthenticated = client(13, false, 7);
        delegate.push_service_status(1, 7, true);
        delegate.push_service_status(1, 7, false);
        for online in [true, false] {
            let WriterMessage::Send(a, true) = first.try_recv().unwrap() else {
                panic!("missing first status")
            };
            let WriterMessage::Send(b, true) = second.try_recv().unwrap() else {
                panic!("missing second status")
            };
            assert_eq!(
                a,
                InternalDelegate::service_status_frame(1, 7, online).unwrap()
            );
            assert_eq!(a, b);
            assert_eq!(a.as_ptr(), b.as_ptr());
        }
        assert!(first.is_empty() && second.is_empty());
        assert!(hidden.is_empty() && unauthenticated.is_empty());
    }

    fn inbound_backend_frame(cmd: u8, msg_id: u16, serial: i32, session_id: u32) -> Bytes {
        let mut buf = BytesMut::with_capacity(11);
        buf.extend_from_slice(&[cmd]);
        buf.extend_from_slice(&msg_id.to_be_bytes());
        buf.extend_from_slice(&serial.to_be_bytes());
        buf.extend_from_slice(&session_id.to_be_bytes());
        buf.freeze()
    }

    #[tokio::test]
    async fn unregistered_business_frame_is_dropped_and_closed() {
        let ctx = test_context();
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        ctx.sessions.add(42, client_tx);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx.clone());
        delegate.session_id = 9001;
        delegate.tx = Some(tx);

        delegate
            .on_recv_frame(inbound_backend_frame(BACKEND_CMD_BUSINESS, 200, 0, 42))
            .await
            .unwrap();

        assert!(client_rx.try_recv().is_err());
        assert!(matches!(rx.try_recv(), Ok(WriterMessage::Close)));
    }

    #[tokio::test]
    async fn registered_business_frame_is_forwarded() {
        let ctx = test_context();
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        ctx.sessions.add(42, client_tx);

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx.clone());
        delegate.session_id = 9001;
        delegate.tx = Some(tx);
        delegate.registered = Some((0, 1));

        let payload = [0xaa, 0xbb];
        let data = encode_backend_frame(BACKEND_CMD_BUSINESS, 200, 3, 42, &payload).unwrap();
        let mut buf = BytesMut::from(data.as_ref());
        let inbound = delegate
            .on_try_extract_frame(&mut buf)
            .await
            .unwrap()
            .unwrap();
        assert!(buf.is_empty());
        delegate.on_recv_frame(inbound).await.unwrap();

        let WriterMessage::Send(data, true) = client_rx.try_recv().unwrap() else {
            panic!("expected forwarded frame");
        };
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_client_frame(&mut buf).unwrap().unwrap();
        assert_eq!(
            (frame.cmd, frame.msg_id, frame.serial),
            (CMD_BUSINESS, 200, 3)
        );
        assert_eq!(frame.payload.as_ref(), &payload);
        assert!(buf.is_empty());
    }

    async fn receive_forward(
        delegate: &mut InternalDelegate,
        serial: i32,
        req: ForwardToServerReq,
    ) {
        let data = encode_control_frame(
            MessageType::GatewayInternalForwardToServerReq(req),
            serial,
            0,
        )
        .unwrap();
        let mut buf = BytesMut::from(data.as_ref());
        let inbound = delegate
            .on_try_extract_frame(&mut buf)
            .await
            .unwrap()
            .unwrap();
        assert!(buf.is_empty());
        delegate.on_recv_frame(inbound).await.unwrap();
    }

    #[tokio::test]
    async fn server_forward_that_grows_past_limit_returns_error_only_for_request() {
        let ctx = test_context();
        let (peer_tx, mut peer_rx) = mpsc::unbounded_channel();
        assert!(matches!(
            ctx.registry.register(9000, 2, 1, peer_tx),
            RegisterResult::Registered
        ));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx);
        delegate.session_id = 9001;
        delegate.tx = Some(tx);
        delegate.registered = Some((1, 1));

        let max_payload = MAX_PACKET_SIZE as usize - BACKEND_HEADER_SIZE;
        let mut req = ForwardToServerReq {
            target_service_id: 2,
            target_instance_id: 1,
            source_service_id: 0,
            source_instance_id: 0,
            payload: vec![0; max_payload],
        };
        let envelope_size = req.encoded_len() - req.payload.len();
        let inner_size = max_payload - envelope_size;
        let large_payload = vec![0xaa; inner_size - BACKEND_HEADER_SIZE];
        req.payload = encode_backend_frame(BACKEND_CMD_BUSINESS, 200, -7, 0, &large_payload)
            .unwrap()
            .to_vec();
        assert_eq!(req.encoded_len(), max_payload);

        receive_forward(&mut delegate, -7, req.clone()).await;
        assert!(peer_rx.is_empty());
        let WriterMessage::Send(data, true) = rx.try_recv().unwrap() else {
            panic!("expected gateway error reply");
        };
        let frame = try_extract_backend_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap();
        assert_eq!(
            (frame.cmd, frame.serial, frame.session_id),
            (BACKEND_CMD_CONTROL, 7, 0)
        );
        assert!(matches!(
            decode_message(frame.msg_id.into(), &frame.payload).unwrap(),
            MessageType::GatewayClientGatewayErrorResp(GatewayErrorResp { code: 413, .. })
        ));

        req.payload = encode_backend_frame(BACKEND_CMD_BUSINESS, 200, 0, 0, &large_payload)
            .unwrap()
            .to_vec();
        receive_forward(&mut delegate, 0, req.clone()).await;
        assert!(peer_rx.is_empty());
        assert!(rx.is_empty());

        let small = encode_backend_frame(BACKEND_CMD_BUSINESS, 200, 0, 0, &[0xaa, 0xbb]).unwrap();
        req.payload = small.to_vec();
        receive_forward(&mut delegate, 0, req).await;
        let WriterMessage::Send(data, true) = peer_rx.try_recv().unwrap() else {
            panic!("expected subsequent forward");
        };
        let frame = try_extract_backend_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap();
        let MessageType::GatewayInternalForwardToServerReq(forwarded) =
            decode_message(frame.msg_id.into(), &frame.payload).unwrap()
        else {
            panic!("expected forward envelope");
        };
        assert_eq!((frame.cmd, frame.serial), (BACKEND_CMD_CONTROL, 0));
        assert_eq!(
            (forwarded.source_service_id, forwarded.source_instance_id),
            (1, 1)
        );
        assert_eq!(forwarded.payload, small);
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn register_with_out_of_range_service_id_is_rejected() {
        let ctx = test_context();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx.clone());
        delegate.session_id = 9001;
        delegate.tx = Some(tx);

        let (msg_id, payload) = encode_message(&MessageType::GatewayInternalServerRegReq(
            ::protocol::gateway_internal::ServerRegReq {
                service_id: 256,
                instance_id: 1,
                load_score: 0,
                accepting_bindings: true,
                load_message: String::new(),
                auth_token: "test-token".to_string(),
            },
        ))
        .unwrap();
        delegate
            .handle_internal(
                BACKEND_CMD_CONTROL,
                msg_id as u16,
                -1,
                0,
                Bytes::from(payload),
            )
            .await
            .unwrap();

        assert!(delegate.registered.is_none());
        assert!(ctx.registry.list_all().is_empty());
        let WriterMessage::Send(data, _) = rx.try_recv().unwrap() else {
            panic!("expected register response");
        };
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_backend_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.serial, 1);
        assert!(matches!(
            decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
            MessageType::GatewayInternalServerRegResp(resp)
                if resp.code == SERVER_REG_ERR_INVALID_SERVICE_ID
        ));
        assert!(matches!(rx.try_recv(), Ok(WriterMessage::Close)));
    }

    #[tokio::test]
    async fn register_with_invalid_auth_token_is_rejected() {
        let ctx = test_context();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx.clone());
        delegate.session_id = 9001;
        delegate.tx = Some(tx);

        let (msg_id, payload) = encode_message(&MessageType::GatewayInternalServerRegReq(
            ::protocol::gateway_internal::ServerRegReq {
                service_id: 0,
                instance_id: 1,
                load_score: 0,
                accepting_bindings: true,
                load_message: String::new(),
                auth_token: "wrong-token".to_string(),
            },
        ))
        .unwrap();
        delegate
            .handle_internal(
                BACKEND_CMD_CONTROL,
                msg_id as u16,
                -1,
                0,
                Bytes::from(payload),
            )
            .await
            .unwrap();

        assert!(delegate.registered.is_none());
        assert!(ctx.registry.list_all().is_empty());
        let WriterMessage::Send(data, _) = rx.try_recv().unwrap() else {
            panic!("expected register response");
        };
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_backend_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.serial, 1);
        assert!(matches!(
            decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
            MessageType::GatewayInternalServerRegResp(resp)
                if resp.code == SERVER_REG_ERR_AUTH
        ));
        assert!(matches!(rx.try_recv(), Ok(WriterMessage::Close)));
    }

    fn register_req(service_id: u32, instance_id: u32, auth_token: &str) -> (u16, Bytes) {
        let (msg_id, payload) = encode_message(&MessageType::GatewayInternalServerRegReq(
            ::protocol::gateway_internal::ServerRegReq {
                service_id,
                instance_id,
                load_score: 0,
                accepting_bindings: true,
                load_message: String::new(),
                auth_token: auth_token.to_string(),
            },
        ))
        .unwrap();
        (msg_id as u16, Bytes::from(payload))
    }

    fn recv_register_resp(
        rx: &mut mpsc::UnboundedReceiver<WriterMessage>,
    ) -> (i32, ::protocol::gateway_internal::ServerRegResp) {
        let WriterMessage::Send(data, _) = rx.try_recv().expect("expected register response")
        else {
            panic!("expected register send");
        };
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_backend_frame(&mut buf).unwrap().unwrap();
        match decode_message(frame.msg_id as u32, &frame.payload).unwrap() {
            MessageType::GatewayInternalServerRegResp(resp) => (frame.serial, resp),
            _ => panic!("expected ServerRegResp"),
        }
    }

    #[tokio::test]
    async fn replacement_waits_for_offline_publication_and_old_route_cleanup() {
        let ctx = test_context();
        let (peer_tx, mut peer_rx) = mpsc::unbounded_channel();
        let (old_tx, _old_rx) = mpsc::unbounded_channel();
        assert_eq!(
            ctx.registry.register(9000, 2, 1, peer_tx),
            RegisterResult::Registered
        );
        assert_eq!(
            ctx.registry.register(9001, 0, 1, old_tx),
            RegisterResult::Registered
        );
        ctx.router.bind_service(42, 0, 1);

        let mut old = InternalDelegate::new(ctx.clone());
        old.session_id = 9001;
        old.registered = Some((0, 1));
        let (removed, at_gap) = tokio::sync::oneshot::channel();
        let (waiting, contention) = std::sync::mpsc::channel();
        let contention = std::sync::Mutex::new(contention);
        old.after_remove = Some(Box::new(move || {
            removed.send(()).unwrap();
            // Release close only once the successor has tried the shared publication lock.
            contention
                .into_inner()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }));
        let closing = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current()
                .block_on(old.on_session_close())
                .unwrap();
        });
        at_gap.await.unwrap();
        assert!(ctx.registry.find_by_instance(0, 1).is_none());
        assert_eq!(ctx.router.bound_instance(42, 0), Some(1));
        assert!(peer_rx.is_empty());

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut next = InternalDelegate::new(ctx.clone());
        next.ctx.registry.publication_waiter = Some(waiting);
        next.session_id = 9002;
        next.tx = Some(tx);
        let (id, payload) = register_req(0, 1, "test-token");
        next.handle_internal(BACKEND_CMD_CONTROL, id, -7, 0, payload)
            .await
            .unwrap();
        let (serial, response) = recv_register_resp(&mut rx);
        assert_eq!((serial, response.code), (7, SERVER_REG_OK));
        assert_eq!(ctx.router.bound_instance(42, 0), None);
        ctx.router.bind_service(42, 0, 1);
        closing.await.unwrap();
        assert_eq!(ctx.router.bound_instance(42, 0), Some(1));
        assert!(
            ctx.registry
                .find_by_instance(0, 1)
                .unwrap()
                .same_channel(next.tx.as_ref().unwrap())
        );

        let mut notification = || {
            let WriterMessage::Send(data, _) = peer_rx.try_recv().unwrap() else {
                panic!("expected lifecycle notification");
            };
            let frame = try_extract_backend_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            assert_eq!(frame.serial, 0);
            decode_message(frame.msg_id.into(), &frame.payload).unwrap()
        };
        assert!(matches!(
            notification(),
            MessageType::GatewayInternalServerOfflinePush(ServerOfflinePush {
                service_id: 0,
                instance_id: 1
            })
        ));
        assert!(matches!(
            notification(),
            MessageType::GatewayInternalServerOnlinePush(ServerOnlinePush {
                service_id: 0,
                instance_id: 1
            })
        ));
        assert!(peer_rx.is_empty());
    }

    #[tokio::test]
    async fn register_success_replies_with_response_serial() {
        for id in [0, 1, i32::MAX as u32] {
            let ctx = test_context();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut delegate = InternalDelegate::new(ctx.clone());
            delegate.session_id = 9001;
            delegate.tx = Some(tx);

            let (msg_id, payload) = register_req(0, id, "test-token");
            delegate
                .handle_internal(BACKEND_CMD_CONTROL, msg_id, -7, 0, payload)
                .await
                .unwrap();

            assert_eq!(delegate.registered, Some((0, id)));
            assert_eq!(ctx.registry.list_all(), vec![(0, id)]);
            let (serial, resp) = recv_register_resp(&mut rx);
            assert_eq!(serial, 7);
            assert_eq!(resp.code, SERVER_REG_OK);
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn out_of_range_instance_closes_without_registration_or_online_push() {
        for id in [i32::MAX as u32 + 1, u32::MAX] {
            let ctx = test_context();
            let (peer_tx, mut peer_rx) = mpsc::unbounded_channel();
            assert_eq!(
                ctx.registry.register(9000, 2, 1, peer_tx),
                RegisterResult::Registered
            );
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut delegate = InternalDelegate::new(ctx.clone());
            delegate.session_id = 9001;
            delegate.tx = Some(tx);

            let (msg_id, payload) = register_req(0, id, "test-token");
            delegate
                .handle_internal(BACKEND_CMD_CONTROL, msg_id, -7, 0, payload)
                .await
                .unwrap();

            assert!(matches!(rx.try_recv(), Ok(WriterMessage::Close)));
            assert!(rx.try_recv().is_err());
            assert!(delegate.registered.is_none());
            assert_eq!(ctx.registry.list_all(), vec![(2, 1)]);
            assert!(ctx.registry.find_by_instance(0, id).is_none());
            assert!(peer_rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn register_auth_failure_replies_with_response_serial() {
        let ctx = test_context();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx.clone());
        delegate.session_id = 9001;
        delegate.tx = Some(tx);

        // 认证失败优先于实例 ID 校验，仍按原请求序号返回认证错误。
        let (msg_id, payload) = register_req(0, u32::MAX, "wrong-token");
        delegate
            .handle_internal(BACKEND_CMD_CONTROL, msg_id, -11, 0, payload)
            .await
            .unwrap();

        assert!(delegate.registered.is_none());
        assert!(ctx.registry.list_all().is_empty());
        let (serial, resp) = recv_register_resp(&mut rx);
        assert_eq!(serial, 11);
        assert_eq!(resp.code, SERVER_REG_ERR_AUTH);
        assert!(matches!(rx.try_recv(), Ok(WriterMessage::Close)));
    }

    #[tokio::test]
    async fn register_invalid_serial_is_rejected_without_reply() {
        let ctx = test_context();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx.clone());
        delegate.session_id = 9001;
        delegate.tx = Some(tx);

        let (msg_id, payload) = register_req(0, 1, "test-token");
        for serial in [0, 5, i32::MIN] {
            delegate
                .handle_internal(BACKEND_CMD_CONTROL, msg_id, serial, 0, payload.clone())
                .await
                .unwrap();
            assert!(delegate.registered.is_none());
            assert!(ctx.registry.list_all().is_empty());
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn unbind_service_request_replies_with_response() {
        let ctx = GatewayContext::new(GatewayConfig {
            gateway: GatewaySection {
                client_listen: "127.0.0.1:0".to_string(),
                internal_listen: "127.0.0.1:0".to_string(),
                client_auth_timeout_secs: 30,
                auth_token: "test-token".to_string(),
            },
            route: vec![],
        });
        ctx.router.bind_service(42, 1, 7);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut delegate = InternalDelegate::new(ctx.clone());
        delegate.session_id = 9001;
        delegate.tx = Some(tx);

        let (msg_id, payload) = encode_message(&MessageType::GatewayInternalUnbindServiceReq(
            UnbindServiceReq {
                session_id: 42,
                service_id: 1,
            },
        ))
        .unwrap();

        delegate
            .handle_internal(
                BACKEND_CMD_CONTROL,
                msg_id as u16,
                -123,
                42,
                Bytes::from(payload),
            )
            .await
            .unwrap();

        assert_eq!(ctx.router.bound_instance(42, 1), None);

        let WriterMessage::Send(data, _) = rx.recv().await.unwrap() else {
            panic!("expected response frame");
        };
        let mut buf = BytesMut::from(data.as_ref());
        let frame = try_extract_backend_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.serial, 123);
        assert_eq!(frame.session_id, 0);
        assert!(matches!(
            decode_message(frame.msg_id as u32, &frame.payload).unwrap(),
            MessageType::GatewayInternalUnbindServiceResp(resp)
                if resp.session_id == 42 && resp.service_id == 1 && resp.code == 0
        ));
    }
}
