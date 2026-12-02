use std::sync::Arc;

use async_trait::async_trait;
use backend_framework::bootstrap::ShutdownHandle;
use backend_framework::delegate::BackendDelegate;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use backend_framework::session_delegate::SessionDelegate;
use protocol::message_map::MessageType;
use tracing::{debug, info, warn};

use crate::scene::{SyncConfig, TownShared};
use crate::tables::TownTables;

pub struct TownDelegate {
    shutdown: ShutdownHandle,
    shared: Arc<TownShared>,
}

impl TownDelegate {
    pub fn new(
        session: Arc<BackendSession>,
        shutdown: ShutdownHandle,
        instance_id: u32,
        config: SyncConfig,
        tables: Arc<TownTables>,
    ) -> Self {
        Self {
            shutdown,
            shared: TownShared::new(session, instance_id, config, tables),
        }
    }
}

struct TownSessionDelegate {
    session_id: u32,
    shared: Arc<TownShared>,
}

impl TownSessionDelegate {
    fn new(session_id: u32, shared: Arc<TownShared>) -> Self {
        Self { session_id, shared }
    }
}

#[async_trait]
impl SessionDelegate for TownSessionDelegate {
    async fn on_client_request(&self, msg: MessageType) -> anyhow::Result<MessageType> {
        warn!(
            "town has no client request handler for session={}",
            self.session_id
        );
        drop(msg);
        Err(anyhow::anyhow!("no handler"))
    }

    async fn on_client_push(&self, msg: MessageType) -> anyhow::Result<()> {
        match msg {
            MessageType::TownTownMoveReport(report) => {
                self.shared.move_report(self.session_id, report);
            }
            other => {
                debug!("unhandled town client push session={}", self.session_id);
                drop(other);
            }
        }
        Ok(())
    }

    async fn on_stop(&self) {
        self.shared.leave_session(self.session_id);
    }
}

#[async_trait]
impl BackendDelegate for TownDelegate {
    fn on_connected(&self) {
        info!("town server connected to gateway");
    }

    fn on_disconnected(&self) {
        info!("town server disconnected from gateway, shutting down");
        self.shared.clear();
        self.shutdown.request_shutdown();
    }

    fn on_server_offline(&self, service_id: u32, instance_id: u32) {
        info!(
            "backend server offline service_id={} instance_id={}",
            service_id, instance_id
        );
        if service_id == SERVICE_ID_GAME {
            self.shared.leave_game_instance(instance_id);
        }
    }

    fn create_session_delegate(
        &self,
        session_id: u32,
        _session: Arc<BackendSession>,
    ) -> Box<dyn SessionDelegate> {
        Box::new(TownSessionDelegate::new(session_id, self.shared.clone()))
    }

    async fn on_server_request(
        &self,
        source: ServerSource,
        msg: MessageType,
    ) -> anyhow::Result<MessageType> {
        if source.service_id != SERVICE_ID_GAME {
            warn!(
                "rejected town server request from non-game source={}",
                source
            );
            return Err(anyhow::anyhow!("town request must come from game server"));
        }
        let game_instance_id = u32::try_from(source.instance_id)
            .map_err(|_| anyhow::anyhow!("town request must have a concrete game instance"))?;

        let resp = match msg {
            MessageType::TownInternalTownEnterSceneReq(req) => {
                self.shared.enter_scene(game_instance_id, req).into()
            }
            MessageType::TownInternalTownLeaveSceneReq(req) => self.shared.leave_scene(req).into(),
            other => {
                warn!("unhandled town server request source={}", source);
                drop(other);
                return Err(anyhow::anyhow!("no handler"));
            }
        };
        Ok(resp)
    }

    async fn on_server_push(
        &self,
        source: ServerSource,
        msg: MessageType,
    ) -> anyhow::Result<()> {
        if source.service_id != SERVICE_ID_GAME {
            warn!(
                "rejected town server push from non-game source={}",
                source
            );
            return Ok(());
        }

        match msg {
            MessageType::TownInternalTownUpdateAppearanceReq(req) => {
                self.shared.update_appearance(req);
            }
            other => {
                warn!("unhandled town server push source={}", source);
                drop(other);
            }
        }
        Ok(())
    }

    async fn on_shutdown(&self) {
        self.shared.clear();
    }
}

#[cfg(test)]
mod tests {
    use backend_framework::service_id::SERVICE_ID_TOWN;
    use protocol::town_internal::{TownEnterSceneReq, TownLeaveSceneReq};
    use protocol::types::SceneEnterType;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::tables::TownMapId;

    #[tokio::test]
    async fn game_offline_cleans_source_players_without_shutting_down_town() {
        let shutdown = CancellationToken::new();
        let delegate = TownDelegate::new(
            BackendSession::new(SERVICE_ID_TOWN, 7),
            ShutdownHandle::new(shutdown.clone()),
            7,
            SyncConfig::default(),
            Arc::new(TownTables::from_ids([TownMapId(1001)]).unwrap()),
        );
        for (instance_id, session_id, player_id) in [(1, 10, 100), (2, 11, 101)] {
            delegate
                .on_server_request(
                    ServerSource::new(SERVICE_ID_GAME, instance_id),
                    TownEnterSceneReq {
                        session_id,
                        player_id,
                        r#type: SceneEnterType::Map as i32,
                        map_id: 1001,
                        ..Default::default()
                    }
                    .into(),
                )
                .await
                .unwrap();
        }

        delegate.on_server_offline(SERVICE_ID_GAME, 1);
        assert!(!shutdown.is_cancelled());
        // 被清理会话的离开请求已无归属；其余实例的会话仍须校验玩家身份。
        for (instance_id, session_id, expected_code) in [(1, 10, 0), (2, 11, 403)] {
            let resp = delegate
                .on_server_request(
                    ServerSource::new(SERVICE_ID_GAME, instance_id),
                    TownLeaveSceneReq {
                        session_id,
                        player_id: 999,
                    }
                    .into(),
                )
                .await
                .unwrap();
            let MessageType::TownInternalTownLeaveSceneResp(resp) = resp else {
                panic!("expected town leave response");
            };
            assert_eq!(resp.code, expected_code);
        }

        delegate.on_disconnected();
        assert!(shutdown.is_cancelled());
    }
}
