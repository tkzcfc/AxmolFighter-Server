use tokio::sync::mpsc;
use tracing::{debug, warn};

use base::net::WriterMessage;
use protocol::gateway_internal::{BindServiceReq, BindServiceResp};
use protocol::message_map::{MessageType, encode_message};

use crate::codec::{encode_backend_frame, response_serial};
use crate::context::GatewayContext;
use crate::frame_cmd::BACKEND_CMD_CONTROL;
use crate::server_registry::{BindCandidate, service_id_from_wire};

const BIND_OK: u32 = 0;
// 没有可用服务实例。
const NO_AVAILABLE_SERVICE: u32 = 1;
// 路由命中服务类型，但当前没有可用服务实例。
const TARGET_SERVICE_UNREACHABLE: u32 = 2;
// 该消息需要绑定服务实例，但当前 session 尚未绑定。
pub const REQUESTER_SERVICE_NOT_REGISTERED: u32 = 3;
// service_id 超出网关支持的范围(u8)。
const INVALID_SERVICE_ID: u32 = 4;

#[derive(Clone)]
pub struct BindRequester {
    pub serial: i32,
    pub tx: mpsc::UnboundedSender<WriterMessage>,
}

#[derive(Clone)]
pub struct BindManager;

impl BindManager {
    pub fn new() -> Self {
        Self
    }

    pub fn reject_request(
        &self,
        tx: &mpsc::UnboundedSender<WriterMessage>,
        serial: i32,
        req: &BindServiceReq,
        code: u32,
        message: &str,
    ) {
        Self::send_bind_result(tx, serial, req, 0, code, message);
    }

    pub fn start(
        &self,
        ctx: &GatewayContext,
        requester: BindRequester,
        req: BindServiceReq,
        publish_status: impl FnOnce(u32, u8, u32),
    ) {
        let Some(service_id) = service_id_from_wire(req.service_id) else {
            warn!(
                "rejected bind of session {} with out-of-range service_id={}",
                req.session_id, req.service_id
            );
            Self::send_bind_result(
                &requester.tx,
                requester.serial,
                &req,
                0,
                INVALID_SERVICE_ID,
                "invalid service id",
            );
            return;
        };

        let selected = Self::select(ctx, service_id, req.target_instance_id);
        Self::commit(ctx, requester, req, service_id, selected, publish_status);
    }

    fn select(
        ctx: &GatewayContext,
        service_id: u8,
        target_instance_id: i32,
    ) -> Option<BindCandidate> {
        if target_instance_id >= 0 {
            let instance_id = target_instance_id as u32;
            ctx.registry
                .find_by_instance(service_id, instance_id)
                .map(|tx| BindCandidate { instance_id, tx })
        } else {
            ctx.registry
                .select_lowest_load_instance(service_id, |id| ctx.router.binding_counts(id))
        }
    }

    fn commit(
        ctx: &GatewayContext,
        requester: BindRequester,
        req: BindServiceReq,
        service_id: u8,
        selected: Option<BindCandidate>,
        publish_status: impl FnOnce(u32, u8, u32),
    ) {
        // Selection can overlap close and same-ID registration. Only the selected connection
        // may publish a binding, and close must follow both its reply and client status.
        let _publication = ctx.registry.lock_publication();
        let Some(candidate) = selected.filter(|candidate| {
            ctx.registry
                .find_by_instance(service_id, candidate.instance_id)
                .is_some_and(|current| current.same_channel(&candidate.tx))
        }) else {
            let (code, message) = if req.target_instance_id >= 0 {
                (
                    TARGET_SERVICE_UNREACHABLE,
                    "target service instance unreachable",
                )
            } else {
                (NO_AVAILABLE_SERVICE, "no available service")
            };
            warn!(
                "failed to bind session {} to service_id={} target_instance_id={}: {}",
                req.session_id, req.service_id, req.target_instance_id, message
            );
            Self::send_bind_result(&requester.tx, requester.serial, &req, 0, code, message);
            return;
        };
        let instance_id = candidate.instance_id;
        ctx.router
            .bind_service(req.session_id, service_id, instance_id);
        debug!(
            "bound session {} to service_id={} instance {}",
            req.session_id, req.service_id, instance_id
        );
        Self::send_bind_result(
            &requester.tx,
            requester.serial,
            &req,
            instance_id,
            BIND_OK,
            "",
        );
        publish_status(req.session_id, service_id, instance_id);
    }

    fn send_bind_result(
        tx: &mpsc::UnboundedSender<WriterMessage>,
        serial: i32,
        req: &BindServiceReq,
        instance_id: u32,
        code: u32,
        message: &str,
    ) {
        if serial == 0 {
            if code != 0 {
                warn!(
                    "bind failed without response session {} service_id={} code={} message={}",
                    req.session_id, req.service_id, code, message
                );
            }
            return;
        }

        let Some(response_serial) = response_serial(serial) else {
            warn!(
                "bind request with non-request serial {} for session {}, no reply sent",
                serial, req.session_id
            );
            return;
        };

        let resp = BindServiceResp {
            session_id: req.session_id,
            service_id: req.service_id,
            instance_id,
            code,
            message: message.to_string(),
        };
        let (msg_id, payload) =
            encode_message(&MessageType::GatewayInternalBindServiceResp(resp)).unwrap();
        let data = encode_backend_frame(
            BACKEND_CMD_CONTROL,
            msg_id as u16,
            response_serial,
            req.session_id,
            &payload,
        );
        let _ = tx.send(WriterMessage::Send(data, true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::{Bytes, BytesMut};
    use protocol::gateway_internal::BindServiceReq;

    use crate::codec::try_extract_backend_frame;
    use crate::config::{GatewayConfig, GatewaySection};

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

    fn recv_send(rx: &mut mpsc::UnboundedReceiver<WriterMessage>) -> Bytes {
        match rx.try_recv().expect("expected outgoing frame") {
            WriterMessage::Send(data, _) => data,
            _ => panic!("expected send message"),
        }
    }

    fn frame_serial(data: Bytes) -> i32 {
        let mut buf = BytesMut::from(data.as_ref());
        try_extract_backend_frame(&mut buf).unwrap().unwrap().serial
    }

    fn requester(tx: mpsc::UnboundedSender<WriterMessage>) -> BindRequester {
        BindRequester { serial: -100, tx }
    }

    fn battle(ctx: &GatewayContext, sid: u32) -> mpsc::UnboundedReceiver<WriterMessage> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _publication = ctx.registry.lock_publication();
        assert_eq!(
            ctx.registry.register(sid, 1, 7, tx),
            crate::server_registry::RegisterResult::Registered
        );
        assert!(ctx.registry.update_load(sid, 1, 7, 10, true, String::new()));
        rx
    }

    fn close_battle(ctx: &GatewayContext) {
        let _publication = ctx.registry.lock_publication();
        assert_eq!(ctx.registry.remove(101), Some((1, 7)));
        ctx.router.unbind_all_by_instance(1, 7);
    }

    fn bind_reply(rx: &mut mpsc::UnboundedReceiver<WriterMessage>) -> BindServiceResp {
        let mut buf = BytesMut::from(recv_send(rx).as_ref());
        let frame = try_extract_backend_frame(&mut buf).unwrap().unwrap();
        assert_eq!(frame.serial, 100);
        let MessageType::GatewayInternalBindServiceResp(resp) =
            protocol::message_map::decode_message(frame.msg_id.into(), &frame.payload).unwrap()
        else {
            panic!("expected bind response");
        };
        assert_eq!((resp.session_id, resp.service_id), (9001, 1));
        resp
    }

    #[test]
    fn close_between_selection_and_commit_rejects_missing_or_replaced_connection() {
        for (target_instance_id, expected) in
            [(-1, NO_AVAILABLE_SERVICE), (7, TARGET_SERVICE_UNREACHABLE)]
        {
            for reopen in [false, true] {
                let ctx = test_context();
                let _original = battle(&ctx, 101);
                let (tx, mut rx) = mpsc::unbounded_channel();
                let req = BindServiceReq {
                    session_id: 9001,
                    service_id: 1,
                    target_instance_id,
                };
                let selected = BindManager::select(&ctx, 1, target_instance_id).unwrap();
                assert_eq!(selected.instance_id, 7);
                close_battle(&ctx);
                let _replacement = reopen.then(|| battle(&ctx, 102));
                BindManager::commit(
                    &ctx,
                    requester(tx.clone()),
                    req.clone(),
                    1,
                    Some(selected),
                    |_, _, _| panic!("stale bind published status"),
                );
                let reply = bind_reply(&mut rx);
                assert_eq!((reply.code, reply.instance_id), (expected, 0));
                assert_eq!(ctx.router.bound_instance(9001, 1), None);
                if reopen {
                    ctx.binds.start(&ctx, requester(tx), req, |_, _, _| {});
                    assert_eq!(bind_reply(&mut rx).code, BIND_OK);
                    assert_eq!(ctx.router.bound_instance(9001, 1), Some(7));
                }
                assert!(rx.is_empty());
            }
        }
    }

    #[test]
    fn bind_before_close_publishes_reply_then_status_and_close_clears_route() {
        for target_instance_id in [-1, 7] {
            let ctx = test_context();
            let _battle = battle(&ctx, 101);
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut published = false;
            ctx.binds.start(
                &ctx,
                requester(tx),
                BindServiceReq {
                    session_id: 9001,
                    service_id: 1,
                    target_instance_id,
                },
                |sid, service, instance| {
                    assert_eq!((sid, service, instance), (9001, 1, 7));
                    assert_eq!(ctx.router.bound_instance(sid, service), Some(instance));
                    let reply = bind_reply(&mut rx);
                    assert_eq!((reply.code, reply.instance_id), (BIND_OK, 7));
                    assert!(ctx.registry.publication_locked());
                    published = true;
                },
            );
            assert!(published);
            close_battle(&ctx);
            assert_eq!(ctx.router.bound_instance(9001, 1), None);
        }
    }

    #[test]
    fn specified_instance_binds_without_load_report() {
        let ctx = test_context();
        let (target_tx, _target_rx) = mpsc::unbounded_channel();
        let (requester_tx, mut requester_rx) = mpsc::unbounded_channel();
        ctx.registry.register(101, 1, 7, target_tx);

        ctx.binds.start(
            &ctx,
            requester(requester_tx),
            BindServiceReq {
                session_id: 9001,
                service_id: 1,
                target_instance_id: 7,
            },
            |session, service, instance| assert_eq!((session, service, instance), (9001, 1, 7)),
        );

        assert_eq!(frame_serial(recv_send(&mut requester_rx)), 100);
        assert_eq!(ctx.router.bound_instance(9001, 1), Some(7));
    }

    #[test]
    fn specified_instance_missing_returns_unreachable() {
        let ctx = test_context();
        let (requester_tx, mut requester_rx) = mpsc::unbounded_channel();

        ctx.binds.start(
            &ctx,
            requester(requester_tx),
            BindServiceReq {
                session_id: 9001,
                service_id: 1,
                target_instance_id: 7,
            },
            |_, _, _| panic!("missing target published status"),
        );

        assert_eq!(frame_serial(recv_send(&mut requester_rx)), 100);
        assert_eq!(ctx.router.bound_instance(9001, 1), None);
    }

    #[test]
    fn out_of_range_service_id_is_rejected_not_truncated() {
        let ctx = test_context();
        let (target_tx, _target_rx) = mpsc::unbounded_channel();
        let (requester_tx, mut requester_rx) = mpsc::unbounded_channel();
        // 257 截断成 u8 会变成 1。
        ctx.registry.register(101, 1, 7, target_tx);

        ctx.binds.start(
            &ctx,
            requester(requester_tx),
            BindServiceReq {
                session_id: 9001,
                service_id: 257,
                target_instance_id: 7,
            },
            |_, _, _| panic!("invalid service published status"),
        );

        assert_eq!(frame_serial(recv_send(&mut requester_rx)), 100);
        assert_eq!(ctx.router.bound_instance(9001, 1), None);
    }

    #[test]
    fn load_ties_use_service_binding_counts_then_instance_id() {
        let ctx = test_context();
        for id in [7, 3, 0] {
            let (tx, _rx) = mpsc::unbounded_channel();
            ctx.registry.register(100 + id, 1, id, tx);
            ctx.registry.update_load(
                100 + id,
                1,
                id,
                if id == 0 { 30 } else { 20 },
                true,
                String::new(),
            );
        }
        let choose = || BindManager::select(&ctx, 1, -1).unwrap().instance_id;
        ctx.router.bind_service(1, 2, 3);
        assert_eq!(choose(), 3);
        ctx.router.bind_service(2, 1, 3);
        assert_eq!(choose(), 7);
        ctx.router.bind_service(3, 1, 7);
        assert_eq!(choose(), 3);
        ctx.router.unbind_all_by_instance(1, 7);
        assert_eq!(choose(), 7);
        assert_eq!(ctx.router.bound_instance(2, 1), Some(3));
        assert_eq!(ctx.router.bound_instance(1, 2), Some(3));
    }

    #[test]
    fn auto_bind_uses_lowest_load_instance() {
        let ctx = test_context();
        let (tx1, _rx1) = mpsc::unbounded_channel();
        let (tx2, _rx2) = mpsc::unbounded_channel();
        let (requester_tx, mut requester_rx) = mpsc::unbounded_channel();
        ctx.registry.register(101, 1, 1, tx1);
        ctx.registry.register(102, 1, 2, tx2);
        ctx.registry.update_load(101, 1, 1, 80, true, String::new());
        ctx.registry.update_load(102, 1, 2, 20, true, String::new());

        ctx.binds.start(
            &ctx,
            requester(requester_tx),
            BindServiceReq {
                session_id: 9001,
                service_id: 1,
                target_instance_id: -1,
            },
            |session, service, instance| assert_eq!((session, service, instance), (9001, 1, 2)),
        );

        assert_eq!(frame_serial(recv_send(&mut requester_rx)), 100);
        assert_eq!(ctx.router.bound_instance(9001, 1), Some(2));
    }
}
