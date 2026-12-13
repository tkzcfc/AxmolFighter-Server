use super::GameShared;
use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::message_map::MessageType;
use std::time::Duration;

impl GameShared {
    pub(crate) async fn town_scene_players(
        &self,
        session_id: u32,
        player_id: i64,
    ) -> Result<protocol::town_internal::TownScenePlayersResp, RpcError> {
        let town_instance = self
            .domain
            .town
            .town_instance_for_session(session_id)
            .ok_or_else(|| RpcError::Send("player is not in town".to_string()))?;
        let response = self
            .request_server(
                ServerSource::new(SERVICE_ID_TOWN, town_instance as i32),
                MessageType::TownInternalTownScenePlayersReq(
                    protocol::town_internal::TownScenePlayersReq {
                        session_id,
                        player_id,
                        subscribed_only: false,
                    },
                ),
            )
            .await?;
        match response {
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
        let absent = if confirmed {
            true
        } else {
            // An absent snapshot names exactly the queried player and retains its
            // attempt high-water mark. Empty/mismatched metadata cannot prove leave.
            matches!(self.query_town_presence_timeout(session_id, player_id, original.instance_id, false, timeout).await,
                Ok(snapshot) if snapshot.code == 0 && snapshot.scene.is_none()
                    && snapshot.players.is_empty() && snapshot.player_ids == [player_id]
                    && snapshot.enter_ids.len() == 1 && snapshot.accepted_enter_ids == [0])
        };
        if !absent {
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
        towns.remove(&session_id);
        let mut by_instance = self.domain.town.town_instance_sessions.lock().unwrap();
        if let Some(town_sessions) = by_instance.get_mut(&original.instance_id) {
            town_sessions.remove(&session_id);
            if town_sessions.is_empty() {
                by_instance.remove(&original.instance_id);
            }
        }
        drop(by_instance);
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
    ) -> Result<protocol::town_internal::TownScenePlayersResp, RpcError> {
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
    ) -> Result<protocol::town_internal::TownScenePlayersResp, RpcError> {
        match self
            .request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, town_instance_id as i32),
                MessageType::TownInternalTownScenePlayersReq(
                    protocol::town_internal::TownScenePlayersReq {
                        session_id,
                        player_id,
                        subscribed_only,
                    },
                ),
                timeout,
            )
            .await?
        {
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
