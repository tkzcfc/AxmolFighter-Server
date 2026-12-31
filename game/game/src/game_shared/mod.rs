use std::sync::atomic::AtomicU64;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::session::BackendSession;
use protocol::message_map::MessageType;
use sqlx::PgPool;

use crate::account::AccountRuntime;
use crate::app::party::TrustedOpening;
use crate::domain::DomainState;
use crate::player::MainlineAuthority;
use crate::tables::GameTables;

mod battle_result;
mod data;
mod duel_rejoin;
mod party_dungeon;
mod party_entry;
mod party_membership;
mod party_recovery;
#[cfg(test)]
mod party_regressions;
mod party_return;
mod service_offline;
mod sessions;
#[cfg(test)]
mod tests;
mod town_presence;
pub(crate) mod town_snapshot;

pub(crate) use data::SnapshotLoad;
pub(crate) use duel_rejoin::DuelRejoinDecision;

// An opening consumer cannot be installed independently of durable readback.
// Every session uses this same immutable host composition, not a login credential.
struct MainlineHost {
    authority: Arc<dyn MainlineAuthority>,
    opening: Option<Arc<dyn TrustedOpening>>,
}

/// 装配游戏服依赖。跨域提交由子模块在同一组账号和业务域锁下协调。
pub struct GameShared {
    pub session: Arc<BackendSession>,
    pub pool: PgPool,
    pub tables: Arc<GameTables>,
    pub(crate) account: AccountRuntime,
    pub(crate) domain: DomainState,
    mainline: Option<MainlineHost>,
    self_weak: OnceLock<Weak<Self>>,
    random_seed_counter: AtomicU64,
}

impl GameShared {
    pub fn new(pool: PgPool, tables: Arc<GameTables>, session: Arc<BackendSession>) -> Arc<Self> {
        Self::assemble(pool, tables, session, None)
    }

    /// Composition root only. No production provider is installed by default.
    #[allow(dead_code)]
    pub(crate) fn with_mainline(
        pool: PgPool,
        tables: Arc<GameTables>,
        session: Arc<BackendSession>,
        authority: Arc<dyn MainlineAuthority>,
        opening: Option<Arc<dyn TrustedOpening>>,
    ) -> Arc<Self> {
        Self::assemble(pool, tables, session, Some(MainlineHost { authority, opening }))
    }

    pub(crate) fn mainline_authority(&self) -> Option<&Arc<dyn MainlineAuthority>> {
        self.mainline.as_ref().map(|host| &host.authority)
    }

    pub(crate) fn personal_opening(&self) -> Option<&dyn TrustedOpening> {
        self.mainline.as_ref()?.opening.as_deref()
    }

    fn assemble(
        pool: PgPool,
        tables: Arc<GameTables>,
        session: Arc<BackendSession>,
        mainline: Option<MainlineHost>,
    ) -> Arc<Self> {
        let seed_init = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        Arc::new_cyclic(|weak| {
            let s = Self {
                session,
                pool,
                tables,
                mainline,
                domain: DomainState::new(seed_init),
                account: AccountRuntime::new(),
                self_weak: OnceLock::new(),
                random_seed_counter: AtomicU64::new(seed_init.max(1)),
            };
            s.self_weak.set(weak.clone()).ok();
            s
        })
    }

    pub(crate) fn arc_self(&self) -> Arc<Self> {
        self.self_weak.get().unwrap().upgrade().unwrap()
    }

    // ── 网络收发（委托给 BackendSession） ───────────────────

    pub fn send_msg(&self, msg: &MessageType, serial: i32, session_id: u32) {
        self.session.send_msg(msg, serial, session_id);
    }

    pub async fn request_gateway_timeout(
        &self,
        msg: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        self.session.request_gateway_timeout(msg, timeout).await
    }

    pub async fn request_server_timeout(
        &self,
        target: ServerSource,
        msg: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        self.session
            .request_server_timeout(target, msg, timeout)
            .await
    }

    /// 向网关发 RPC 请求(默认超时 10s)。
    pub async fn request_gateway(&self, msg: MessageType) -> Result<MessageType, RpcError> {
        self.session.request_gateway(msg).await
    }

    /// 向其他服务发 RPC 请求(默认超时 10s)。
    pub async fn request_server(
        &self,
        target: ServerSource,
        msg: MessageType,
    ) -> Result<MessageType, RpcError> {
        self.session.request_server(target, msg).await
    }
}
