#![allow(dead_code)]

mod bind_manager;
mod client_listener;
mod codec;
mod config;
mod context;
mod frame_cmd;
mod internal_listener;
mod router;
mod server_registry;
mod session;

use std::env;
use std::future::Future;

use tokio::signal;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};
use tracing::{error, info};

use base::net::tcp_server;

use crate::client_listener::ClientDelegate;
use crate::config::GatewayConfig;
use crate::context::GatewayContext;
use crate::internal_listener::InternalDelegate;

async fn wait_for_shutdown_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm = signal(SignalKind::terminate())?;

        tokio::select! {
            _ = signal::ctrl_c() => {
                info!("received Ctrl+C");
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM");
            }
        }
    }

    #[cfg(not(unix))]
    {
        signal::ctrl_c().await?;
        info!("received Ctrl+C");
    }

    Ok(())
}

/// 等待主任务发出关闭信号。watch 会保留最新值，避免监听任务尚未开始等待时丢失通知。
async fn wait_for_listener_shutdown(mut shutdown: watch::Receiver<bool>) {
    let _ = shutdown.changed().await;
}

enum ListenerStop {
    Signal(anyhow::Result<()>),
    Client(Result<anyhow::Result<()>, JoinError>),
    Internal(Result<anyhow::Result<()>, JoinError>),
}

enum RemainingListeners {
    Both,
    Client,
    Internal,
}

fn unexpected_listener_stop(
    name: &str,
    result: Result<anyhow::Result<()>, JoinError>,
) -> anyhow::Result<()> {
    match result {
        Ok(Ok(())) => anyhow::bail!("{name} listener stopped unexpectedly"),
        Ok(Err(err)) => Err(err.context(format!("{name} listener failed"))),
        Err(err) => Err(anyhow::anyhow!("{name} listener task failed: {err}")),
    }
}

async fn await_listener(name: &str, handle: JoinHandle<anyhow::Result<()>>) -> anyhow::Result<()> {
    match handle.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err.context(format!("{name} listener failed during shutdown"))),
        Err(err) => Err(anyhow::anyhow!("{name} listener task failed: {err}")),
    }
}

async fn supervise_listeners<F>(
    mut client_server: JoinHandle<anyhow::Result<()>>,
    mut internal_server: JoinHandle<anyhow::Result<()>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_signal: F,
) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<()>>,
{
    let stop = tokio::select! {
        signal = shutdown_signal => ListenerStop::Signal(signal),
        result = &mut client_server => ListenerStop::Client(result),
        result = &mut internal_server => ListenerStop::Internal(result),
    };

    // 监听任务只会在绑定/accept 失败或收到关闭信号后结束。未收到信号就结束时必须视为故障。
    let (mut result, remaining) = match stop {
        ListenerStop::Signal(signal) => (signal, RemainingListeners::Both),
        ListenerStop::Client(listener) => (
            unexpected_listener_stop("client", listener),
            RemainingListeners::Internal,
        ),
        ListenerStop::Internal(listener) => (
            unexpected_listener_stop("internal", listener),
            RemainingListeners::Client,
        ),
    };

    // 唤醒仍在运行的监听任务，并等待其清理完成。
    let _ = shutdown_tx.send(true);
    let peer_result = match remaining {
        RemainingListeners::Both => {
            let client = await_listener("client", client_server).await;
            let internal = await_listener("internal", internal_server).await;
            client.and(internal)
        }
        RemainingListeners::Client => await_listener("client", client_server).await,
        RemainingListeners::Internal => await_listener("internal", internal_server).await,
    };

    if let Err(err) = peer_result {
        if result.is_ok() {
            result = Err(err);
        } else {
            error!("gateway listener cleanup failed: {}", err);
        }
    }

    result
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 初始化日志
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // 加载配置
    let config_path = env::args()
        .nth(1)
        .unwrap_or_else(|| "gateway.toml".to_string());

    let config = GatewayConfig::load(&config_path)?;
    info!("config loaded from {}", config_path);
    info!(
        "client_listen={}, internal_listen={}",
        config.gateway.client_listen, config.gateway.internal_listen
    );

    let ctx = GatewayContext::new(config);

    // 关闭通知
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // 启动客户端监听
    let client_ctx = ctx.clone();
    let client_addr = ctx.config.gateway.client_listen.clone();
    let client_shutdown = shutdown_rx.clone();
    let client_server = tokio::spawn(async move {
        let builder = tcp_server::Builder::new(Box::new(move || {
            Box::new(ClientDelegate::new(client_ctx.clone()))
        }));
        builder
            .build(&client_addr, wait_for_listener_shutdown(client_shutdown))
            .await
    });

    // 启动内部监听（后端注册）
    let internal_ctx = ctx.clone();
    let internal_addr = ctx.config.gateway.internal_listen.clone();
    let internal_shutdown = shutdown_rx.clone();
    let internal_server = tokio::spawn(async move {
        let builder = tcp_server::Builder::new(Box::new(move || {
            Box::new(InternalDelegate::new(internal_ctx.clone()))
        }));
        builder
            .build(
                &internal_addr,
                wait_for_listener_shutdown(internal_shutdown),
            )
            .await
    });

    info!("gateway started");

    let result = supervise_listeners(
        client_server,
        internal_server,
        shutdown_tx,
        wait_for_shutdown_signal(),
    )
    .await;

    if result.is_ok() {
        info!("gateway stopped");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn wait_listener(shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        wait_for_listener_shutdown(shutdown).await;
        Ok(())
    }

    #[tokio::test]
    async fn listener_failure_stops_peer_and_returns_error() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let client = tokio::spawn(async { anyhow::bail!("bind failed") });
        let internal_shutdown = shutdown_rx.clone();
        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel();
        let internal = tokio::spawn(async move {
            wait_listener(internal_shutdown).await?;
            let _ = stopped_tx.send(());
            Ok(())
        });

        let result = supervise_listeners(
            client,
            internal,
            shutdown_tx,
            std::future::pending::<anyhow::Result<()>>(),
        )
        .await;

        let error = result.unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("bind failed"),
            "unexpected error: {message}"
        );
        assert!(stopped_rx.await.is_ok());
    }

    #[tokio::test]
    async fn signal_shutdown_returns_ok() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let client = tokio::spawn(wait_listener(shutdown_rx.clone()));
        let internal = tokio::spawn(wait_listener(shutdown_rx));

        let result = supervise_listeners(client, internal, shutdown_tx, async { Ok(()) }).await;

        assert!(result.is_ok());
    }
}
