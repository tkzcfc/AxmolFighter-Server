use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use protocol::gateway_internal::{ServerPongResp, ServerRegReq};
use protocol::message_map::{MessageType, decode_message, encode_message};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::codec::{BackendFrame, encode_frame, try_extract_frame};
use crate::handler::MessageHandler;
use crate::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};

const REGISTER_SERIAL: i32 = -1;
const REGISTER_TIMEOUT: Duration = Duration::from_secs(5);

pub type GatewaySender = mpsc::UnboundedSender<Bytes>;

pub struct GatewayClient {
    addr: String,
    service_id: u32,
    instance_id: u32,
    reconnect_interval: Duration,
    auth_token: String,
    shutdown: CancellationToken,
}

impl GatewayClient {
    pub fn new(
        addr: String,
        service_id: u32,
        instance_id: u32,
        reconnect_interval: Duration,
        auth_token: String,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            addr,
            service_id,
            instance_id,
            reconnect_interval,
            auth_token,
            shutdown,
        }
    }

    // 启动连接循环，断线后按配置间隔自动重连。
    pub async fn run(self, handler: Arc<dyn MessageHandler>) {
        loop {
            if self.shutdown.is_cancelled() {
                info!("gateway client shutting down");
                return;
            }

            info!("connecting to gateway at {}...", self.addr);
            match TcpStream::connect(&self.addr).await {
                Ok(mut stream) => {
                    info!("connected to gateway at {}", self.addr);
                    match self.register_stream(&mut stream).await {
                        Err(err) => {
                            warn!("gateway registration failed: {}", err);
                            drop(stream);
                            warn!(
                                "disconnected from gateway, reconnecting in {}s...",
                                self.reconnect_interval.as_secs()
                            );
                        }
                        Ok(remaining_buf) => {
                            info!("registered to gateway successfully");

                            let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
                            handler.on_gateway_connected(tx.clone());

                            self.run_connection(stream, rx, tx, handler.clone(), remaining_buf)
                                .await;

                            handler.on_gateway_disconnected();
                            warn!(
                                "disconnected from gateway, reconnecting in {}s...",
                                self.reconnect_interval.as_secs()
                            );
                        }
                    }
                }
                Err(err) => {
                    error!(
                        "failed to connect gateway at {}: {}, retrying in {}s...",
                        self.addr,
                        err,
                        self.reconnect_interval.as_secs()
                    );
                }
            }

            tokio::select! {
                _ = tokio::time::sleep(self.reconnect_interval) => {}
                _ = self.shutdown.cancelled() => {
                    info!("gateway client shutting down");
                    return;
                }
            }
        }
    }

    async fn run_connection(
        &self,
        stream: TcpStream,
        mut rx: mpsc::UnboundedReceiver<Bytes>,
        tx: GatewaySender,
        handler: Arc<dyn MessageHandler>,
        initial_buf: BytesMut,
    ) {
        let (reader, writer) = stream.into_split();

        tokio::select! {
            result = self.read_loop(reader, tx, handler, initial_buf) => {
                if let Err(err) = result {
                    debug!("gateway read loop ended: {}", err);
                }
            }
            result = self.write_loop(writer, &mut rx) => {
                if let Err(err) = result {
                    debug!("gateway write loop ended: {}", err);
                }
            }
            _ = self.shutdown.cancelled() => {}
        }
    }

    /// 开始读循环
    ///
    /// `buf` 是注册后读取的多余数据,从 register_stream() 返回结果传入。
    /// 必须先抽出其中已完整的帧再等下一次 read：RegResp 与后续帧可能同一次到达，
    /// 对端不再写时若先 read 会永远卡住，残留业务/SessionOnline 帧不分发。
    async fn read_loop<R>(
        &self,
        mut reader: R,
        tx: GatewaySender,
        handler: Arc<dyn MessageHandler>,
        mut buf: BytesMut,
    ) -> anyhow::Result<()>
    where
        R: AsyncRead + Unpin,
    {
        loop {
            while let Some(frame) = try_extract_frame(&mut buf)? {
                self.dispatch_frame(frame, &tx, &handler);
            }
            if reader.read_buf(&mut buf).await? == 0 {
                warn!("gateway connection EOF");
                return Ok(());
            }
        }
    }

    async fn write_loop(
        &self,
        mut writer: OwnedWriteHalf,
        rx: &mut mpsc::UnboundedReceiver<Bytes>,
    ) -> anyhow::Result<()> {
        while let Some(data) = rx.recv().await {
            writer.write_all(&data).await?;
        }

        Ok(())
    }

    /// 向网关注册，返回残留的未完成字节缓冲（注册成功后立即退出，后续帧仍在 buf 中）。
    async fn register_stream<S>(&self, stream: &mut S) -> anyhow::Result<BytesMut>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let reg_msg = MessageType::GatewayInternalServerRegReq(ServerRegReq {
            service_id: self.service_id,
            instance_id: self.instance_id,
            load_score: 0,
            accepting_bindings: true,
            load_message: String::new(),
            auth_token: self.auth_token.clone(),
        });
        let (reg_msg_id, reg_payload) = encode_message(&reg_msg)
            .ok_or_else(|| anyhow::anyhow!("failed to encode register message"))?;
        let reg_msg_id = reg_msg_id as u16;
        let reg_frame = encode_frame(
            BACKEND_CMD_CONTROL,
            reg_msg_id,
            REGISTER_SERIAL,
            0,
            &reg_payload,
        )?;
        stream.write_all(&reg_frame).await?;
        stream.flush().await?;
        info!(
            "sent gateway register request service_id={} instance_id={} msg_id={}",
            self.service_id, self.instance_id, reg_msg_id
        );

        let mut buf = BytesMut::with_capacity(8192);

        tokio::time::timeout(REGISTER_TIMEOUT, async {
            loop {
                if stream.read_buf(&mut buf).await? == 0 {
                    anyhow::bail!("gateway connection closed during registration");
                }

                while let Some(frame) = try_extract_frame(&mut buf)? {
                    if frame.cmd != BACKEND_CMD_CONTROL {
                        warn!("ignored frame before registration cmd={}", frame.cmd);
                        continue;
                    }

                    match decode_message(frame.msg_id as u32, &frame.payload)? {
                        MessageType::GatewayInternalServerRegResp(resp) => {
                            if resp.code == 0 {
                                return Ok(());
                            }
                            anyhow::bail!("gateway registration failed, code={}", resp.code);
                        }
                        // 业务 handler 在注册成功后才挂上；心跳必须按现有控制契约立刻回包。
                        MessageType::GatewayInternalServerPingReq(ping) => {
                            let pong = MessageType::GatewayInternalServerPongResp(ServerPongResp {
                                nonce: ping.nonce,
                            });
                            let (pong_msg_id, pong_payload) = encode_message(&pong)
                                .ok_or_else(|| anyhow::anyhow!("failed to encode ping response"))?;
                            let pong_frame = encode_frame(
                                BACKEND_CMD_CONTROL,
                                pong_msg_id as u16,
                                0,
                                frame.session_id,
                                &pong_payload,
                            )?;
                            stream.write_all(&pong_frame).await?;
                            stream.flush().await?;
                        }
                        _ => {
                            warn!("ignored pre-registration control msg_id={}", frame.msg_id);
                        }
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("gateway registration timeout"))??;

        Ok(buf)
    }

    fn dispatch_frame(
        &self,
        frame: BackendFrame,
        _tx: &GatewaySender,
        handler: &Arc<dyn MessageHandler>,
    ) {
        match frame.cmd {
            BACKEND_CMD_CONTROL => handler.on_gateway_control_frame(frame),
            BACKEND_CMD_BUSINESS => handler.on_business_frame(frame),
            _ => {
                debug!("unhandled gateway cmd={}", frame.cmd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use protocol::gateway_internal::{ServerPingReq, ServerRegResp, SessionOnlinePush};
    use protocol::message_map::encode_message;
    use tokio::sync::Notify;

    use crate::codec::BackendFrame;

    struct RecordingHandler {
        control: Mutex<Vec<BackendFrame>>,
        business: Mutex<Vec<BackendFrame>>,
        dispatched: Notify,
    }

    impl RecordingHandler {
        fn new() -> Self {
            Self {
                control: Mutex::new(Vec::new()),
                business: Mutex::new(Vec::new()),
                dispatched: Notify::new(),
            }
        }
    }

    impl MessageHandler for RecordingHandler {
        fn on_gateway_connected(&self, _tx: GatewaySender) {}
        fn on_gateway_disconnected(&self) {}
        fn on_gateway_control_frame(&self, frame: BackendFrame) {
            self.control.lock().unwrap().push(frame);
            self.dispatched.notify_waiters();
        }
        fn on_business_frame(&self, frame: BackendFrame) {
            self.business.lock().unwrap().push(frame);
            self.dispatched.notify_waiters();
        }
    }

    async fn wait_until_dispatched(
        handler: &RecordingHandler,
        n_control: usize,
        n_business: usize,
    ) {
        loop {
            let notified = handler.dispatched.notified();
            if handler.control.lock().unwrap().len() >= n_control
                && handler.business.lock().unwrap().len() >= n_business
            {
                return;
            }
            notified.await;
        }
    }

    fn test_client() -> GatewayClient {
        GatewayClient::new(
            "127.0.0.1:0".into(),
            0,
            1,
            Duration::from_millis(10),
            "test-token".into(),
            CancellationToken::new(),
        )
    }

    fn encode_msg(cmd: u8, serial: i32, session_id: u32, msg: &MessageType) -> Bytes {
        let (msg_id, payload) = encode_message(msg).expect("encode test message");
        encode_frame(cmd, msg_id as u16, serial, session_id, &payload).unwrap()
    }

    fn ping_frame(nonce: u64) -> Bytes {
        encode_msg(
            BACKEND_CMD_CONTROL,
            0,
            0,
            &MessageType::GatewayInternalServerPingReq(ServerPingReq { nonce }),
        )
    }

    fn reg_resp_ok() -> Bytes {
        encode_msg(
            BACKEND_CMD_CONTROL,
            1,
            0,
            &MessageType::GatewayInternalServerRegResp(ServerRegResp {
                code: 0,
                servers: Vec::new(),
            }),
        )
    }

    fn session_online_frame(session_id: u32) -> Bytes {
        encode_msg(
            BACKEND_CMD_CONTROL,
            0,
            0,
            &MessageType::GatewayInternalSessionOnlinePush(SessionOnlinePush { session_id }),
        )
    }

    fn login_req_frame(session_id: u32, serial: i32) -> Bytes {
        encode_msg(
            BACKEND_CMD_BUSINESS,
            serial,
            session_id,
            &MessageType::GameLoginReq(Default::default()),
        )
    }

    async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut BytesMut) -> BackendFrame {
        loop {
            if let Some(frame) = try_extract_frame(buf).unwrap() {
                return frame;
            }
            let n = tokio::time::timeout(Duration::from_secs(2), reader.read_buf(buf))
                .await
                .expect("timed out waiting for frame")
                .expect("read failed");
            if n == 0 {
                panic!("peer EOF while waiting for frame, buffered {} bytes", buf.len());
            }
        }
    }

    #[tokio::test]
    async fn ping_before_reg_resp_replies_pong_with_same_nonce_serial_zero() {
        let (mut client_io, mut peer) = tokio::io::duplex(64 * 1024);
        let client = test_client();
        let register = tokio::spawn(async move { client.register_stream(&mut client_io).await });

        let mut peer_buf = BytesMut::new();
        let reg_req = read_frame(&mut peer, &mut peer_buf).await;
        assert_eq!(reg_req.cmd, BACKEND_CMD_CONTROL);
        assert_eq!(reg_req.serial, REGISTER_SERIAL);

        let nonce = 0x1122_3344_5566_7788u64;
        peer.write_all(&ping_frame(nonce)).await.unwrap();
        peer.write_all(&reg_resp_ok()).await.unwrap();
        peer.flush().await.unwrap();

        let pong = read_frame(&mut peer, &mut peer_buf).await;
        assert_eq!(pong.cmd, BACKEND_CMD_CONTROL);
        assert_eq!(pong.serial, 0);
        match decode_message(pong.msg_id as u32, &pong.payload).unwrap() {
            MessageType::GatewayInternalServerPongResp(resp) => {
                assert_eq!(resp.nonce, nonce);
            }
            _ => panic!("expected ServerPongResp"),
        }

        let remaining = tokio::time::timeout(Duration::from_secs(2), register)
            .await
            .expect("register task timed out")
            .expect("register task panicked")
            .expect("registration failed");
        assert!(
            try_extract_frame(&mut remaining.clone())
                .unwrap()
                .is_none(),
            "ping must be consumed during register, not left as leftover"
        );
    }

    #[tokio::test]
    async fn reg_resp_plus_complete_follow_up_frames_are_drained_without_more_writes() {
        let (mut client_io, mut peer) = tokio::io::duplex(64 * 1024);
        let client = test_client();
        let register = tokio::spawn(async move {
            let remaining = client.register_stream(&mut client_io).await.unwrap();
            (client, client_io, remaining)
        });

        let mut peer_buf = BytesMut::new();
        let _reg_req = read_frame(&mut peer, &mut peer_buf).await;

        let online = session_online_frame(9);
        let login = login_req_frame(9, -3);
        peer.write_all(&reg_resp_ok()).await.unwrap();
        peer.write_all(&online).await.unwrap();
        peer.write_all(&login).await.unwrap();
        peer.flush().await.unwrap();
        drop(peer);

        let (client, stream, remaining) = tokio::time::timeout(Duration::from_secs(2), register)
            .await
            .expect("register task timed out")
            .expect("register task panicked");

        let mut leftover = remaining.clone();
        let first = try_extract_frame(&mut leftover).unwrap().expect("online leftover");
        let second = try_extract_frame(&mut leftover).unwrap().expect("login leftover");
        assert!(try_extract_frame(&mut leftover).unwrap().is_none());
        assert_eq!(first.cmd, BACKEND_CMD_CONTROL);
        assert_eq!(first.session_id, 0);
        assert_eq!(second.cmd, BACKEND_CMD_BUSINESS);
        assert_eq!(second.session_id, 9);

        let handler = Arc::new(RecordingHandler::new());
        let (tx, _rx) = mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(2),
            client.read_loop(stream, tx, handler.clone(), remaining),
        )
        .await
        .expect("read_loop timed out")
        .expect("read_loop failed");

        let control = handler.control.lock().unwrap();
        let business = handler.business.lock().unwrap();
        assert_eq!(control.len(), 1, "SessionOnline must dispatch exactly once");
        assert_eq!(business.len(), 1, "business follow-up must dispatch exactly once");
        assert_eq!(control[0].msg_id, first.msg_id);
        assert_eq!(business[0].msg_id, second.msg_id);
        assert_eq!(business[0].serial, -3);
    }

    #[tokio::test]
    async fn read_loop_drains_complete_initial_frames_before_waiting_for_read() {
        let client = test_client();
        let online = session_online_frame(4);
        let login = login_req_frame(4, -2);
        let mut initial = BytesMut::new();
        initial.extend_from_slice(&online);
        initial.extend_from_slice(&login);

        // 对端保持打开：若先 read 会一直阻塞。分发必须只靠 initial_buf，不能靠 EOF。
        let (reader, _writer) = tokio::io::duplex(1024);
        let handler = Arc::new(RecordingHandler::new());
        let (tx, _rx) = mpsc::unbounded_channel();
        let loop_task = tokio::spawn({
            let handler = handler.clone();
            async move { client.read_loop(reader, tx, handler, initial).await }
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            wait_until_dispatched(handler.as_ref(), 1, 1),
        )
        .await
        .expect("complete initial frames must dispatch without a further read");

        loop_task.abort();
        let join = loop_task.await;
        assert!(
            join.unwrap_err().is_cancelled(),
            "read_loop must still be blocked on the open peer until aborted"
        );

        assert_eq!(handler.control.lock().unwrap().len(), 1);
        assert_eq!(handler.business.lock().unwrap().len(), 1);
        assert_eq!(handler.business.lock().unwrap()[0].serial, -2);
    }

    #[tokio::test]
    async fn read_loop_completes_split_frame_then_dispatches_following_frame_once() {
        let client = test_client();
        let first = login_req_frame(11, -8);
        let second = session_online_frame(11);
        let split_at = 8;
        assert!(split_at < crate::codec::BACKEND_HEADER_SIZE);

        let mut initial = BytesMut::new();
        initial.extend_from_slice(&first[..split_at]);

        let (reader, mut writer) = tokio::io::duplex(64 * 1024);
        writer.write_all(&first[split_at..]).await.unwrap();
        writer.write_all(&second).await.unwrap();
        writer.flush().await.unwrap();
        drop(writer);

        let handler = Arc::new(RecordingHandler::new());
        let (tx, _rx) = mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(2),
            client.read_loop(reader, tx, handler.clone(), initial),
        )
        .await
        .expect("read_loop timed out")
        .expect("read_loop failed");

        let business = handler.business.lock().unwrap();
        let control = handler.control.lock().unwrap();
        assert_eq!(business.len(), 1, "completed split business frame must dispatch once");
        assert_eq!(control.len(), 1, "following complete frame must not be dropped");
        assert_eq!(business[0].serial, -8);
        assert_eq!(control[0].session_id, 0);
    }
}
