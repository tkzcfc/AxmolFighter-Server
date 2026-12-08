use std::sync::Arc;

use async_trait::async_trait;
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
    shared: Arc<TownShared>,
}

impl TownDelegate {
    pub fn new(
        session: Arc<BackendSession>,
        instance_id: u32,
        config: SyncConfig,
        tables: Arc<TownTables>,
    ) -> Self {
        Self {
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
        // 只清空瞬态城镇状态；进程、注册身份和广播 tick 保留，由网关客户端重连并重新注册。
        // 玩家必须通过 game 重新进入，不能恢复旧场景或复用旧会话。
        info!("town gateway connection lost; cleared town state for reconnect");
        self.shared.clear();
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

    async fn on_server_push(&self, source: ServerSource, msg: MessageType) -> anyhow::Result<()> {
        if source.service_id != SERVICE_ID_GAME {
            warn!("rejected town server push from non-game source={}", source);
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

    use super::*;
    use crate::tables::TownMapId;

    fn enter_request(
        instance_id: i32,
        session_id: u32,
        player_id: i64,
        enter_id: u64,
    ) -> (ServerSource, MessageType) {
        (
            ServerSource::new(SERVICE_ID_GAME, instance_id),
            TownEnterSceneReq {
                enter_id,
                session_id,
                player_id,
                r#type: SceneEnterType::Map as i32,
                map_id: 1001,
                ..Default::default()
            }
            .into(),
        )
    }

    fn test_delegate() -> TownDelegate {
        TownDelegate::new(
            BackendSession::new(SERVICE_ID_TOWN, 7),
            7,
            SyncConfig::default(),
            Arc::new(TownTables::from_ids([TownMapId(1001)]).unwrap()),
        )
    }

    #[tokio::test]
    async fn game_offline_cleans_source_players_without_shutting_down_town() {
        let delegate = test_delegate();
        for (instance_id, session_id, player_id) in [(1, 10, 100), (2, 11, 101)] {
            let (source, request) = enter_request(instance_id, session_id, player_id, 1);
            delegate.on_server_request(source, request).await.unwrap();
        }

        delegate.on_server_offline(SERVICE_ID_GAME, 1);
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
    }

    #[tokio::test]
    async fn gateway_disconnect_clears_state_and_accepts_fresh_entries() {
        let delegate = test_delegate();
        for (instance_id, session_id, player_id) in [(1, 10, 100), (2, 11, 101)] {
            let (source, request) = enter_request(instance_id, session_id, player_id, 1);
            delegate.on_server_request(source, request).await.unwrap();
        }

        delegate.on_disconnected();

        // 旧会话的玩家映射与进入尝试都已清除，离开请求不再匹配玩家身份。
        for (instance_id, session_id) in [(1, 10), (2, 11)] {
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
            assert_eq!(resp.code, 0);
        }

        // 新会话重新进入时只能看到自己，旧玩家不会被恢复。
        let (source, request) = enter_request(1, 12, 100, 2);
        let resp = delegate.on_server_request(source, request).await.unwrap();
        let MessageType::TownInternalTownEnterSceneResp(resp) = resp else {
            panic!("expected town enter response");
        };
        assert_eq!(resp.code, 0);
        assert_eq!(resp.players.len(), 1);
        assert_eq!(resp.players[0].player_id, 100);
    }
}
