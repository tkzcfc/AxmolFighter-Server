use crate::net::WriterMessage;
use crate::net::session_delegate::SessionDelegate;
use anyhow::anyhow;
use bytes::BytesMut;
use log::{error, info};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter, ReadHalf, WriteHalf,
};
use tokio::select;
use tokio::sync::broadcast;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::sleep;

static SESSION_COUNTER: AtomicU32 = AtomicU32::new(0);
pub fn create_session_id() -> u32 {
    loop {
        let id = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        if id > 0 {
            return id;
        }
    }
}

/// run
///
/// [`session_id`] 会话id
///
/// [`addr`] 地址
///
/// [`delegate`] 会话代理
///
/// [`shutdown_receiver`] 监听退出消息
///
/// [`stream`]
pub async fn run<S>(
    session_id: u32,
    addr: SocketAddr,
    mut delegate: Box<dyn SessionDelegate>,
    mut shutdown_receiver: broadcast::Receiver<()>,
    stream: S,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let (delegate_sender, delegate_receiver) = unbounded_channel::<WriterMessage>();

    if let Err(err) = delegate
        .on_session_start(session_id, &addr, delegate_sender)
        .await
    {
        error!("[{addr}] on_session_start error:{err}");
        return;
    }

    select! {
        err = poll_read(addr, &mut delegate, reader) => {
            if let Err(err) = err {
                info!("poll read error: {}", err);
            }
        }
        _ = poll_write(addr, delegate_receiver, writer) => {}
        _ = shutdown_receiver.recv() => {}
    }

    if let Err(err) = delegate.on_session_close().await {
        error!("[{addr}] on_session_close error:{err}");
    }
}

async fn flush_session_writer<W>(addr: SocketAddr, writer: &mut W) -> bool
where
    W: AsyncWrite + Unpin,
{
    match writer.flush().await {
        Ok(()) => true,
        Err(error) => {
            error!("[{addr}] error when flushing {}", error);
            false
        }
    }
}

/// 循环写入数据
///
/// `BufWriter` batches writes; `Bytes` data is passed directly without an extra copy.
/// Close 与通道自然 drain 共用循环后唯一 flush，否则 Send(false) 留在缓冲里会随 writer drop 丢尾。
/// CloseDelayed 只先 flush 一次再等 duration；flush 失败不等待、不再 flush。
/// 写路径出错直接 return，不走循环后 flush，避免重试掩盖错误。
async fn poll_write<S>(
    addr: SocketAddr,
    mut delegate_receiver: UnboundedReceiver<WriterMessage>,
    writer: WriteHalf<S>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    // Buffer capacity controls how much data can be batched before reaching the socket.
    let mut writer = BufWriter::with_capacity(65536, writer);

    while let Some(message) = delegate_receiver.recv().await {
        match message {
            WriterMessage::Close => break,
            WriterMessage::CloseDelayed(duration) => {
                if flush_session_writer(addr, &mut writer).await {
                    sleep(duration).await;
                }
                return;
            }
            WriterMessage::Send(data, flush) => {
                if !data.is_empty() {
                    if let Err(error) = writer.write_all(&data).await {
                        error!("[{addr}] error when write_all {}", error);
                        return;
                    }

                    if flush && let Err(error) = writer.flush().await {
                        // flush 失败说明 socket 已损坏，后续写入也会失败，直接退出
                        error!("[{addr}] error when flushing {}", error);
                        return;
                    }
                }
            }
            WriterMessage::SendTo(..) => {
                error!("[{addr}] WriterMessage::SendTo is not supported on this session");
                break;
            }
            WriterMessage::SendAndThen(data, callback) => {
                if !data.is_empty() {
                    if let Err(error) = writer.write_all(&data).await {
                        error!("[{addr}] error when write_all {}", error);
                        return;
                    }
                    // The callback runs after write_all and before the buffered flush.
                    callback().await;
                    if let Err(error) = writer.flush().await {
                        error!("[{addr}] error when flushing {}", error);
                        return;
                    }
                } else {
                    callback().await;
                }
            }
            WriterMessage::Flush => {
                if let Err(error) = writer.flush().await {
                    error!("[{addr}] error when flushing {}", error);
                    return;
                }
            }
        }
    }

    delegate_receiver.close();
    let _ = flush_session_writer(addr, &mut writer).await;
}

/// 循环读取数据
async fn poll_read<S>(
    addr: SocketAddr,
    delegate: &mut Box<dyn SessionDelegate>,
    mut reader: ReadHalf<S>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    // 初始容量 8KB，减少初期 realloc 次数
    let mut buffer = BytesMut::with_capacity(8192);

    loop {
        // 背压检查：使用指数退避避免 CPU 空转
        if !delegate.is_ready_for_read().await {
            let mut backoff_ms = 1u64;
            loop {
                tokio::time::sleep(tokio::time::Duration::from_millis(backoff_ms)).await;
                if delegate.is_ready_for_read().await {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(32); // 最大 32ms
            }
        }

        if reader.read_buf(&mut buffer).await? == 0 {
            return Err(anyhow!("[{addr}] socket closed."));
        }

        // 循环解包（处理粘包）
        loop {
            if buffer.is_empty() {
                break;
            }
            let len_before = buffer.len();
            let result = delegate.on_try_extract_frame(&mut buffer).await?;
            if let Some(frame) = result {
                if buffer.len() >= len_before {
                    return Err(anyhow!(
                        "[{addr}] on_try_extract_frame returned a frame without consuming buffer data"
                    ));
                }
                delegate.on_recv_frame(frame).await?;
            } else {
                break;
            }

            // Detect delegates that forget to consume buffer data.
            if buffer.len() > 10 * 1024 * 1024 {
                return Err(anyhow!(
                    "[{addr}] buffer.len() is abnormal – on_try_extract_frame must consume data"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::WriterMessage;
    use async_trait::async_trait;
    use bytes::Bytes;
    use std::io;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
    use tokio::sync::Notify;
    use tokio::sync::mpsc::UnboundedSender;

    const DUPLEX_CAP: usize = 128 * 1024;

    fn test_addr() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 1))
    }

    // Inner write fails immediately so BufWriter flush cannot succeed; poll_read stays
    // pending so select! cannot finish via the read half before poll_write returns.
    struct CountingFailWrite {
        writes: Arc<AtomicU32>,
    }

    impl AsyncRead for CountingFailWrite {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for CountingFailWrite {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Err(io::Error::other("synthetic write error")))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("synthetic flush error")))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone, Copy)]
    enum AfterSend {
        Close,
        Drain,
        CloseDelayed,
        SendTo,
    }

    struct WriteScriptDelegate {
        data: Bytes,
        flush: bool,
        after: AfterSend,
        close_calls: Arc<AtomicU32>,
    }

    #[async_trait]
    impl SessionDelegate for WriteScriptDelegate {
        async fn on_session_start(
            &mut self,
            _session_id: u32,
            _addr: &SocketAddr,
            tx: UnboundedSender<WriterMessage>,
        ) -> anyhow::Result<()> {
            tx.send(WriterMessage::Send(self.data.clone(), self.flush))?;
            match self.after {
                AfterSend::Close => {
                    tx.send(WriterMessage::Close)?;
                }
                AfterSend::Drain => {}
                AfterSend::CloseDelayed => {
                    tx.send(WriterMessage::CloseDelayed(Duration::ZERO))?;
                }
                AfterSend::SendTo => {
                    tx.send(WriterMessage::SendTo(
                        Bytes::from_static(b"unsupported"),
                        test_addr(),
                    ))?;
                }
            }
            Ok(())
        }

        async fn on_session_close(&mut self) -> anyhow::Result<()> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_recv_frame(&mut self, _frame: Bytes) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct ExtractDelegate {
        extract_calls: Arc<AtomicU32>,
        frames: Arc<Mutex<Vec<Bytes>>>,
        close_calls: Arc<AtomicU32>,
        incomplete: Arc<Notify>,
        bad: bool,
        _tx: Option<UnboundedSender<WriterMessage>>,
    }

    impl ExtractDelegate {
        fn length_prefixed(
            extract_calls: Arc<AtomicU32>,
            frames: Arc<Mutex<Vec<Bytes>>>,
            close_calls: Arc<AtomicU32>,
            incomplete: Arc<Notify>,
        ) -> Self {
            Self {
                extract_calls,
                frames,
                close_calls,
                incomplete,
                bad: false,
                _tx: None,
            }
        }

        fn bad(
            extract_calls: Arc<AtomicU32>,
            frames: Arc<Mutex<Vec<Bytes>>>,
            close_calls: Arc<AtomicU32>,
        ) -> Self {
            Self {
                extract_calls,
                frames,
                close_calls,
                incomplete: Arc::new(Notify::new()),
                bad: true,
                _tx: None,
            }
        }
    }

    #[async_trait]
    impl SessionDelegate for ExtractDelegate {
        async fn on_session_start(
            &mut self,
            _session_id: u32,
            _addr: &SocketAddr,
            tx: UnboundedSender<WriterMessage>,
        ) -> anyhow::Result<()> {
            self._tx = Some(tx);
            Ok(())
        }

        async fn on_session_close(&mut self) -> anyhow::Result<()> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_try_extract_frame(
            &mut self,
            buffer: &mut BytesMut,
        ) -> anyhow::Result<Option<Bytes>> {
            let calls = self.extract_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.bad {
                if calls >= 2 {
                    return Err(anyhow!("bad extractor limited exit"));
                }
                return Ok(Some(Bytes::from_static(b"dup")));
            }
            if buffer.is_empty() {
                return Ok(None);
            }
            let total = 1 + buffer[0] as usize;
            if buffer.len() < total {
                self.incomplete.notify_one();
                return Ok(None);
            }
            Ok(Some(buffer.split_to(total).freeze()))
        }

        async fn on_recv_frame(&mut self, frame: Bytes) -> anyhow::Result<()> {
            self.frames.lock().unwrap().push(frame);
            Ok(())
        }
    }

    async fn read_peer_then_join(
        mut peer: tokio::io::DuplexStream,
        task: tokio::task::JoinHandle<()>,
    ) -> (Vec<u8>, Result<(), tokio::task::JoinError>) {
        let mut buf = Vec::new();
        peer.read_to_end(&mut buf).await.unwrap();
        (buf, task.await)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_false_then_close_delivers_tail_bytes_and_closes_once() {
        let (session_io, peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let close_calls = Arc::new(AtomicU32::new(0));
        let delegate = WriteScriptDelegate {
            data: Bytes::from_static(b"tail-bytes"),
            flush: false,
            after: AfterSend::Close,
            close_calls: close_calls.clone(),
        };
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        let (got, join) = read_peer_then_join(peer, task).await;
        drop(shutdown_tx);
        join.expect("session task panicked");
        assert_eq!(got, b"tail-bytes");
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_true_then_close_delivers_bytes_and_closes_once() {
        let (session_io, peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let close_calls = Arc::new(AtomicU32::new(0));
        let delegate = WriteScriptDelegate {
            data: Bytes::from_static(b"flushed"),
            flush: true,
            after: AfterSend::Close,
            close_calls: close_calls.clone(),
        };
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        let (got, join) = read_peer_then_join(peer, task).await;
        drop(shutdown_tx);
        join.expect("session task panicked");
        assert_eq!(got, b"flushed");
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_false_then_channel_drain_flushes_tail_bytes_and_closes_once() {
        let (session_io, peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let close_calls = Arc::new(AtomicU32::new(0));
        let delegate = WriteScriptDelegate {
            data: Bytes::from_static(b"drained"),
            flush: false,
            after: AfterSend::Drain,
            close_calls: close_calls.clone(),
        };
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        let (got, join) = read_peer_then_join(peer, task).await;
        drop(shutdown_tx);
        join.expect("session task panicked");
        assert_eq!(got, b"drained");
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    // Duration::ZERO only proves the peer eventually sees bytes and close runs once.
    // It does not independently prove flush-before-wait order; that order is in poll_write.
    #[tokio::test(flavor = "current_thread")]
    async fn send_false_then_close_delayed_zero_flushes_before_delay_and_closes_once() {
        let (session_io, peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let close_calls = Arc::new(AtomicU32::new(0));
        let delegate = WriteScriptDelegate {
            data: Bytes::from_static(b"delayed"),
            flush: false,
            after: AfterSend::CloseDelayed,
            close_calls: close_calls.clone(),
        };
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        let (got, join) = read_peer_then_join(peer, task).await;
        drop(shutdown_tx);
        join.expect("session task panicked");
        assert_eq!(got, b"delayed");
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_to_logs_error_and_closes_once_without_panic() {
        let (session_io, peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let close_calls = Arc::new(AtomicU32::new(0));
        let delegate = WriteScriptDelegate {
            data: Bytes::from_static(b"before-sendto"),
            flush: false,
            after: AfterSend::SendTo,
            close_calls: close_calls.clone(),
        };
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        let (got, join) = read_peer_then_join(peer, task).await;
        drop(shutdown_tx);
        join.expect("SendTo must not panic");
        assert_eq!(got, b"before-sendto");
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    // Send(false) stays in BufWriter; Close / CloseDelayed flush hits one inner poll_write Err.
    // Pass is writes==1 and close==1, not the presence of an error log.
    #[tokio::test(flavor = "current_thread")]
    async fn send_false_then_close_or_delayed_flush_error_writes_once_and_closes_once() {
        for after in [AfterSend::Close, AfterSend::CloseDelayed] {
            let writes = Arc::new(AtomicU32::new(0));
            let close_calls = Arc::new(AtomicU32::new(0));
            let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
            let delegate = WriteScriptDelegate {
                data: Bytes::from_static(b"tail"),
                flush: false,
                after,
                close_calls: close_calls.clone(),
            };
            let task = tokio::spawn(run(
                1,
                test_addr(),
                Box::new(delegate),
                shutdown_rx,
                CountingFailWrite {
                    writes: writes.clone(),
                },
            ));
            task.await.expect("session task panicked");
            drop(shutdown_tx);
            assert_eq!(writes.load(Ordering::SeqCst), 1);
            assert_eq!(close_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bad_extractor_rejects_first_unconsumed_some_without_dispatch() {
        let (session_io, mut peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let extract_calls = Arc::new(AtomicU32::new(0));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let close_calls = Arc::new(AtomicU32::new(0));
        let delegate =
            ExtractDelegate::bad(extract_calls.clone(), frames.clone(), close_calls.clone());
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        peer.write_all(b"xxxx").await.unwrap();
        peer.flush().await.unwrap();
        let _ = peer.shutdown().await;
        task.await.expect("session task panicked");
        drop(shutdown_tx);
        assert_eq!(extract_calls.load(Ordering::SeqCst), 1);
        assert!(frames.lock().unwrap().is_empty());
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn length_prefixed_split_frame_extracts_once() {
        let (session_io, mut peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let extract_calls = Arc::new(AtomicU32::new(0));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let close_calls = Arc::new(AtomicU32::new(0));
        let incomplete = Arc::new(Notify::new());
        let delegate = ExtractDelegate::length_prefixed(
            extract_calls.clone(),
            frames.clone(),
            close_calls.clone(),
            incomplete.clone(),
        );
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        peer.write_all(&[3, b'a']).await.unwrap();
        peer.flush().await.unwrap();
        incomplete.notified().await;
        peer.write_all(&[b'b', b'c']).await.unwrap();
        peer.flush().await.unwrap();
        let _ = peer.shutdown().await;
        task.await.expect("session task panicked");
        drop(shutdown_tx);
        assert_eq!(
            *frames.lock().unwrap(),
            vec![Bytes::from_static(&[3, b'a', b'b', b'c'])]
        );
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
        assert!(extract_calls.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn length_prefixed_coalesced_frames_extract_each_once() {
        let (session_io, mut peer) = tokio::io::duplex(DUPLEX_CAP);
        let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
        let extract_calls = Arc::new(AtomicU32::new(0));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let close_calls = Arc::new(AtomicU32::new(0));
        let incomplete = Arc::new(Notify::new());
        let delegate = ExtractDelegate::length_prefixed(
            extract_calls.clone(),
            frames.clone(),
            close_calls.clone(),
            incomplete,
        );
        let task = tokio::spawn(run(
            1,
            test_addr(),
            Box::new(delegate),
            shutdown_rx,
            session_io,
        ));
        peer.write_all(&[1, b'x', 1, b'y']).await.unwrap();
        peer.flush().await.unwrap();
        let _ = peer.shutdown().await;
        task.await.expect("session task panicked");
        drop(shutdown_tx);
        assert_eq!(
            *frames.lock().unwrap(),
            vec![
                Bytes::from_static(&[1, b'x']),
                Bytes::from_static(&[1, b'y'])
            ]
        );
        assert_eq!(extract_calls.load(Ordering::SeqCst), 2);
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
    }
}
