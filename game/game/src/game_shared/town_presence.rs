use super::GameShared;
use super::town_snapshot::is_absent;
use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::message_map::MessageType;
use protocol::town_internal::{TownScenePlayersReq, TownScenePlayersResp};
use std::time::Duration;

fn scene_query(
    session_id: u32,
    player_id: i64,
    instance: u32,
    subscribed_only: bool,
) -> (ServerSource, MessageType) {
    (
        ServerSource::new(SERVICE_ID_TOWN, instance as i32),
        MessageType::TownInternalTownScenePlayersReq(TownScenePlayersReq {
            session_id,
            player_id,
            subscribed_only,
        }),
    )
}

impl GameShared {
    pub(crate) async fn town_scene_players(
        &self,
        session_id: u32,
        player_id: i64,
    ) -> Result<TownScenePlayersResp, RpcError> {
        let town_instance = self
            .domain
            .town
            .town_instance_for_session(session_id)
            .ok_or_else(|| RpcError::Send("player is not in town".to_string()))?;
        let (target, request) = scene_query(session_id, player_id, town_instance, false);
        match self.request_server(target, request).await? {
            MessageType::TownInternalTownScenePlayersResp(resp) if resp.code == 0 => Ok(resp),
            MessageType::TownInternalTownScenePlayersResp(resp) => {
                Err(RpcError::Send(resp.message))
            }
            _ => Err(RpcError::Send(
                "invalid town scene-player response".to_string(),
            )),
        }
    }

    /// 代指定 session 离开城镇场景（用于决斗等需要同时移动双方的流程）。
    pub(crate) async fn leave_town_for_session(&self, session_id: u32) -> bool {
        self.leave_town_session(session_id, true).await
    }

    pub(crate) async fn leave_town_session(&self, session_id: u32, remove_party: bool) -> bool {
        self.leave_town_session_timeout(session_id, remove_party, Duration::from_secs(10))
            .await
    }

    pub(super) async fn leave_town_session_timeout(
        &self,
        session_id: u32,
        remove_party: bool,
        timeout: Duration,
    ) -> bool {
        use protocol::town_internal::TownLeaveSceneReq;

        let (player_id, original, epoch) = {
            let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
            let sessions = self.account.account_sessions.lock().unwrap();
            let Some(player_id) = sessions
                .iter()
                .find_map(|(pid, sid)| (*sid == session_id).then_some(*pid))
            else {
                return false;
            };
            let original = self
                .domain
                .town
                .town_sessions
                .lock()
                .unwrap()
                .get(&session_id)
                .copied();
            let Some(original) = original else {
                if remove_party {
                    self.remove_party_member_with_sessions(player_id, &sessions);
                }
                return true;
            };
            if lifecycle.instances.get(&original.instance_id) == Some(&false) {
                return false;
            }
            (player_id, original, lifecycle.epoch)
        };

        let leave_req = MessageType::TownInternalTownLeaveSceneReq(TownLeaveSceneReq {
            session_id,
            player_id,
        });
        let confirmed = matches!(self
            .request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, original.instance_id as i32),
                leave_req,
                timeout,
            )
            .await,
            Ok(MessageType::TownInternalTownLeaveSceneResp(resp)) if resp.code == 0);
        if !confirmed
            && !self
                .query_town_presence_timeout(session_id, player_id, original.instance_id, false, timeout)
                .await
                .is_ok_and(|snapshot| is_absent(&snapshot, player_id))
        {
            return false;
        }
        // The evidence and its authority are committed together, before a restart,
        // replacement login or a new binding can invalidate the original leave.
        let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut towns = self.domain.town.town_sessions.lock().unwrap();
        if lifecycle.epoch != epoch
            || sessions.get(&player_id) != Some(&session_id)
            || towns.get(&session_id) != Some(&original)
        {
            return false;
        }
        self.domain
            .town
            .clear_town_session_locked(&mut towns, session_id);
        if remove_party {
            self.remove_party_member_with_sessions(player_id, &sessions);
        }
        true
    }

    pub(crate) async fn query_town_presence(
        &self,
        session_id: u32,
        player_id: i64,
        town_instance_id: u32,
    ) -> Result<TownScenePlayersResp, RpcError> {
        self.query_town_presence_timeout(
            session_id,
            player_id,
            town_instance_id,
            false,
            Duration::from_secs(10),
        )
        .await
    }

    pub(super) async fn query_town_presence_timeout(
        &self,
        session_id: u32,
        player_id: i64,
        town_instance_id: u32,
        subscribed_only: bool,
        timeout: Duration,
    ) -> Result<TownScenePlayersResp, RpcError> {
        let (target, request) =
            scene_query(session_id, player_id, town_instance_id, subscribed_only);
        match self.request_server_timeout(target, request, timeout).await? {
            MessageType::TownInternalTownScenePlayersResp(snapshot) => Ok(snapshot),
            _ => Err(RpcError::Send("invalid Town presence response".into())),
        }
    }

    pub(crate) async fn leave_town_for_party_dungeon(&self, session_id: u32) -> bool {
        if !self.leave_town_session(session_id, false).await {
            return false;
        }
        match self
            .request_gateway(MessageType::GatewayInternalUnbindServiceReq(
                protocol::gateway_internal::UnbindServiceReq {
                    session_id,
                    service_id: SERVICE_ID_TOWN,
                },
            ))
            .await
        {
            Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0
                    && resp.session_id == session_id
                    && resp.service_id == SERVICE_ID_TOWN =>
            {
                true
            }
            _ => false,
        }
    }
}
