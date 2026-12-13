use std::fmt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use protocol::message_map::MessageType;
use tokio::sync::oneshot;

use crate::server_source::ServerSource;

pub enum PendingResponse {
    Message(MessageType),
    GatewayError { code: u32, message: String },
    DecodeError { msg_id: u16, message: String },
}

/// 登记 RPC 时绑定期望来源。resolve 必须按到达路径核对,避免错 source 或控制误帧消费 pending。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingOrigin {
    /// 网关控制 RPC,只接受外层控制答复。
    Gateway,
    /// 服务间 RPC。业务成功必须来自匹配的 forwarded 来源。
    Server(ServerSource),
}

/// 当前答复帧的到达路径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyOrigin {
    /// 网关读循环内联的控制帧(serial>0)。
    GatewayControl,
    /// ForwardToServerReq 拆出的内层响应;来源由网关按注册身份覆盖。
    Forwarded(ServerSource),
}

struct PendingRequest {
    origin: PendingOrigin,
    tx: oneshot::Sender<PendingResponse>,
}

enum OriginDecision {
    Reject,
    Accept,
    GatewayErrorOnly,
}

#[derive(Debug)]
pub enum RpcError {
    Send(String),
    Cancelled,
    Timeout,
    Gateway { code: u32, message: String },
    Decode { msg_id: u16, message: String },
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send(message) => write!(f, "request send failed: {message}"),
            Self::Cancelled => write!(f, "request cancelled"),
            Self::Timeout => write!(f, "request timeout"),
            Self::Gateway { code, message } => {
                write!(f, "gateway error code={code} message={message}")
            }
            Self::Decode { msg_id, message } => {
                write!(
                    f,
                    "decode response failed msg_id={msg_id} message={message}"
                )
            }
        }
    }
}

impl std::error::Error for RpcError {}

/// RPC pending 表管理。仅负责分配 request_id、登记/取消/完成 pending 请求,
/// 不负责发送(发送由 `BackendSession` 直接调用 `try_send_frame_msg` 完成),
/// 因此本结构不依赖任何发送句柄,也不再需要闭包。
pub struct RpcManager {
    pending_requests: DashMap<i32, PendingRequest>,
    serial_seed: AtomicI32,
}

impl Default for RpcManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcManager {
    pub fn new() -> Self {
        Self {
            pending_requests: DashMap::new(),
            serial_seed: AtomicI32::new(1),
        }
    }

    /// 分配一个唯一的正数 request_id(1..=i32::MAX)。
    /// CAS 循环保证并发下不重复;达到 i32::MAX 后回绕到 1
    /// (需 20 亿次 RPC 且与回绕后 id 碰撞的 pending 请求同时存在才会出问题,实际不可能)。
    pub fn next_request_id(&self) -> i32 {
        loop {
            let current = self.serial_seed.load(Ordering::Relaxed);
            let next = if current == i32::MAX { 1 } else { current + 1 };
            if self
                .serial_seed
                .compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    pub fn insert_pending(
        &self,
        request_id: i32,
        origin: PendingOrigin,
        tx: oneshot::Sender<PendingResponse>,
    ) {
        self.pending_requests
            .insert(request_id, PendingRequest { origin, tx });
    }

    pub fn remove_pending(&self, request_id: i32) {
        self.pending_requests.remove(&request_id);
    }

    async fn wait_pending_response(
        &self,
        request_id: i32,
        rx: oneshot::Receiver<PendingResponse>,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(PendingResponse::Message(msg))) => Ok(msg),
            Ok(Ok(PendingResponse::GatewayError { code, message })) => {
                Err(RpcError::Gateway { code, message })
            }
            Ok(Ok(PendingResponse::DecodeError { msg_id, message })) => {
                Err(RpcError::Decode { msg_id, message })
            }
            Ok(Err(_)) => Err(RpcError::Cancelled),
            Err(_) => {
                self.pending_requests.remove(&request_id);
                Err(RpcError::Timeout)
            }
        }
    }

    /// 由 `BackendSession` 的请求方法调用:登记 pending 后等待回复。
    pub async fn wait_response(
        &self,
        request_id: i32,
        rx: oneshot::Receiver<PendingResponse>,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        self.wait_pending_response(request_id, rx, timeout).await
    }

    /// 尝试根据 serial 匹配并完成一个 pending 请求。
    /// 返回 `true` 表示成功匹配并投递了回复。
    /// 错 source / 控制误帧在检查与移除之间走 DashMap Entry,不先 remove 再 insert。
    pub fn resolve_pending_response(
        &self,
        serial: i32,
        msg_id: u16,
        payload: bytes::Bytes,
        reply_origin: ReplyOrigin,
    ) -> bool {
        if serial <= 0 {
            return false;
        }

        match self.pending_requests.entry(serial) {
            Entry::Vacant(_) => false,
            Entry::Occupied(occupied) => match origin_decision(occupied.get().origin, reply_origin)
            {
                OriginDecision::Reject => false,
                OriginDecision::Accept => {
                    let pending = occupied.remove();
                    let _ = pending.tx.send(decode_pending_response(msg_id, &payload));
                    true
                }
                OriginDecision::GatewayErrorOnly => {
                    let response = decode_pending_response(msg_id, &payload);
                    if matches!(&response, PendingResponse::GatewayError { .. }) {
                        let pending = occupied.remove();
                        let _ = pending.tx.send(response);
                        true
                    } else {
                        false
                    }
                }
            },
        }
    }

    /// 清空所有未完成的请求(网关断连时调用)。
    pub fn clear_pending(&self) {
        self.pending_requests.clear();
    }
}

fn origin_decision(expected: PendingOrigin, reply: ReplyOrigin) -> OriginDecision {
    match (expected, reply) {
        (PendingOrigin::Gateway, ReplyOrigin::GatewayControl) => OriginDecision::Accept,
        (PendingOrigin::Gateway, ReplyOrigin::Forwarded(_)) => OriginDecision::Reject,
        (PendingOrigin::Server(target), ReplyOrigin::Forwarded(source)) => {
            if source_matches(target, source) {
                OriginDecision::Accept
            } else {
                OriginDecision::Reject
            }
        }
        // 外层网关可将转发失败写成 GatewayErrorResp 终结服务请求;
        // 其他普通控制 reply 不能伪装成业务成功,decode 失败也不消费。
        (PendingOrigin::Server(_), ReplyOrigin::GatewayControl) => OriginDecision::GatewayErrorOnly,
    }
}

fn source_matches(expected: ServerSource, actual: ServerSource) -> bool {
    if expected.service_id != actual.service_id {
        return false;
    }
    // any_instance(-1) 只绑定 service;网关选定后的来源 instance 必须非负。
    if expected.instance_id == -1 {
        actual.instance_id >= 0
    } else {
        expected.instance_id == actual.instance_id
    }
}

fn decode_pending_response(msg_id: u16, payload: &[u8]) -> PendingResponse {
    match protocol::message_map::decode_message(msg_id as u32, payload) {
        Ok(MessageType::GatewayClientGatewayErrorResp(resp)) => PendingResponse::GatewayError {
            code: resp.code,
            message: resp.message,
        },
        Ok(msg) => PendingResponse::Message(msg),
        Err(err) => PendingResponse::DecodeError {
            msg_id,
            message: err.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use protocol::gateway_client::GatewayErrorResp;
    use protocol::message_map::encode_message;

    fn appearance_msg() -> MessageType {
        MessageType::TownInternalTownUpdateAppearanceReq(Default::default())
    }

    fn gateway_error_msg(code: u32, message: &str) -> MessageType {
        MessageType::GatewayClientGatewayErrorResp(GatewayErrorResp {
            code,
            message: message.to_string(),
        })
    }

    fn encode_msg(msg: &MessageType) -> (u16, Bytes) {
        let (msg_id, payload) = encode_message(msg).unwrap();
        (msg_id as u16, payload.into())
    }

    fn assert_still_pending(rx: &mut oneshot::Receiver<PendingResponse>) {
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn fixed_server_pending_ignores_wrong_source_then_resolves_matching_source() {
        let rpc = RpcManager::new();
        let request_id = rpc.next_request_id();
        let target = ServerSource::new(2, 3);
        let (tx, mut rx) = oneshot::channel();
        rpc.insert_pending(request_id, PendingOrigin::Server(target), tx);

        let (ok_id, ok_payload) = encode_msg(&appearance_msg());
        let (err_id, err_payload) = encode_msg(&gateway_error_msg(2, "unreachable"));

        assert!(!rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload.clone(),
            ReplyOrigin::Forwarded(ServerSource::new(2, 99)),
        ));
        assert_still_pending(&mut rx);

        assert!(!rpc.resolve_pending_response(
            request_id,
            err_id,
            err_payload,
            ReplyOrigin::Forwarded(ServerSource::new(9, 3)),
        ));
        assert_still_pending(&mut rx);

        assert!(rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload,
            ReplyOrigin::Forwarded(target),
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingResponse::Message(
                MessageType::TownInternalTownUpdateAppearanceReq(_)
            ))
        ));
    }

    #[test]
    fn any_instance_pending_accepts_same_service_nonnegative_instance_and_rejects_other_service() {
        let rpc = RpcManager::new();
        let request_id = rpc.next_request_id();
        let (tx, mut rx) = oneshot::channel();
        rpc.insert_pending(
            request_id,
            PendingOrigin::Server(ServerSource::any_instance(2)),
            tx,
        );

        let (ok_id, ok_payload) = encode_msg(&appearance_msg());

        assert!(!rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload.clone(),
            ReplyOrigin::Forwarded(ServerSource::new(3, 7)),
        ));
        assert_still_pending(&mut rx);

        assert!(!rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload.clone(),
            ReplyOrigin::Forwarded(ServerSource::new(2, -1)),
        ));
        assert_still_pending(&mut rx);

        assert!(rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload,
            ReplyOrigin::Forwarded(ServerSource::new(2, 7)),
        ));
        assert!(matches!(rx.try_recv(), Ok(PendingResponse::Message(_))));
    }

    #[test]
    fn gateway_pending_is_not_consumed_by_forwarded_reply() {
        let rpc = RpcManager::new();
        let request_id = rpc.next_request_id();
        let (tx, mut rx) = oneshot::channel();
        rpc.insert_pending(request_id, PendingOrigin::Gateway, tx);

        let (ok_id, ok_payload) = encode_msg(&appearance_msg());
        let (err_id, err_payload) = encode_msg(&gateway_error_msg(3, "forward failed"));

        assert!(!rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload.clone(),
            ReplyOrigin::Forwarded(ServerSource::new(2, 3)),
        ));
        assert_still_pending(&mut rx);

        assert!(!rpc.resolve_pending_response(
            request_id,
            err_id,
            err_payload,
            ReplyOrigin::Forwarded(ServerSource::new(2, 3)),
        ));
        assert_still_pending(&mut rx);

        assert!(rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload,
            ReplyOrigin::GatewayControl,
        ));
        assert!(matches!(rx.try_recv(), Ok(PendingResponse::Message(_))));
    }

    #[test]
    fn server_pending_rejects_ordinary_control_reply_but_accepts_gateway_error() {
        let rpc = RpcManager::new();
        let request_id = rpc.next_request_id();
        let (tx, mut rx) = oneshot::channel();
        rpc.insert_pending(
            request_id,
            PendingOrigin::Server(ServerSource::new(2, 3)),
            tx,
        );

        let (ok_id, ok_payload) = encode_msg(&appearance_msg());
        assert!(!rpc.resolve_pending_response(
            request_id,
            ok_id,
            ok_payload,
            ReplyOrigin::GatewayControl,
        ));
        assert_still_pending(&mut rx);

        assert!(!rpc.resolve_pending_response(
            request_id,
            u16::MAX,
            Bytes::from_static(&[0x00]),
            ReplyOrigin::GatewayControl,
        ));
        assert_still_pending(&mut rx);

        let (err_id, err_payload) = encode_msg(&gateway_error_msg(2, "no available service"));
        assert!(rpc.resolve_pending_response(
            request_id,
            err_id,
            err_payload,
            ReplyOrigin::GatewayControl,
        ));
        match rx.try_recv() {
            Ok(PendingResponse::GatewayError { code, message }) => {
                assert_eq!(code, 2);
                assert_eq!(message, "no available service");
            }
            Ok(PendingResponse::Message(_)) => panic!("expected gateway error, got message"),
            Ok(PendingResponse::DecodeError { msg_id, message }) => {
                panic!("expected gateway error, got decode error msg_id={msg_id} {message}")
            }
            Err(_) => panic!("expected gateway error, pending empty or closed"),
        }
    }

    #[test]
    fn matching_origin_decode_error_still_completes_pending() {
        let rpc = RpcManager::new();
        let garbage = Bytes::from_static(&[0x00]);

        let gateway_id = rpc.next_request_id();
        let (tx, mut rx) = oneshot::channel();
        rpc.insert_pending(gateway_id, PendingOrigin::Gateway, tx);
        assert!(rpc.resolve_pending_response(
            gateway_id,
            u16::MAX,
            garbage.clone(),
            ReplyOrigin::GatewayControl,
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingResponse::DecodeError {
                msg_id: u16::MAX,
                ..
            })
        ));

        let server_id = rpc.next_request_id();
        let target = ServerSource::new(2, 3);
        let (tx, mut rx) = oneshot::channel();
        rpc.insert_pending(server_id, PendingOrigin::Server(target), tx);
        assert!(rpc.resolve_pending_response(
            server_id,
            u16::MAX,
            garbage,
            ReplyOrigin::Forwarded(target),
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingResponse::DecodeError {
                msg_id: u16::MAX,
                ..
            })
        ));
    }
}
