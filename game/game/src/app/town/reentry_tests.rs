use std::sync::Arc;

use protocol::gateway_client::GatewayErrorResp;
use protocol::gateway_internal::BindServiceResp;
use protocol::town_internal::{TownEnterSceneResp, TownLeaveSceneResp};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinHandle;

use super::tests::{
    assert_no_more_requests, enter_request, grouped_delegate, next_request_to_town_instance,
    presence, reply_bind, reply_frame, reply_from_town, reply_original_presence, scene,
};
use super::*;

type Requests = UnboundedReceiver<bytes::Bytes>;

async fn grouped_session() -> (Arc<PlayerSessionDelegate>, Requests) {
    let delegate = grouped_delegate();
    delegate.shared.pool.close().await;
    let (sender, requests) = unbounded_channel();
    delegate.shared.session.set_gateway_tx(sender);
    (delegate, requests)
}

async fn enter_until_bind(
    delegate: &Arc<PlayerSessionDelegate>,
    requests: &mut Requests,
    enter_id: u64,
    target: i32,
    accepted_map: u32,
) -> (JoinHandle<EnterSceneResp>, i32) {
    let running = delegate.clone();
    let task =
        tokio::spawn(async move { running.handle_enter_scene(enter_request(enter_id)).await });
    if target != -1 {
        reply_original_presence(delegate, requests).await;
    }
    let (enter, message) = next_request_to_town_instance(requests, target).await;
    let MessageType::TownInternalTownEnterSceneReq(req) = message else {
        panic!("expected Town enter request");
    };
    assert_eq!(
        (req.session_id, req.player_id, req.enter_id),
        (42, 100, enter_id)
    );
    assert_eq!(req.map_id, 1001);
    let accepted = presence(Some(scene(accepted_map)), enter_id, enter_id);
    reply_from_town(
        &delegate.shared.session,
        enter.serial,
        TownEnterSceneResp {
            enter_id,
            town_instance_id: 7,
            scene: accepted.scene,
            players: accepted.players,
            ..Default::default()
        }
        .into(),
    );
    let (bind, message) = next_request_to_town_instance(requests, 7).await;
    let MessageType::GatewayInternalBindServiceReq(req) = message else {
        panic!("expected gateway Town bind");
    };
    assert_eq!(
        (req.session_id, req.service_id, req.target_instance_id),
        (42, SERVICE_ID_TOWN, 7)
    );
    assert!(!task.is_finished());
    (task, bind.serial)
}

async fn pending_rollback(requests: &mut Requests) -> i32 {
    let (leave, message) = next_request_to_town_instance(requests, 7).await;
    let MessageType::TownInternalTownLeaveSceneReq(req) = message else {
        panic!("expected Town rollback");
    };
    assert_eq!((req.session_id, req.player_id), (42, 100));
    leave.serial
}

async fn assert_failed_entry(task: JoinHandle<EnterSceneResp>, code: i32) {
    let response = task.await.unwrap();
    assert_eq!((response.code, response.enter_id), (code, 11));
    assert!(response.scene.is_none() && response.players.is_empty());
}

#[tokio::test]
async fn grouped_reentry_bind_failure_allows_next_enter_on_the_same_session() {
    let (delegate, mut requests) = grouped_session().await;
    let party = delegate.shared.domain.party.party_for_player(100).unwrap();
    delegate.shared.domain.town.bind_town_session(43, 7);
    let (task, bind) = enter_until_bind(&delegate, &mut requests, 11, 7, 1001).await;
    reply_bind(&delegate, bind, 403);
    let leave = pending_rollback(&mut requests).await;
    assert!(!task.is_finished());
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        Some(7)
    );
    reply_from_town(
        &delegate.shared.session,
        leave,
        TownLeaveSceneResp::default().into(),
    );
    assert_failed_entry(task, 403).await;
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        None
    );
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(43),
        Some(7)
    );
    assert_eq!(
        delegate.shared.domain.party.party_for_player(100),
        Some(party.clone())
    );
    assert_no_more_requests(&mut requests);

    // Town 已删除在场并保留编号 11。重试应直接进城，不再向旧实例索取原在场。
    let (retry, bind) = enter_until_bind(&delegate, &mut requests, 12, -1, 1001).await;
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        None
    );
    reply_bind(&delegate, bind, 0);
    let response = retry.await.unwrap();
    assert_eq!((response.code, response.enter_id), (0, 12));
    assert_eq!(response.scene, Some(scene(1001)));
    assert_eq!(
        response.players,
        presence(Some(scene(1001)), 12, 12).players
    );
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        Some(7)
    );
    assert_eq!(
        delegate.shared.domain.party.party_for_player(100),
        Some(party)
    );
    assert_no_more_requests(&mut requests);
}

#[tokio::test]
async fn grouped_reentry_still_requires_presence_for_an_existing_binding() {
    let (delegate, mut requests) = grouped_session().await;
    let party = delegate.shared.domain.party.party_for_player(100).unwrap();
    let running = delegate.clone();
    let task = tokio::spawn(async move { running.handle_enter_scene(enter_request(11)).await });
    let (query, message) = next_request_to_town_instance(&mut requests, 7).await;
    let MessageType::TownInternalTownScenePlayersReq(req) = message else {
        panic!("expected original Town presence query");
    };
    assert_eq!((req.session_id, req.player_id), (42, 100));
    reply_from_town(
        &delegate.shared.session,
        query.serial,
        presence(None, 10, 0).into(),
    );
    assert_failed_entry(task, 409).await;
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        Some(7)
    );
    assert_eq!(
        delegate.shared.domain.party.party_for_player(100),
        Some(party)
    );
    assert_no_more_requests(&mut requests);
}

#[tokio::test]
async fn grouped_reentry_lost_rollback_reply_requires_confirmed_absence() {
    for (snapshot, expected_binding) in [
        (presence(None, 11, 0), None),
        (presence(Some(scene(1001)), 11, 11), Some(7)),
        (presence(None, 11, 11), Some(7)),
    ] {
        let (delegate, mut requests) = grouped_session().await;
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
        let (task, bind) = enter_until_bind(&delegate, &mut requests, 11, 7, 1001).await;
        delegate.shared.session.handle_control_frame(reply_frame(
            bind,
            BindServiceResp {
                session_id: 43,
                service_id: SERVICE_ID_TOWN,
                instance_id: 7,
                ..Default::default()
            }
            .into(),
        ));
        pending_rollback(&mut requests).await;
        delegate.shared.session.clear_gateway_tx();
        let (sender, mut reconciled) = unbounded_channel();
        delegate.shared.session.set_gateway_tx(sender);
        let (query, message) = next_request_to_town_instance(&mut reconciled, 7).await;
        let MessageType::TownInternalTownScenePlayersReq(req) = message else {
            panic!("expected Town presence reconciliation");
        };
        assert_eq!((req.session_id, req.player_id), (42, 100));
        reply_from_town(&delegate.shared.session, query.serial, snapshot.into());
        assert_failed_entry(task, -1).await;
        assert_eq!(
            delegate.shared.domain.town.town_instance_for_session(42),
            expected_binding
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
        assert_no_more_requests(&mut requests);
        assert_no_more_requests(&mut reconciled);
    }
}

#[tokio::test]
async fn grouped_reentry_late_bind_cannot_overwrite_or_roll_back_a_new_instance() {
    for code in [0, 403] {
        let (delegate, mut requests) = grouped_session().await;
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
        let (task, bind) = enter_until_bind(&delegate, &mut requests, 11, 7, 1001).await;
        delegate.shared.domain.town.bind_town_session(42, 8);
        reply_bind(&delegate, bind, code);
        assert_failed_entry(task, 409).await;
        assert_eq!(
            delegate.shared.domain.town.town_instance_for_session(42),
            Some(8)
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
        assert_no_more_requests(&mut requests);
    }
}

#[tokio::test]
async fn grouped_reentry_late_rollback_cannot_clear_a_new_binding() {
    for instance in [7, 8] {
        let (delegate, mut requests) = grouped_session().await;
        let party = delegate.shared.domain.party.party_for_player(100).unwrap();
        let (task, bind) = enter_until_bind(&delegate, &mut requests, 11, 7, 1001).await;
        reply_bind(&delegate, bind, 403);
        let leave = pending_rollback(&mut requests).await;
        delegate.shared.domain.town.bind_town_session(42, instance);
        reply_from_town(
            &delegate.shared.session,
            leave,
            TownLeaveSceneResp::default().into(),
        );
        assert_failed_entry(task, 403).await;
        assert_eq!(
            delegate.shared.domain.town.town_instance_for_session(42),
            Some(instance)
        );
        assert_eq!(
            delegate.shared.domain.party.party_for_player(100),
            Some(party)
        );
        assert_no_more_requests(&mut requests);
    }
}

#[tokio::test]
async fn grouped_reentry_changed_scene_stays_ungrouped_after_gateway_error() {
    let (delegate, mut requests) = grouped_session().await;
    let (task, bind) = enter_until_bind(&delegate, &mut requests, 11, 7, 2002).await;
    assert_eq!(delegate.shared.domain.party.party_for_player(100), None);
    delegate.shared.session.handle_control_frame(reply_frame(
        bind,
        MessageType::GatewayClientGatewayErrorResp(GatewayErrorResp::default()),
    ));
    let leave = pending_rollback(&mut requests).await;
    reply_from_town(
        &delegate.shared.session,
        leave,
        TownLeaveSceneResp::default().into(),
    );
    assert_failed_entry(task, -1).await;
    assert_eq!(
        delegate.shared.domain.town.town_instance_for_session(42),
        None
    );
    assert_eq!(delegate.shared.domain.party.party_for_player(100), None);
    assert_no_more_requests(&mut requests);
}
