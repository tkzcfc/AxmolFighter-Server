use std::sync::Arc;

use async_trait::async_trait;
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::delegate::BackendDelegate;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_GAME;
use backend_framework::session::BackendSession;
use backend_framework::session_delegate::SessionDelegate;
use protocol::message_map::MessageType;
use tracing::{debug, info, warn};

use crate::rules::SyncConfig;
use crate::scene::TownShared;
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
        _identity: ConnectionIdentity,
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
            MessageType::TownInternalTownLeaveSceneReq(req) => {
                self.shared.leave_scene(game_instance_id, req).into()
            }
            MessageType::TownInternalTownSameScenePlayersReq(req) => {
                self.shared.same_scene_players(game_instance_id, req).into()
            }
            MessageType::TownInternalTownScenePlayersReq(req) => {
                self.shared.scene_players(game_instance_id, req).into()
            }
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
        let Ok(game_instance_id) = u32::try_from(source.instance_id) else {
            warn!(
                "ignored town server push without a concrete game instance source={}",
                source
            );
            return Ok(());
        };

        match msg {
            MessageType::TownInternalTownUpdateAppearanceReq(req) => {
                self.shared.update_appearance(game_instance_id, req);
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
    use protocol::town_internal::{
        TownEnterSceneReq, TownLeaveSceneReq, TownScenePlayersReq, TownUpdateAppearanceReq,
    };
    use protocol::types::{SceneEnterType, TownAppearance};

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
            Arc::new(TownTables::from_ids([TownMapId(1001), TownMapId(1002)]).unwrap()),
        )
    }

    async fn scene_players(
        delegate: &TownDelegate,
        instance_id: i32,
        session_id: u32,
        player_id: i64,
    ) -> protocol::town_internal::TownScenePlayersResp {
        let response = delegate
            .on_server_request(
                ServerSource::new(SERVICE_ID_GAME, instance_id),
                TownScenePlayersReq {
                    session_id,
                    player_id,
                    subscribed_only: false,
                }
                .into(),
            )
            .await
            .unwrap();
        let MessageType::TownInternalTownScenePlayersResp(response) = response else {
            panic!("expected town scene players response");
        };
        response
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queued_enter_recreates_presence_and_high_water_after_inline_game_offline() {
        use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
        use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
        use protocol::gateway_internal::{ForwardToServerReq, ServerOfflinePush};
        use protocol::message_map::{decode_message, encode_message};
        use tokio_util::sync::CancellationToken;

        let session = BackendSession::new(SERVICE_ID_TOWN, 7);
        let delegate = Arc::new(TownDelegate::new(
            session.clone(),
            7,
            SyncConfig::default(),
            Arc::new(TownTables::from_ids([TownMapId(1001)]).unwrap()),
        ));
        session.set_delegate(delegate.clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        session.set_gateway_tx(tx);
        let shutdown = CancellationToken::new();
        let dispatcher = session.start_server_dispatcher(shutdown.clone());
        let control = |msg: MessageType| {
            let (id, payload) = encode_message(&msg).unwrap();
            session.handle_control_frame(BackendFrame {
                cmd: BACKEND_CMD_CONTROL,
                msg_id: id as u16,
                serial: 0,
                session_id: 0,
                payload: payload.into(),
            });
        };
        let snapshot = || {
            delegate.shared.scene_players(
                1,
                TownScenePlayersReq {
                    session_id: 10,
                    player_id: 100,
                    subscribed_only: false,
                },
            )
        };
        let (source, initial) = enter_request(1, 10, 100, 5);
        delegate.on_server_request(source, initial).await.unwrap();
        let before = snapshot();
        assert_eq!(before.code, 0);
        assert!(before.scene.is_some());
        assert_eq!(before.enter_ids, [5]);
        assert_eq!(before.accepted_enter_ids, [5]);

        // No yield on this runtime until after both control frames and the cleanup snapshot.
        let (_, queued) = enter_request(1, 10, 100, 6);
        let (id, payload) = encode_message(&queued).unwrap();
        control(MessageType::GatewayInternalForwardToServerReq(
            ForwardToServerReq {
                source_service_id: SERVICE_ID_GAME,
                source_instance_id: 1,
                target_service_id: SERVICE_ID_TOWN,
                target_instance_id: 7,
                payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, -42, 0, &payload).to_vec(),
            },
        ));
        assert_eq!(snapshot().enter_ids, [5]);
        control(MessageType::GatewayInternalServerOfflinePush(
            ServerOfflinePush {
                service_id: SERVICE_ID_GAME,
                instance_id: 1,
            },
        ));
        let absent = snapshot();
        assert_eq!(absent.code, 0);
        assert!(absent.scene.is_none() && absent.players.is_empty());
        assert_eq!(absent.enter_ids, [0]);
        assert_eq!(absent.accepted_enter_ids, [0]);
        assert!(rx.try_recv().is_err());

        // Characterize the risk: game offline does not invalidate the gateway queue.
        let data = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("missing queued Enter reply")
            .unwrap();
        let outer = try_extract_frame(&mut data.as_ref().into())
            .unwrap()
            .unwrap();
        let MessageType::GatewayInternalForwardToServerReq(reply) =
            decode_message(outer.msg_id.into(), &outer.payload).unwrap()
        else {
            panic!("expected forwarded reply");
        };
        assert_eq!(
            (reply.target_service_id, reply.target_instance_id),
            (SERVICE_ID_GAME, 1)
        );
        let inner = try_extract_frame(&mut reply.payload.as_slice().into())
            .unwrap()
            .unwrap();
        assert_eq!(inner.serial, 42);
        let MessageType::TownInternalTownEnterSceneResp(entered) =
            decode_message(inner.msg_id.into(), &inner.payload).unwrap()
        else {
            panic!("expected Enter reply");
        };
        assert_eq!((entered.code, entered.enter_id), (0, 6));
        let after = snapshot();
        assert_eq!(after.code, 0);
        assert!(after.scene.is_some());
        assert_eq!(after.scene, entered.scene);
        assert_eq!(after.player_ids, [100]);
        assert_eq!(after.enter_ids, [6]);
        assert_eq!(after.accepted_enter_ids, [6]);
        shutdown.cancel();
        dispatcher.await.unwrap();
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

    #[tokio::test]
    async fn same_scene_query_only_returns_live_members_of_requester_scene() {
        let delegate = test_delegate();
        for (session_id, player_id, map_id) in [(10, 100, 1001), (11, 101, 1001), (12, 102, 1002)] {
            let (source, mut request) = enter_request(1, session_id, player_id, 1);
            if let MessageType::TownInternalTownEnterSceneReq(ref mut enter) = request {
                enter.map_id = map_id;
            }
            delegate.on_server_request(source, request).await.unwrap();
        }

        let response = delegate
            .on_server_request(
                ServerSource::new(SERVICE_ID_GAME, 1),
                protocol::town_internal::TownSameScenePlayersReq {
                    session_id: 10,
                    player_id: 100,
                    target_player_ids: vec![101, 102, 999],
                }
                .into(),
            )
            .await
            .unwrap();
        let MessageType::TownInternalTownSameScenePlayersResp(response) = response else {
            panic!("expected same-scene query response");
        };
        assert_eq!(response.code, 0);
        assert_eq!(response.same_scene_player_ids, vec![101]);
    }

    #[tokio::test]
    async fn scene_snapshot_preserves_entry_high_water_across_leave_and_reports_acceptance() {
        let delegate = test_delegate();
        let (source, request) = enter_request(1, 40, 400, 5);
        assert!(
            matches!(delegate.on_server_request(source, request).await.unwrap(),
            MessageType::TownInternalTownEnterSceneResp(resp) if resp.code == 0 && resp.enter_id == 5)
        );
        let source = ServerSource::new(SERVICE_ID_GAME, 1);
        let query = || {
            protocol::town_internal::TownScenePlayersReq {
                session_id: 40,
                player_id: 400,
                subscribed_only: false,
            }
            .into()
        };
        let snapshot = delegate.on_server_request(source, query()).await.unwrap();
        assert!(
            matches!(snapshot, MessageType::TownInternalTownScenePlayersResp(resp)
            if resp.code == 0 && resp.enter_ids == vec![5] && resp.accepted_enter_ids == vec![5])
        );

        delegate
            .on_server_request(
                source,
                TownLeaveSceneReq {
                    session_id: 40,
                    player_id: 400,
                }
                .into(),
            )
            .await
            .unwrap();
        let absent = delegate.on_server_request(source, query()).await.unwrap();
        assert!(
            matches!(absent, MessageType::TownInternalTownScenePlayersResp(resp)
            if resp.code == 0 && resp.scene.is_none() && resp.enter_ids == vec![5]
                && resp.accepted_enter_ids == vec![0])
        );

        let (source, stale) = enter_request(1, 40, 400, 5);
        assert!(
            matches!(delegate.on_server_request(source, stale).await.unwrap(),
            MessageType::TownInternalTownEnterSceneResp(resp) if resp.code == 409)
        );
        let (source, fresh) = enter_request(1, 40, 400, 6);
        assert!(
            matches!(delegate.on_server_request(source, fresh).await.unwrap(),
            MessageType::TownInternalTownEnterSceneResp(resp) if resp.code == 0 && resp.enter_id == 6)
        );
        let snapshot = delegate
            .on_server_request(ServerSource::new(SERVICE_ID_GAME, 1), query())
            .await
            .unwrap();
        assert!(
            matches!(snapshot, MessageType::TownInternalTownScenePlayersResp(resp)
            if resp.enter_ids == vec![6] && resp.accepted_enter_ids == vec![6])
        );
    }

    #[tokio::test]
    async fn foreign_game_instance_cannot_leave_or_update_another_games_presence() {
        // 修复前：leave/appearance 不带 game instance；只调外源 appearance 不读回
        // 无法证明 instance 已传入，外源可改写另一实例的在场。
        let delegate = test_delegate();
        let (source, request) = enter_request(1, 10, 100, 1);
        delegate.on_server_request(source, request).await.unwrap();

        let owned = TownAppearance {
            class_id: 7,
            name: "owner".to_string(),
            level: 3,
            ..Default::default()
        };
        delegate
            .on_server_push(
                ServerSource::new(SERVICE_ID_GAME, 1),
                TownUpdateAppearanceReq {
                    session_id: 10,
                    player_id: 100,
                    appearance: Some(owned.clone()),
                }
                .into(),
            )
            .await
            .unwrap();
        let snapshot = scene_players(&delegate, 1, 10, 100).await;
        assert_eq!(snapshot.code, 0);
        assert_eq!(snapshot.player_ids, vec![100]);
        let appearance = snapshot.players[0]
            .appearance
            .as_ref()
            .expect("entered player appearance");
        assert_eq!(snapshot.players[0].player_id, 100);
        assert_eq!(appearance.class_id, owned.class_id);
        assert_eq!(appearance.name, owned.name);
        assert_eq!(appearance.level, owned.level);

        let hijack = TownAppearance {
            class_id: 9,
            name: "hijack".to_string(),
            level: 99,
            ..Default::default()
        };
        delegate
            .on_server_push(
                ServerSource::new(SERVICE_ID_GAME, 2),
                TownUpdateAppearanceReq {
                    session_id: 10,
                    player_id: 100,
                    appearance: Some(hijack.clone()),
                }
                .into(),
            )
            .await
            .unwrap();
        let snapshot = scene_players(&delegate, 1, 10, 100).await;
        let appearance = snapshot.players[0]
            .appearance
            .as_ref()
            .expect("appearance after foreign push");
        assert_eq!(snapshot.player_ids, vec![100]);
        assert_eq!(snapshot.players[0].player_id, 100);
        assert_eq!(appearance.class_id, owned.class_id);
        assert_eq!(appearance.name, owned.name);
        assert_eq!(appearance.level, owned.level);

        // 无 concrete instance 的 appearance push 在解析边界丢弃，不得改写。
        delegate
            .on_server_push(
                ServerSource::any_instance(SERVICE_ID_GAME),
                TownUpdateAppearanceReq {
                    session_id: 10,
                    player_id: 100,
                    appearance: Some(hijack),
                }
                .into(),
            )
            .await
            .unwrap();
        let snapshot = scene_players(&delegate, 1, 10, 100).await;
        let appearance = snapshot.players[0]
            .appearance
            .as_ref()
            .expect("appearance after untyped instance push");
        assert_eq!(snapshot.player_ids, vec![100]);
        assert_eq!(snapshot.players[0].player_id, 100);
        assert_eq!(appearance.class_id, owned.class_id);
        assert_eq!(appearance.name, owned.name);
        assert_eq!(appearance.level, owned.level);

        let resp = delegate
            .on_server_request(
                ServerSource::new(SERVICE_ID_GAME, 2),
                TownLeaveSceneReq {
                    session_id: 10,
                    player_id: 100,
                }
                .into(),
            )
            .await
            .unwrap();
        let MessageType::TownInternalTownLeaveSceneResp(resp) = resp else {
            panic!("expected town leave response");
        };
        assert_eq!(resp.code, 403);
        assert_eq!(
            scene_players(&delegate, 1, 10, 100).await.player_ids,
            vec![100]
        );

        let resp = delegate
            .on_server_request(
                ServerSource::new(SERVICE_ID_GAME, 1),
                TownLeaveSceneReq {
                    session_id: 10,
                    player_id: 999,
                }
                .into(),
            )
            .await
            .unwrap();
        let MessageType::TownInternalTownLeaveSceneResp(resp) = resp else {
            panic!("expected town leave response");
        };
        assert_eq!(resp.code, 403);

        let resp = delegate
            .on_server_request(
                ServerSource::new(SERVICE_ID_GAME, 1),
                TownLeaveSceneReq {
                    session_id: 10,
                    player_id: 100,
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
}
