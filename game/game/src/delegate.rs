use async_trait::async_trait;
use protocol::message_map::MessageType;
use std::sync::Arc;
use tracing::{debug, info, warn};

use crate::game_shared::GameShared;
use crate::player::PlayerSessionDelegate;
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::delegate::BackendDelegate;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use backend_framework::session_delegate::SessionDelegate;

#[async_trait]
impl BackendDelegate for GameShared {
    fn on_server_online(&self, service_id: u32, instance_id: u32) {
        if service_id == SERVICE_ID_BATTLE {
            let mut lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
            lifecycle.record_battle_instance(instance_id, true);
        }
        if service_id == SERVICE_ID_TOWN {
            let mut lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
            lifecycle.record_town_instance(instance_id, true);
        }
    }

    fn on_disconnected(&self) {
        {
            let mut lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
            lifecycle.disconnect_battle_gateway();
        }
        {
            let mut lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
            lifecycle.disconnect_town_gateway();
        }
        self.clear_gateway_session_state();
    }

    fn on_server_offline(&self, service_id: u32, instance_id: u32) {
        match service_id {
            SERVICE_ID_BATTLE => self.handle_battle_server_offline(instance_id),
            SERVICE_ID_TOWN => self.handle_town_server_offline(instance_id),
            _ => {}
        }
    }

    fn on_session_offline(&self, session_id: u32) {
        let mut sessions = self.account.account_sessions.lock().unwrap();
        let player_id = sessions
            .iter()
            .find_map(|(id, sid)| (*sid == session_id).then_some(*id));
        if let Some(player_id) = player_id {
            self.mark_session_offline_with_sessions(player_id, session_id, &mut sessions);
        }
    }

    fn create_session_delegate(
        &self,
        session_id: u32,
        _session: Arc<BackendSession>,
        identity: ConnectionIdentity,
    ) -> Box<dyn SessionDelegate> {
        Box::new(PlayerSessionDelegate::new(
            session_id,
            self.arc_self(),
            identity,
        ))
    }

    async fn on_server_request(
        &self,
        _source: ServerSource,
        msg: MessageType,
    ) -> anyhow::Result<MessageType> {
        warn!("unhandled server request");
        drop(msg);
        Err(anyhow::anyhow!("no handler"))
    }

    async fn on_server_push(&self, source: ServerSource, msg: MessageType) -> anyhow::Result<()> {
        match msg {
            MessageType::BattleInternalBattleResultReq(req) => {
                if source.service_id != SERVICE_ID_BATTLE {
                    warn!(
                        "rejected battle result battle_id={} from non-battle source={}",
                        req.battle_id, source
                    );
                    return Ok(());
                }
                self.handle_battle_result(source, req).await
            }
            other => {
                debug!("unhandled server push");
                drop(other);
            }
        }
        Ok(())
    }

    async fn on_shutdown(&self) {
        info!("game server global shutdown cleanup");
        self.clear_all_runtime_state();
    }
}
