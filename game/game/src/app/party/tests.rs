use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use backend_framework::codec::{BackendFrame, encode_frame, try_extract_frame};
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::delegate::BackendDelegate;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::{SERVICE_ID_BATTLE, SERVICE_ID_GAME, SERVICE_ID_TOWN};
use backend_framework::session::BackendSession;
use backend_framework::session_delegate::SessionDelegate;
use backend_framework::wire::{BACKEND_CMD_BUSINESS, BACKEND_CMD_CONTROL};
use bytes::BytesMut;
use protocol::battle_internal::{
    BattleCancelResp, BattleCreateResp, BattleRemovePartyMemberResp, BattleResultReq,
};
use protocol::gateway_internal::{BindServiceResp, ForwardToServerReq, UnbindServiceResp};
use protocol::message_map::{MessageType, decode_message, encode_message};
use protocol::town_internal::{
    TownEnterSceneResp, TownLeaveSceneResp, TownSameScenePlayersResp, TownScenePlayersResp,
};
use protocol::types::{CharacterInfo, PartyDepartureIntent as Intent, SceneInfo, TownMovement};
use sqlx::postgres::PgPoolOptions;

use super::*;
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonRecord, PartyPresence, PartySnapshot,
};
use crate::game_shared::GameShared;

mod entry_handler;
mod loadout;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    LostPreselection,
    InvalidPreselection,
    LostCreate,
    AbortedDuringCancel,
    OfflineDuringUnbind,
    ReplacedDuringCreate,
    ReboundDuringBind,
    RejectedCreate,
    UnexpectedCreate,
    WrongCreateMetadata,
    FailedMemberBind,
    PartialTownLeave,
    OfflineDuringCreate,
    OfflineDuringCancel,
    OfflineAfterPreselection,
    RestartAfterPreselection,
    KnownDeadPreselection,
    RestartDuringCancel,
    ZeroReturnId,
    ExhaustedReturnId,
    None,
}

impl Fault {
    fn recovery_during_entry(self) -> bool {
        matches!(
            self,
            Self::OfflineDuringCreate
                | Self::OfflineDuringCancel
                | Self::RestartDuringCancel
                | Self::AbortedDuringCancel
                | Self::OfflineDuringUnbind
        )
    }
}

pub(super) fn reply(
    session: &BackendSession,
    serial: i32,
    message: MessageType,
    source: Option<(u32, i32)>,
) {
    assert!(serial < 0);
    let (id, payload) = encode_message(&message).unwrap();
    let (serial, id, payload) = if let Some((service, instance)) = source {
        let forward: MessageType = ForwardToServerReq {
            target_service_id: SERVICE_ID_GAME,
            target_instance_id: 1,
            source_service_id: service,
            source_instance_id: instance as u32,
            payload: encode_frame(BACKEND_CMD_BUSINESS, id as u16, -serial, 0, &payload)
                .unwrap()
                .to_vec(),
        }
        .into();
        let (id, payload) = encode_message(&forward).unwrap();
        (0, id, payload)
    } else {
        (-serial, id, payload)
    };
    session.handle_control_frame(BackendFrame {
        cmd: BACKEND_CMD_CONTROL,
        msg_id: id as u16,
        serial,
        session_id: 0,
        payload: payload.into(),
    });
}

// Exercise the production orchestration after configuration validation/ID allocation,
// using real backend frames and RPC correlation without a PostgreSQL dependency.
async fn entry_with_fault(fault: Fault, count: usize) {
    let shared = GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let (identity, owner) = ConnectionIdentity::issue_owned(7);
    let delegate = PlayerSessionDelegate::new(7, shared.clone(), identity);
    delegate.bind_fixture_identity(owner);
    let delegate = Arc::new(delegate);
    *delegate.account_id.lock().unwrap() = Some(100);
    let scene = SceneInfo {
        map_id: 1001,
        ..Default::default()
    };
    let members: Vec<_> = (0..count)
        .map(|slot| {
            let player_id = 100 + slot as i64;
            let session_id = 7 + slot as u32;
            shared
                .account
                .account_sessions
                .lock()
                .unwrap()
                .insert(player_id, session_id);
            shared.domain.town.bind_town_session(session_id, 3);
            shared.account.seed_selection_for_test(
                player_id,
                session_id,
                crate::account::SelectedCharacter::for_test(CharacterInfo {
                    current_weapon_id: Some(if slot == 0 { 3001 } else { 0 }),
                    level: 10,
                    name: format!("Member{slot}"),
                    class_id: [1, 2, 4, 1][slot],
                    profession_id: [1, 2, 4, 1][slot],
                    active_pet_id: Some(0),
                    skill_slots: shared
                        .tables
                        .default_hotbar_full(crate::tables::ProfessionId([1, 2, 4, 1][slot]))
                        .unwrap(),
                    character_id: player_id + 1000,
                    ..Default::default()
                }),
            );
            PartyDungeonMemberReturn {
                player_id,
                session_id,
                town_instance_id: 3,
                enter_id: match (fault, slot) {
                    (Fault::ZeroReturnId, 1) => 0,
                    (Fault::ZeroReturnId, 2) | (Fault::ExhaustedReturnId, _) => u64::MAX,
                    _ => 2,
                },
                return_enter_id: 0,
                standing_return: None,
                scene: scene.clone(),
                movement: TownMovement::default(),
            }
        })
        .collect();
    let mut town_present: HashSet<u32> = members.iter().map(|member| member.session_id).collect();
    let mut town_latest: HashMap<u32, u64> = members
        .iter()
        .map(|member| (member.session_id, 2))
        .collect();
    let mut town_accepted: HashMap<u32, u64> = members
        .iter()
        .map(|member| (member.session_id, 2))
        .collect();
    let presence = PartyPresence {
        participants: members
            .iter()
            .map(|member| (member.player_id, member.session_id))
            .collect(),
        town_instance_id: 3,
    };
    let captain = party_member(
        100,
        &shared.account.character_for_session(7).unwrap().character,
    );
    let mut party = shared
        .create_party("Recovery".into(), captain.clone(), &presence)
        .unwrap();
    for member in &members[1..] {
        let invite = shared
            .invite_to_party(
                captain.clone(),
                member.player_id,
                &party,
                &presence,
                Instant::now(),
            )
            .unwrap();
        party = shared
            .respond_party_invitation(
                member.session_id,
                invite,
                invite.invitation_id,
                true,
                party_member(
                    member.player_id,
                    &shared
                        .account
                        .character_for_session(member.session_id)
                        .unwrap()
                        .character,
                ),
                &party,
                Some(&presence),
                Instant::now(),
            )
            .unwrap()
            .unwrap();
    }
    let reservation = shared.reserve_party_dungeon(&party, &presence).unwrap();
    let reservation_id = reservation.reservation_id.unwrap();
    assert!(reservation.in_dungeon());
    assert!(!reservation.to_info().in_dungeon);
    assert!(!reservation.summary().in_dungeon);
    let invalid_return_id = matches!(fault, Fault::ZeroReturnId | Fault::ExhaustedReturnId);
    let preselection_error = match fault {
        Fault::LostPreselection | Fault::InvalidPreselection => {
            Some("battle destination selection failed")
        }
        Fault::OfflineAfterPreselection
        | Fault::RestartAfterPreselection
        | Fault::KnownDeadPreselection => Some("battle destination changed during selection"),
        _ => None,
    };
    let failed_preselection = preselection_error.is_some();
    if invalid_return_id || failed_preselection {
        GameShared::before_next_party_release(move |shared, id| {
            assert_eq!(id, reservation_id);
            assert_eq!(
                shared.account.account_gate.try_acquire(100).is_some(),
                failed_preselection
            );
            for session in 7..7 + count as u32 {
                assert!(shared.account.try_begin_transition(&[session]).is_none());
            }
            assert!(shared.domain.party.party_dungeon(71).is_none());
            assert!(!shared.domain.party.party_recovery_pending(71));
        });
    }
    if fault == Fault::KnownDeadPreselection {
        use backend_framework::delegate::BackendDelegate;
        shared.on_server_offline(SERVICE_ID_BATTLE, 4);
    }
    let party_id = party.party_id;
    let specs: Vec<_> = members
        .iter()
        .enumerate()
        .map(|(slot, member)| {
            let character = shared
                .account
                .character_for_session(member.session_id)
                .unwrap();
            crate::app::battle_spec::battle_player_spec(
                &shared.tables,
                member.session_id,
                member.player_id,
                &character,
                slot as i32,
                2,
            )
            .unwrap()
        })
        .collect();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let running = delegate.clone();
    let saved_members = members.clone();
    let mut task = tokio::spawn(async move {
        let mut permit = Some(running.shared.account.account_gate.acquire(100).await);
        let sessions: Vec<_> = saved_members
            .iter()
            .map(|member| member.session_id)
            .collect();
        let _guard = running
            .shared
            .account
            .try_begin_transition(&sessions)
            .unwrap();
        let response = running
            .start_party_dungeon(
                PartyEnterDungeonReq {
                    mainline_departure: None,
                    copy_id: 17,
                    room_id: 20017,
                },
                reservation,
                saved_members,
                specs,
                71,
                902,
                Duration::from_millis(40),
                &mut permit,
            )
            .await;
        if response.code == 0 {
            assert!(
                permit.is_some(),
                "start publication must hold the account permit"
            );
        }
        if invalid_return_id || failed_preselection {
            assert_eq!(permit.is_some(), invalid_return_id);
        }
        if fault == Fault::OfflineDuringCreate {
            // Recovery cannot take the guards until entry returns with the intent intact.
            let party = &running.shared.domain.party;
            assert!(party.party_recovery_pending(71));
            assert_eq!(party.party_dungeon(71).unwrap().party_dungeon_id, 902);
            assert_eq!(
                party.inspect_party(party_id).unwrap().reservation_id,
                Some(reservation_id)
            );
        }
        drop(_guard);
        drop(permit);
        if fault.recovery_during_entry() {
            while running.shared.domain.party.party_dungeon(71).is_some()
                || running.shared.domain.party.party_recovery_pending(71)
            {
                tokio::task::yield_now().await;
            }
        }
        response
    });
    let mut creates = 0;
    let mut cancels = 0;
    let mut aborted_run = None;
    let mut preselects = 0;
    let mut unbinds = HashMap::new();
    let mut release_notifications = HashSet::new();
    let mut town_leaves = HashSet::new();
    let mut restored = HashSet::new();
    let mut town_binds = HashSet::new();
    let mut starts = HashSet::new();
    let mut occupied = HashSet::new();
    let mut returns = HashSet::new();
    let replacement = crate::domain::battle::ActivePlayerBattle {
        duel_seat: None,
        battle_id: 88,
        battle_instance_id: 9,
        room_id: 30088,
        character_id: 1101,
        class_ids: vec![2],
    };
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.unwrap(),
                result = &mut task => break result.unwrap(),
            };
            let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
                .unwrap()
                .unwrap();
            let mut message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
            let mut serial = frame.serial;
            let mut source = None;
            if let MessageType::GatewayInternalForwardToServerReq(forward) = message {
                source = Some((forward.target_service_id, forward.target_instance_id));
                let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                    .unwrap()
                    .unwrap();
                serial = inner.serial;
                message = decode_message(inner.msg_id as u32, &inner.payload).unwrap();
            }
            if serial < 0 {
                if town_binds.len() != count {
                    assert!(
                        shared
                            .domain
                            .party
                            .inspect_party(party_id)
                            .unwrap()
                            .in_dungeon(),
                        "reservation released during {fault:?}"
                    );
                }
                assert!(shared.account.try_begin_transition(&[7]).is_none());
                if count > 1 {
                    assert!(shared.account.try_begin_transition(&[8]).is_none());
                }
            }
            let response: MessageType = match message {
                MessageType::GatewayInternalBindServiceReq(req)
                    if req.service_id == SERVICE_ID_BATTLE =>
                {
                    assert!(shared.account.account_gate.try_acquire(100).is_none());
                    if req.target_instance_id == -1 {
                        preselects += 1;
                        assert_eq!(req.session_id, 7);
                        if fault == Fault::LostPreselection {
                            continue;
                        }
                    } else {
                        assert_eq!(req.target_instance_id, 4);
                        assert!((8..7 + count as u32).contains(&req.session_id));
                        if fault == Fault::ReboundDuringBind {
                            assert_eq!(req.session_id, 8);
                            shared.domain.battle.bind_battle_session(8, 88, 9);
                        }
                    }
                    BindServiceResp {
                        session_id: if fault == Fault::InvalidPreselection {
                            999
                        } else {
                            req.session_id
                        },
                        service_id: SERVICE_ID_BATTLE,
                        instance_id: 4,
                        code: if matches!(
                            fault,
                            Fault::FailedMemberBind | Fault::OfflineDuringUnbind
                        ) && req.session_id == 8
                        {
                            503
                        } else {
                            0
                        },
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::BattleInternalBattleCreateReq(req) => {
                    assert!(shared.account.account_gate.try_acquire(100).is_none());
                    assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                    assert_eq!(preselects, 1);
                    creates += 1;
                    assert_eq!(creates, 1, "Create must never be retried");
                    assert_eq!(req.battle_id, 71);
                    assert_eq!(req.players.len(), count);
                    for (slot, p) in req.players.iter().enumerate() {
                        assert_eq!(p.current_weapon_id, Some(if slot == 0 { 3001 } else { 0 }));
                        assert_eq!(
                            p.appearance.as_ref().unwrap().current_weapon_id,
                            p.current_weapon_id
                        );
                    }
                    assert_eq!(req.copy_id, 17);
                    assert_eq!(req.party_dungeon_id, 902);
                    assert!(shared.domain.party.party_dungeon(71).is_some());
                    if fault == Fault::OfflineDuringCreate {
                        use backend_framework::delegate::BackendDelegate;
                        shared.on_server_offline(SERVICE_ID_BATTLE, 4);
                        assert!(shared.domain.party.party_recovery_pending(71));
                    }
                    if fault == Fault::ReplacedDuringCreate {
                        shared.bind_account(11, 101).await;
                        shared.domain.battle.bind_battle_session(11, 88, 9);
                        shared
                            .domain
                            .battle
                            .bind_player_battle(101, replacement.clone());
                    }
                    if matches!(fault, Fault::LostCreate | Fault::AbortedDuringCancel) {
                        continue;
                    }
                    if matches!(
                        fault,
                        Fault::UnexpectedCreate
                            | Fault::OfflineDuringCancel
                            | Fault::RestartDuringCancel
                    ) {
                        BattleCancelResp { code: 0 }.into()
                    } else {
                        BattleCreateResp {
                            code: if fault == Fault::RejectedCreate { 1 } else { 0 },
                            message: String::new(),
                            battle_id: 71,
                            battle_instance_id: if fault == Fault::WrongCreateMetadata {
                                5
                            } else {
                                4
                            },
                        }
                        .into()
                    }
                }
                MessageType::BattleInternalBattleCancelReq(req) => {
                    assert!(shared.account.account_gate.try_acquire(100).is_some());
                    assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                    assert_eq!(req.battle_id, 71);
                    assert!(shared.domain.party.party_dungeon(71).is_some());
                    assert!(starts.is_empty());
                    cancels += 1;
                    if fault == Fault::AbortedDuringCancel {
                        assert_eq!(cancels, 1);
                        let record = shared.domain.party.party_dungeon(71).unwrap();
                        let mut aborted = party_result_for(&record);
                        aborted_run = Some(record);
                        aborted.reason = 4;
                        aborted.pve_result = protocol::battle_internal::PveResult::Aborted as i32;
                        for player in &mut aborted.players {
                            player.win = false;
                        }
                        shared
                            .on_server_push(
                                ServerSource::new(SERVICE_ID_BATTLE, 4),
                                MessageType::BattleInternalBattleResultReq(aborted),
                            )
                            .await
                            .unwrap();
                        assert!(shared.domain.party.party_recovery_pending(71));
                        // No Cancel ACK. Recovery must take over the captain's preselection.
                        continue;
                    }
                    if fault == Fault::ReplacedDuringCreate {
                        assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
                        assert_eq!(
                            shared.domain.battle.active_battle_for_player(101).as_ref(),
                            Some(&replacement)
                        );
                        assert!(!shared.domain.battle.session_in_battle(7));
                        assert!(!shared.domain.battle.session_in_battle(8));
                        assert!(shared.domain.battle.session_battle_matches(11, 88, 9));
                    }
                    if fault == Fault::ReboundDuringBind {
                        assert!(shared.domain.battle.session_battle_matches(8, 88, 9));
                    }
                    if matches!(
                        fault,
                        Fault::OfflineDuringCancel | Fault::RestartDuringCancel
                    ) {
                        use backend_framework::delegate::BackendDelegate;
                        shared.on_server_offline(SERVICE_ID_BATTLE, 4);
                        assert!(shared.domain.party.party_recovery_pending(71));
                        if fault == Fault::RestartDuringCancel {
                            shared.on_server_online(SERVICE_ID_BATTLE, 4);
                        }
                        // The pending Cancel RPC gets no reply from the lost instance.
                        continue;
                    }
                    BattleCancelResp {
                        code: if cancels == 1 { 2 } else { 1 },
                    }
                    .into()
                }
                MessageType::GatewayInternalUnbindServiceReq(req)
                    if req.service_id == SERVICE_ID_BATTLE =>
                {
                    assert!(shared.account.account_gate.try_acquire(100).is_some());
                    if failed_preselection {
                        assert_eq!(req.session_id, 7);
                        assert!(release_notifications.is_empty());
                        let current = shared.domain.party.inspect_party(party_id).unwrap();
                        assert_eq!(current.reservation_id, Some(reservation_id));
                    }
                    if creates > 0
                        && !matches!(
                            fault,
                            Fault::OfflineDuringCreate
                                | Fault::OfflineDuringCancel
                                | Fault::RestartDuringCancel
                                | Fault::AbortedDuringCancel
                        )
                    {
                        assert!(cancels >= 2);
                    }
                    if fault == Fault::OfflineDuringUnbind && unbinds.is_empty() {
                        assert_eq!(req.session_id, 7);
                        assert!(shared.domain.battle.session_battle_matches(7, 71, 4));
                        assert_eq!(
                            shared
                                .domain
                                .battle
                                .active_battle_for_player(101)
                                .unwrap()
                                .battle_id,
                            71
                        );
                        shared.on_server_offline(SERVICE_ID_BATTLE, 4);
                        assert!(shared.domain.party.party_recovery_pending(71));
                    }
                    if matches!(
                        fault,
                        Fault::ReplacedDuringCreate | Fault::ReboundDuringBind
                    ) {
                        assert_eq!(req.session_id, 7, "must not unbind a new battle");
                    }
                    let attempts = unbinds.entry(req.session_id).or_insert(0);
                    *attempts += 1;
                    // A successful reply for the wrong session is not an ACK for this bind.
                    UnbindServiceResp {
                        session_id: if *attempts == 2 { 999 } else { req.session_id },
                        service_id: SERVICE_ID_BATTLE,
                        code: if *attempts == 1 { 503 } else { 0 },
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::TownInternalTownLeaveSceneReq(req) => {
                    assert!(shared.account.account_gate.try_acquire(100).is_none());
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert!(
                        shared.domain.party.party_dungeon(71).is_some(),
                        "save return state before leaving"
                    );
                    town_leaves.insert(req.session_id);
                    let failed = fault == Fault::PartialTownLeave && req.session_id == 8;
                    if !failed {
                        town_present.remove(&req.session_id);
                    }
                    TownLeaveSceneResp {
                        code: if failed { 503 } else { 0 },
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::GatewayInternalUnbindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_TOWN);
                    UnbindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_TOWN,
                        code: 0,
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::TownInternalTownScenePlayersReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    TownScenePlayersResp {
                        code: 0,
                        scene: town_present
                            .contains(&req.session_id)
                            .then(|| scene.clone()),
                        player_ids: vec![req.player_id],
                        enter_ids: vec![*town_latest.get(&req.session_id).unwrap()],
                        accepted_enter_ids: vec![if town_present.contains(&req.session_id) {
                            *town_accepted.get(&req.session_id).unwrap()
                        } else {
                            0
                        }],
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::TownInternalTownEnterSceneReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    let expected_unbind_count = if matches!(
                        fault,
                        Fault::OfflineDuringCreate
                            | Fault::OfflineDuringCancel
                            | Fault::RestartDuringCancel
                    ) {
                        1
                    } else {
                        count
                    };
                    assert_eq!(unbinds.len(), expected_unbind_count);
                    if expected_unbind_count == 1
                        && matches!(
                            fault,
                            Fault::OfflineDuringCreate
                                | Fault::OfflineDuringCancel
                                | Fault::RestartDuringCancel
                        )
                    {
                        assert!(unbinds.contains_key(&7));
                    }
                    assert!(unbinds.values().all(|attempts| *attempts >= 3));
                    let latest = town_latest.entry(req.session_id).or_insert(0);
                    assert!(req.enter_id > *latest, "Town rejects replayed entry IDs");
                    *latest = req.enter_id;
                    town_accepted.insert(req.session_id, req.enter_id);
                    town_present.insert(req.session_id);
                    assert!(restored.insert(req.session_id));
                    TownEnterSceneResp {
                        code: 0,
                        town_instance_id: 3,
                        scene: Some(scene.clone()),
                        enter_id: req.enter_id,
                        ..Default::default()
                    }
                    .into()
                }
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!(req.service_id, SERVICE_ID_TOWN);
                    assert_eq!(req.target_instance_id, 3);
                    town_binds.insert(req.session_id);
                    BindServiceResp {
                        session_id: req.session_id,
                        service_id: SERVICE_ID_TOWN,
                        instance_id: 3,
                        code: 0,
                        message: String::new(),
                    }
                    .into()
                }
                MessageType::GamePartyDungeonStartPush(push) => {
                    assert_eq!(
                        occupied.len(),
                        count,
                        "all 1421 pushes precede the first 1423"
                    );
                    assert!(occupied.contains(&frame.session_id));
                    assert_eq!(fault, Fault::None);
                    assert_eq!(town_leaves.len(), count);
                    assert_eq!(
                        (
                            push.battle_id,
                            push.room_id,
                            push.copy_id,
                            push.party_dungeon_id
                        ),
                        (71, 20017, 17, 902)
                    );
                    assert_eq!(push.class_ids, [1, 2, 4, 1][..count]);
                    assert!(starts.insert(frame.session_id));
                    continue;
                }
                MessageType::GamePartyDungeonReturnPush(push) => {
                    assert_eq!(town_binds.len(), count);
                    assert_eq!(
                        push.enter_id,
                        *town_accepted.get(&frame.session_id).unwrap()
                    );
                    assert!(returns.insert(frame.session_id));
                    continue;
                }
                MessageType::GamePartyStatePush(push) => {
                    if push.in_dungeon {
                        assert_eq!(fault, Fault::None);
                        assert!(starts.is_empty());
                        assert_eq!(push.party_id, party.party_id);
                        assert_eq!(push.members.len(), count);
                        assert_eq!(push.leader_player_id, party.leader_player_id);
                        assert_eq!(push.revision, party.revision + 2);
                        assert!(occupied.insert(frame.session_id));
                    }
                    if invalid_return_id || failed_preselection {
                        assert!(!push.in_dungeon);
                        assert_eq!(push.revision, party.revision + 2);
                        assert!(release_notifications.insert(frame.session_id));
                        if failed_preselection {
                            assert_eq!(unbinds.get(&7), Some(&3));
                        }
                    }
                    if !push.in_dungeon
                        && (fault == Fault::PartialTownLeave || fault.recovery_during_entry())
                    {
                        assert_eq!(town_binds.len(), count, "unlocked before full restoration");
                    }
                    continue;
                }
                MessageType::GameBattleServerOfflinePush(_) => continue,
                MessageType::GameAccountKickedPush(_)
                | MessageType::GatewayInternalKickSessionReq(_)
                    if fault == Fault::ReplacedDuringCreate =>
                {
                    continue;
                }
                _ => panic!("unexpected transport request in {fault:?}"),
            };
            let selected = matches!(&response, MessageType::GatewayInternalBindServiceResp(resp)
                if resp.service_id == SERVICE_ID_BATTLE && resp.session_id == 7);
            reply(&shared.session, serial, response, source);
            if selected
                && matches!(
                    fault,
                    Fault::OfflineAfterPreselection | Fault::RestartAfterPreselection
                )
            {
                use backend_framework::delegate::BackendDelegate;
                // The real RPC reply is resolved, but this current-thread driver
                // does not yield until after offline: entry has not enrolled yet.
                assert!(shared.domain.party.party_dungeon(71).is_none());
                shared.on_server_offline(SERVICE_ID_BATTLE, 4);
                if fault == Fault::RestartAfterPreselection {
                    shared.on_server_online(SERVICE_ID_BATTLE, 4);
                }
                assert!(!shared.domain.party.party_recovery_pending(71));
            }
        }
    })
    .await
    .expect("party entry/recovery must finish after confirmed cleanup");
    if invalid_return_id || failed_preselection {
        let sessions: Vec<_> = members.iter().map(|member| member.session_id).collect();
        assert_eq!(
            release_notifications,
            sessions.iter().copied().collect::<HashSet<_>>()
        );
        assert_eq!(cancels, 0);
        assert!(town_leaves.is_empty());
        assert!(returns.is_empty());
        assert!(shared.account.try_begin_transition(&sessions).is_some());
        assert!(receiver.try_recv().is_err());
    }
    if invalid_return_id {
        if fault == Fault::ExhaustedReturnId {
            assert_eq!(result.code, 409);
            assert_eq!(result.message, "town entry id exhausted");
        } else {
            assert_eq!(result.code, 400);
            assert_eq!(result.message, "invalid town entry id");
        }
        assert!(unbinds.is_empty());
        assert_eq!(preselects, 0);
        assert_eq!(creates, 0);
        assert!(starts.is_empty());
        assert!(
            !shared
                .domain
                .party
                .inspect_party(party_id)
                .unwrap()
                .in_dungeon()
        );
        return;
    }
    assert_eq!(preselects, 1);
    if let Some(message) = preselection_error {
        assert_eq!(result.code, 503);
        assert_eq!(result.message, message);
        assert_eq!(creates, 0);
        assert_eq!(unbinds, HashMap::from([(7, 3)]));
    }
    if matches!(
        fault,
        Fault::OfflineDuringCancel | Fault::RestartDuringCancel | Fault::AbortedDuringCancel
    ) {
        assert_eq!(cancels, 1, "recovery must supersede cancellation retry");
    }
    if matches!(
        fault,
        Fault::OfflineAfterPreselection
            | Fault::RestartAfterPreselection
            | Fault::KnownDeadPreselection
    ) {
        assert_eq!(creates, 0, "stale preselection must never create a room");
        assert_eq!(cancels, 0, "no room was created on the original process");
        assert!(town_leaves.is_empty());
    }
    assert!(
        shared
            .account
            .try_begin_transition(
                &members
                    .iter()
                    .map(|member| member.session_id)
                    .collect::<Vec<_>>()
            )
            .is_some()
    );
    let retained = shared.domain.party.inspect_party(party_id).unwrap();
    assert_eq!(retained.members.len(), count);
    if fault == Fault::None {
        assert_eq!(result.code, 0);
        assert_eq!(starts.len(), count);
        assert_eq!(starts, occupied);
        assert!(retained.dungeon_started);
        assert!(retained.in_dungeon());
    } else {
        assert_ne!(result.code, 0);
        assert!(starts.is_empty());
        assert!(!retained.in_dungeon());
        assert!(shared.domain.party.party_dungeon(71).is_none());
        assert_eq!(
            unbinds.len(),
            if matches!(
                fault,
                Fault::FailedMemberBind | Fault::OfflineDuringUnbind | Fault::PartialTownLeave
            ) {
                count
            } else {
                1
            }
        );
        if fault == Fault::AbortedDuringCancel {
            assert_eq!(unbinds.get(&7), Some(&3));
            assert!(town_leaves.is_empty());
            // A delayed retry can also resume after the recovery task itself is gone.
            let record = aborted_run.unwrap();
            assert!(!shared.domain.party.party_recovery_pending(71));
            tokio::time::timeout(
                Duration::from_secs(1),
                delegate.rollback_party_dungeon(
                    &record,
                    &record.members,
                    false,
                    Duration::from_millis(40),
                    &mut None,
                ),
            )
            .await
            .expect("finished recovery must stop a delayed rollback");
            assert!(receiver.try_recv().is_err());
        }
        if matches!(
            fault,
            Fault::ReplacedDuringCreate | Fault::ReboundDuringBind
        ) {
            assert_eq!(result.code, 409);
            assert!(cancels >= 2);
            assert!(town_leaves.is_empty());
        }
        for member in &members {
            if member.session_id == 8 && fault == Fault::ReplacedDuringCreate {
                assert_eq!(shared.account.session_for_player(101), Some(11));
                assert_eq!(
                    shared.domain.battle.active_battle_for_player(101).as_ref(),
                    Some(&replacement)
                );
                assert!(shared.domain.battle.session_battle_matches(11, 88, 9));
                assert!(!shared.domain.battle.session_in_battle(8));
                assert!(!shared.domain.town.session_in_town(8));
                continue;
            }
            if member.session_id == 8 && fault == Fault::ReboundDuringBind {
                assert!(shared.domain.battle.session_battle_matches(8, 88, 9));
            } else {
                assert!(!shared.domain.battle.session_in_battle(member.session_id));
            }
            assert!(
                shared
                    .domain
                    .battle
                    .active_battle_for_player(member.player_id)
                    .is_none()
            );
            assert_eq!(
                shared
                    .domain
                    .town
                    .town_instance_for_session(member.session_id),
                Some(3)
            );
        }
        if fault == Fault::PartialTownLeave || fault.recovery_during_entry() {
            assert_eq!(restored.len(), count);
            assert_eq!(returns.len(), count);
        }
    }
}

#[tokio::test]
async fn lost_create_aborted_during_cancel_recovers_preselection_without_retrying_cancel() {
    entry_with_fault(Fault::AbortedDuringCancel, 1).await;
}

#[tokio::test]
async fn failed_member_bind_offline_during_unbind_clears_every_original_player() {
    entry_with_fault(Fault::OfflineDuringUnbind, 2).await;
}

#[tokio::test]
async fn replacement_before_create_ack_prevents_even_partial_player_registration() {
    entry_with_fault(Fault::ReplacedDuringCreate, 2).await;
}

#[tokio::test]
async fn late_member_bind_ack_and_rollback_preserve_a_newer_route() {
    entry_with_fault(Fault::ReboundDuringBind, 2).await;
}

#[tokio::test]
async fn party_battle_bind_accepts_zero_and_rejects_overflow_or_wrong_target() {
    let (shared, _, _) = join_fixture();
    let delegate = join_delegate(&shared, 100, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let max = i32::MAX as u32;
    for (target, instance_id, expected) in [
        (-1, 0, Ok(0)),
        (0, 0, Ok(0)),
        (0, 4, Err(())),
        (4, 0, Err(())),
        (-1, max, Ok(max)),
        (-1, max + 1, Err(())),
    ] {
        let bind = delegate.bind_party_battle(7, target, Duration::from_secs(1));
        tokio::pin!(bind);
        let data = tokio::select! {
            data = receiver.recv() => data.expect("bind request"),
            _ = &mut bind => panic!("bind finished before the gateway reply"),
        };
        let (_, message, serial, source) = transport_message(&data);
        let MessageType::GatewayInternalBindServiceReq(req) = message else {
            panic!("expected a gateway bind request");
        };
        assert_eq!(req.target_instance_id, target);
        reply(
            &shared.session,
            serial,
            BindServiceResp {
                session_id: 7,
                service_id: SERVICE_ID_BATTLE,
                instance_id,
                ..Default::default()
            }
            .into(),
            source,
        );
        assert_eq!(bind.await, expected);
    }
}

#[tokio::test]
async fn rejected_create_releases_captain_permit_but_keeps_transitions_during_rollback() {
    entry_with_fault(Fault::RejectedCreate, 2).await;
}

#[tokio::test]
async fn lost_create_cancels_fixed_destination_and_retries_cleanup() {
    entry_with_fault(Fault::LostCreate, 2).await;
}

#[tokio::test]
async fn failed_member_bind_cancels_and_unbinds_every_attempt() {
    entry_with_fault(Fault::FailedMemberBind, 2).await;
}

#[tokio::test]
async fn partial_town_leave_restores_all_before_unlocking() {
    entry_with_fault(Fault::PartialTownLeave, 2).await;
}

#[tokio::test]
async fn offline_during_create_hands_entry_guards_to_return_task() {
    entry_with_fault(Fault::OfflineDuringCreate, 2).await;
}

#[tokio::test]
async fn offline_during_cancel_hands_entry_guards_to_return_task() {
    entry_with_fault(Fault::OfflineDuringCancel, 2).await;
}

#[tokio::test]
async fn concrete_preselection_then_offline_cannot_escape_enrollment() {
    entry_with_fault(Fault::OfflineAfterPreselection, 2).await;
    entry_with_fault(Fault::RestartAfterPreselection, 2).await;
    entry_with_fault(Fault::KnownDeadPreselection, 2).await;
}

#[tokio::test]
async fn restarted_instance_never_receives_old_room_cancel_retry() {
    entry_with_fault(Fault::RestartDuringCancel, 2).await;
}

#[tokio::test]
async fn zero_return_id_precedes_later_overflow_before_preselection() {
    entry_with_fault(Fault::ZeroReturnId, 3).await;
}

#[tokio::test]
async fn exhausted_return_id_rejects_entry_before_gateway_mutation() {
    entry_with_fault(Fault::ExhaustedReturnId, 2).await;
}

#[tokio::test]
async fn preselection_uncertainty_cleans_captain_without_creating() {
    entry_with_fault(Fault::LostPreselection, 2).await;
    entry_with_fault(Fault::InvalidPreselection, 2).await;
}

#[tokio::test]
async fn invalid_create_replies_cancel_original_destination() {
    entry_with_fault(Fault::UnexpectedCreate, 2).await;
    entry_with_fault(Fault::WrongCreateMetadata, 2).await;
}

#[tokio::test]
async fn one_to_four_members_start_only_after_all_leave() {
    for count in 1..=4 {
        entry_with_fault(Fault::None, count).await;
    }
}

fn join_fixture() -> (Arc<GameShared>, PartySnapshot, PartyPresence) {
    let shared = GameShared::new(
        PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap(),
        Arc::new(crate::tables::tests::sample_tables()),
        BackendSession::new(SERVICE_ID_GAME, 1),
    );
    let participants = vec![(100, 7), (200, 8), (300, 9), (400, 10)];
    for (player_id, session_id) in &participants {
        shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(*player_id, *session_id);
        shared.domain.town.bind_town_session(*session_id, 3);
        shared.account.seed_selection_for_test(
            *player_id,
            *session_id,
            crate::account::SelectedCharacter::for_test(CharacterInfo {
                current_weapon_id: Some(0),
                name: format!("Member{player_id}"),
                class_id: 1,
                profession_id: 1,
                active_pet_id: Some(0),
                skill_slots: shared
                    .tables
                    .default_hotbar_full(crate::tables::ProfessionId(1))
                    .unwrap(),
                level: 10,
                character_id: player_id + 1000,
                ..Default::default()
            }),
        );
    }
    let presence = PartyPresence {
        participants,
        town_instance_id: 3,
    };
    let captain = party_member(
        100,
        &shared.account.character_for_session(7).unwrap().character,
    );
    let party = shared
        .create_party("Handoff".into(), captain.clone(), &presence)
        .unwrap();
    let invite = shared
        .invite_to_party(captain, 200, &party, &presence, Instant::now())
        .unwrap();
    let party = shared
        .respond_party_invitation(
            8,
            invite,
            invite.invitation_id,
            true,
            party_member(
                200,
                &shared.account.character_for_session(8).unwrap().character,
            ),
            &party,
            Some(&presence),
            Instant::now(),
        )
        .unwrap()
        .unwrap();
    (shared, party, presence)
}

fn join_delegate(
    shared: &Arc<GameShared>,
    player_id: i64,
    session_id: u32,
) -> Arc<PlayerSessionDelegate> {
    let (identity, owner) = ConnectionIdentity::issue_owned(session_id);
    let delegate = PlayerSessionDelegate::new(session_id, shared.clone(), identity);
    delegate.bind_fixture_identity(owner);
    let delegate = Arc::new(delegate);
    *delegate.account_id.lock().unwrap() = Some(player_id);
    delegate
}

async fn reconnect_same_character(
    shared: &Arc<GameShared>,
    player_id: i64,
    old_session: u32,
    new_session: u32,
) -> Arc<PlayerSessionDelegate> {
    let old = join_delegate(shared, player_id, old_session);
    shared.on_session_offline(old_session);
    old.on_stop().await;
    let character_id = shared
        .domain
        .party
        .party_member_character_id(player_id)
        .unwrap();
    shared.bind_account(new_session, player_id).await;
    let character = CharacterInfo {
        current_weapon_id: Some(0),
        name: format!("Member{player_id}"),
        class_id: 1,
        profession_id: 1,
        active_pet_id: Some(0),
        skill_slots: shared
            .tables
            .default_hotbar_full(crate::tables::ProfessionId(1))
            .unwrap(),
        level: 10,
        character_id,
        ..Default::default()
    };
    shared.account.seed_selection_for_test(
        player_id,
        new_session,
        crate::account::SelectedCharacter::for_test(character),
    );
    shared
        .confirm_party_member_session(player_id, new_session, character_id)
        .unwrap();
    join_delegate(shared, player_id, new_session)
}

fn enter_scene_request(enter_id: u64) -> EnterSceneReq {
    EnterSceneReq {
        enter_id,
        map_id: 1001,
        ..Default::default()
    }
}

#[tokio::test]
async fn framework_offline_then_session_stop_keeps_party_slot_and_reconnects_original_captain_never()
 {
    let (shared, initial, _) = join_fixture();
    let delegate = join_delegate(&shared, 100, 7);
    shared.on_session_offline(7);
    delegate.on_stop().await;
    let offline = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(offline.party_id, initial.party_id);
    assert_eq!(offline.leader_player_id, 200);
    assert_eq!(
        offline
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
    assert_eq!(offline.members[0].character_id, 1100);
    assert_eq!(offline.members[0].profession_id, 1);
    assert!(!offline.members[0].online);

    let character_id = shared.domain.party.party_member_character_id(100).unwrap();
    assert_eq!(character_id, 1100);
    shared.bind_account(11, 100).await;
    assert_eq!(
        shared.domain.party.party_member_character_id(100),
        Some(character_id)
    );
    assert!(
        shared
            .domain
            .party
            .party_has_offline_member(initial.party_id)
    );
    assert!(!shared.domain.party.party_for_player(100).unwrap().members[0].online);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    assert_eq!(
        shared.confirm_party_member_session(100, 11, character_id + 1),
        Err(crate::domain::party::PartyError::PartyChanged)
    );
    assert!(
        shared
            .domain
            .party
            .party_has_offline_member(initial.party_id)
    );
    assert!(!shared.domain.party.party_for_player(100).unwrap().members[0].online);
    shared
        .confirm_party_member_session(100, 11, character_id)
        .unwrap();
    let online = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(
        online.leader_player_id, 200,
        "reconnect must not reclaim captaincy"
    );
    assert!(online.members[0].online);
    assert!(
        !shared
            .domain
            .party
            .party_has_offline_member(initial.party_id)
    );
    let mut snapshots = 0;
    while let Ok(data) = receiver.try_recv() {
        let frame = try_extract_frame(&mut BytesMut::from(data.as_ref()))
            .unwrap()
            .unwrap();
        let MessageType::GamePartyStatePush(push) =
            decode_message(frame.msg_id as u32, &frame.payload).unwrap()
        else {
            panic!("expected post-selection authoritative party snapshot");
        };
        assert_eq!(push.revision, online.revision);
        assert_eq!(push.members[0].player_id, 100);
        assert_eq!(push.members[0].profession_id, 1);
        assert!(push.members[0].online);
        snapshots += 1;
    }
    assert_eq!(snapshots, 2);
}

#[tokio::test]
async fn retained_party_without_town_binding_enters_town_ordinarily() {
    let (shared, initial, _) = join_fixture();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let returning = reconnect_same_character(&shared, 100, 7, 11).await;
    assert_eq!(shared.domain.town.town_instance_for_session(11), None);
    assert_eq!(
        shared
            .domain
            .party
            .party_for_player(100)
            .unwrap()
            .leader_player_id,
        200
    );
    while receiver.try_recv().is_ok() {}

    let running = returning.clone();
    let mut task =
        tokio::spawn(async move { running.handle_enter_scene(enter_scene_request(11)).await });
    let mut enter_requests = 0;
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.expect("gateway frame"),
                result = &mut task => break result.expect("enter task"),
            };
            let (_, message, serial, source) = transport_message(&data);
            match message {
                MessageType::TownInternalTownScenePlayersReq(_) => {
                    panic!("retained party without Town binding must not query old presence");
                }
                MessageType::TownInternalTownEnterSceneReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, -1)));
                    assert_eq!((req.enter_id, req.session_id, req.player_id), (11, 11, 100));
                    enter_requests += 1;
                    reply(
                        &shared.session,
                        serial,
                        TownEnterSceneResp {
                            code: 0,
                            town_instance_id: 3,
                            scene: Some(SceneInfo {
                                map_id: 1001,
                                ..Default::default()
                            }),
                            enter_id: req.enter_id,
                            ..Default::default()
                        }
                        .into(),
                        Some((SERVICE_ID_TOWN, 3)),
                    );
                }
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!(req.session_id, 11);
                    assert_eq!(req.service_id, SERVICE_ID_TOWN);
                    assert_eq!(req.target_instance_id, 3);
                    reply(
                        &shared.session,
                        serial,
                        BindServiceResp {
                            session_id: 11,
                            service_id: SERVICE_ID_TOWN,
                            instance_id: 3,
                            code: 0,
                            message: String::new(),
                        }
                        .into(),
                        None,
                    );
                }
                MessageType::GamePartyStatePush(_) => {}
                _ => panic!("unexpected enter transport message"),
            }
        }
    })
    .await
    .expect("ordinary Town entry completes");
    assert_eq!(result.code, 0);
    assert_eq!(enter_requests, 1);
    assert_eq!(shared.domain.town.town_instance_for_session(11), Some(3));
    let party = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(party.party_id, initial.party_id);
    assert_eq!(party.leader_player_id, 200);
    assert!(party.members[0].online);
    assert_eq!(
        party
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
}

#[tokio::test]
async fn retained_party_with_town_binding_still_queries_presence_before_enter() {
    let (shared, party, _) = join_fixture();
    let delegate = join_delegate(&shared, 100, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let running = delegate.clone();
    let mut task =
        tokio::spawn(async move { running.handle_enter_scene(enter_scene_request(11)).await });
    let mut saw_presence = false;
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.expect("gateway frame"),
                result = &mut task => break result.expect("enter task"),
            };
            let (_, message, serial, source) = transport_message(&data);
            match message {
                MessageType::TownInternalTownScenePlayersReq(req) => {
                    assert!(!saw_presence);
                    saw_presence = true;
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert_eq!((req.session_id, req.player_id), (7, 100));
                    reply(
                        &shared.session,
                        serial,
                        TownScenePlayersResp {
                            code: 0,
                            player_ids: vec![100],
                            players: vec![protocol::types::TownPlayerInfo {
                                player_id: 100,
                                ..Default::default()
                            }],
                            scene: Some(SceneInfo {
                                map_id: 1001,
                                ..Default::default()
                            }),
                            enter_ids: vec![1],
                            accepted_enter_ids: vec![1],
                            ..Default::default()
                        }
                        .into(),
                        Some((SERVICE_ID_TOWN, 3)),
                    );
                }
                MessageType::TownInternalTownEnterSceneReq(req) => {
                    assert!(saw_presence, "presence query must precede enter when bound");
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    reply(
                        &shared.session,
                        serial,
                        TownEnterSceneResp {
                            code: 0,
                            town_instance_id: 3,
                            scene: Some(SceneInfo {
                                map_id: 1001,
                                ..Default::default()
                            }),
                            enter_id: req.enter_id,
                            ..Default::default()
                        }
                        .into(),
                        Some((SERVICE_ID_TOWN, 3)),
                    );
                }
                MessageType::GatewayInternalBindServiceReq(req) => {
                    assert_eq!((req.session_id, req.target_instance_id), (7, 3));
                    reply(
                        &shared.session,
                        serial,
                        BindServiceResp {
                            session_id: 7,
                            service_id: SERVICE_ID_TOWN,
                            instance_id: 3,
                            code: 0,
                            message: String::new(),
                        }
                        .into(),
                        None,
                    );
                }
                MessageType::GamePartyStatePush(_) => {}
                _ => panic!("unexpected bound-enter transport message"),
            }
        }
    })
    .await
    .expect("bound party Town entry completes");
    assert!(saw_presence);
    assert_eq!(result.code, 0);
    assert_eq!(
        shared.domain.party.party_for_player(100).unwrap().party_id,
        party.party_id
    );
}

fn transport_message(data: &[u8]) -> (BackendFrame, MessageType, i32, Option<(u32, i32)>) {
    let frame = try_extract_frame(&mut BytesMut::from(data))
        .unwrap()
        .unwrap();
    let message = decode_message(frame.msg_id as u32, &frame.payload).unwrap();
    let (message, serial, source) =
        if let MessageType::GatewayInternalForwardToServerReq(forward) = message {
            let inner = try_extract_frame(&mut BytesMut::from(forward.payload.as_slice()))
                .unwrap()
                .unwrap();
            (
                decode_message(inner.msg_id as u32, &inner.payload).unwrap(),
                inner.serial,
                Some((forward.target_service_id, forward.target_instance_id)),
            )
        } else {
            (message, frame.serial, None)
        };
    (frame, message, serial, source)
}

#[tokio::test]
async fn captain_transfer_during_town_await_rejects_stale_join_and_retry_notifies_successor() {
    let (shared, party, presence) = join_fixture();
    let requester = join_delegate(&shared, 300, 9);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let mut current_party = party.clone();
    for stale in [true, false] {
        let running = requester.clone();
        let party_id = party.party_id;
        let mut task =
            tokio::spawn(async move { running.handle_party_join(PartyJoinReq { party_id }).await });
        let mut queries = 0;
        let mut pushes = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let data = tokio::select! {
                    biased;
                    data = receiver.recv() => data.unwrap(),
                    result = &mut task => break result.unwrap(),
                };
                let (frame, message, serial, source) = transport_message(&data);
                match message {
                    MessageType::TownInternalTownSameScenePlayersReq(req) => {
                        assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                        assert_eq!(req.target_player_ids, vec![if stale { 100 } else { 200 }]);
                        queries += 1;
                        if stale && queries == 1 {
                            current_party = shared
                                .transfer_party_captain(7, &party, 100, 200, &presence)
                                .unwrap();
                        }
                        reply(
                            &shared.session,
                            serial,
                            TownSameScenePlayersResp {
                                code: 0,
                                same_scene_player_ids: req.target_player_ids,
                                ..Default::default()
                            }
                            .into(),
                            source,
                        );
                    }
                    MessageType::GamePartyJoinRequestPush(push) => {
                        assert!(!stale, "stale snapshot must not create or notify a request");
                        assert_eq!(frame.session_id, 8);
                        assert!(push.remaining_ms > 0 && push.remaining_ms <= 30_000);
                        pushes.push(push);
                    }
                    MessageType::GamePartyStatePush(_) => {}
                    _ => panic!("unexpected join transport message"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(queries, 2);
        if stale {
            assert_eq!(result.code, 409);
            assert!(pushes.is_empty());
            assert!(
                shared
                    .domain
                    .party
                    .party_join_request_for(party.party_id, 300, Instant::now())
                    .is_none()
            );
        } else {
            assert_eq!(result.code, 0);
            assert!(result.remaining_ms > 0 && result.remaining_ms <= 30_000);
            assert_eq!(pushes.len(), 1);
            assert_eq!(pushes[0].request_id, result.request_id);
            assert_eq!(current_party.leader_player_id, 200);
        }
    }
}

async fn handoff_replays_live_join_without_reviving_expired(automatic: bool) {
    let (shared, party, presence) = join_fixture();
    let captain = join_delegate(&shared, 100, 7);
    let successor = join_delegate(&shared, 200, 8);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let now = Instant::now();
    let expired = shared
        .request_party_join(
            &party,
            party_member(
                400,
                &shared.account.character_for_session(10).unwrap().character,
            ),
            &presence,
            now - Duration::from_secs(35),
        )
        .unwrap();
    let live = shared
        .request_party_join(
            &party,
            party_member(
                300,
                &shared.account.character_for_session(9).unwrap().character,
            ),
            &presence,
            now - Duration::from_secs(7),
        )
        .unwrap();
    while receiver.try_recv().is_ok() {}
    if automatic {
        shared.remove_party_member_for_session(7).unwrap();
    } else {
        shared
            .transfer_party_captain(7, &party, 100, 200, &presence)
            .unwrap();
    }
    let mut replays = Vec::new();
    while let Ok(data) = receiver.try_recv() {
        let (frame, message, _, _) = transport_message(&data);
        match message {
            MessageType::GamePartyJoinRequestPush(push) => {
                assert_eq!(frame.session_id, 8);
                assert_eq!(push.request_id, live.request_id);
                assert_ne!(push.request_id, expired.request_id);
                assert!(push.remaining_ms > 0 && push.remaining_ms <= 23_000);
                replays.push(push);
            }
            MessageType::GamePartyStatePush(_) => {}
            _ => panic!("unexpected handoff transport message"),
        }
    }
    assert_eq!(replays.len(), 1);
    let request = PartyJoinRespondReq {
        party_id: party.party_id,
        requester_player_id: 300,
        request_id: live.request_id,
        accept: 1,
    };
    assert_ne!(
        captain
            .handle_party_join_respond(request.clone())
            .await
            .code,
        0
    );
    let running = successor.clone();
    let replay = request.clone();
    let mut task = tokio::spawn(async move { running.handle_party_join_respond(request).await });
    let mut result_pushes = 0;
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.unwrap(),
                result = &mut task => break result.unwrap(),
            };
            let (frame, message, serial, source) = transport_message(&data);
            match message {
                MessageType::TownInternalTownSameScenePlayersReq(req) => {
                    assert_eq!(req.player_id, 200);
                    reply(
                        &shared.session,
                        serial,
                        TownSameScenePlayersResp {
                            code: 0,
                            same_scene_player_ids: req.target_player_ids,
                            ..Default::default()
                        }
                        .into(),
                        source,
                    );
                }
                MessageType::GamePartyActionResultPush(push) => {
                    assert_eq!(frame.session_id, 9);
                    assert_eq!(push.action_id, live.request_id);
                    assert_eq!(push.actor_player_id, 200);
                    assert!(push.accepted);
                    result_pushes += 1;
                }
                MessageType::GamePartyStatePush(_) => {}
                _ => panic!("unexpected approval transport message"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(result.code, 0);
    assert_eq!(result.request_id, live.request_id);
    assert_eq!(result_pushes, 1);
    assert_eq!(
        shared
            .domain
            .party
            .party_for_player(300)
            .unwrap()
            .leader_player_id,
        200
    );
    assert!(
        shared
            .domain
            .party
            .party_join_request_for(party.party_id, 400, Instant::now())
            .is_none()
    );
    assert_ne!(successor.handle_party_join_respond(replay).await.code, 0);
    assert_ne!(
        successor
            .handle_party_join_respond(PartyJoinRespondReq {
                party_id: party.party_id,
                requester_player_id: 400,
                request_id: expired.request_id,
                accept: 1,
            })
            .await
            .code,
        0
    );
    assert!(shared.domain.party.party_for_player(400).is_none());
    assert!(
        receiver.try_recv().is_err(),
        "expired or consumed responses must not emit action results"
    );
}

#[tokio::test]
async fn manual_captain_handoff_replays_original_join_id_with_remaining_ttl() {
    handoff_replays_live_join_without_reviving_expired(false).await;
}

#[tokio::test]
async fn captain_leave_replays_original_join_id_with_remaining_ttl() {
    handoff_replays_live_join_without_reviving_expired(true).await;
}

#[tokio::test]
async fn fresh_invite_response_and_push_have_positive_remaining_time_and_same_id() {
    let (shared, _, _) = join_fixture();
    let captain = join_delegate(&shared, 100, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let mut task = tokio::spawn(async move {
        captain
            .handle_party_invite(PartyInviteReq {
                target_player_id: 300,
            })
            .await
    });
    let mut pushed_id = None;
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.unwrap(),
                result = &mut task => break result.unwrap(),
            };
            let (frame, message, serial, source) = transport_message(&data);
            match message {
                MessageType::TownInternalTownSameScenePlayersReq(req) => reply(
                    &shared.session,
                    serial,
                    TownSameScenePlayersResp {
                        same_scene_player_ids: req.target_player_ids,
                        ..Default::default()
                    }
                    .into(),
                    source,
                ),
                MessageType::GamePartyInvitePush(push) => {
                    assert_eq!(frame.session_id, 9);
                    assert!(push.remaining_ms > 0 && push.remaining_ms <= 30_000);
                    assert!(pushed_id.replace(push.invitation_id).is_none());
                }
                _ => panic!("unexpected invitation transport message"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(result.code, 0);
    assert_eq!(Some(result.invitation_id), pushed_id);
    assert!(result.remaining_ms > 0 && result.remaining_ms <= 30_000);
}

#[derive(Clone, Copy)]
enum RemoveReply {
    LoseFirst,
    Duplicate,
    WrongSessionThenRetry,
    WrongIntentThenRetry,
    UnknownThenRetry,
}

#[derive(Clone, Copy)]
enum RecoveryTrigger {
    Result,
    BattleOffline,
    DuringLeave,
}

fn party_dungeon_return_member(player_id: i64, session_id: u32) -> PartyDungeonMemberReturn {
    PartyDungeonMemberReturn {
        player_id,
        session_id,
        town_instance_id: 3,
        enter_id: 2,
        return_enter_id: 3,
        standing_return: None,
        scene: SceneInfo {
            map_id: 1001,
            ..Default::default()
        },
        movement: TownMovement::default(),
    }
}

fn install_active_party_dungeon(shared: &GameShared, party: &PartySnapshot) -> PartyDungeonRecord {
    let members = vec![
        party_dungeon_return_member(100, 7),
        party_dungeon_return_member(200, 8),
    ];
    for member in &members {
        shared
            .domain
            .battle
            .bind_battle_session(member.session_id, 71, 4);
        shared.domain.battle.bind_player_battle(
            member.player_id,
            crate::domain::battle::ActivePlayerBattle {
                duel_seat: None,
                battle_id: 71,
                battle_instance_id: 4,
                room_id: 20017,
                character_id: member.player_id + 1000,
                class_ids: vec![1, 2],
            },
        );
        shared.domain.town.clear_town_session(member.session_id);
    }
    let reserved = shared.domain.party.inspect_party(party.party_id).unwrap();
    let record = PartyDungeonRecord {
        reservation_id: reserved.reservation_id.unwrap(),
        battle_id: 71,
        battle_instance_id: 4,
        copy_id: 17,
        room_id: 20017,
        party_dungeon_id: 902,
        members,
    };
    shared.domain.battle.register_battle(
        record.battle_id,
        crate::domain::battle::BattleRecord {
            battle_instance_id: record.battle_instance_id,
            player_ids: vec![100, 200],
        },
    );
    shared
        .domain
        .party
        .register_party_dungeon(record.clone())
        .unwrap();
    record
}

fn party_result_for(record: &PartyDungeonRecord) -> BattleResultReq {
    BattleResultReq {
        battle_id: record.battle_id,
        players: record
            .members
            .iter()
            .enumerate()
            .map(|(slot, member)| protocol::types::BattlePlayerResult {
                player_id: member.player_id,
                slot: slot as i32,
                camp: 1,
                win: true,
            })
            .collect(),
        mode: protocol::battle_internal::BattleMode::PartyDungeon as i32,
        copy_id: record.copy_id,
        party_dungeon_id: record.party_dungeon_id,
        pve_result: protocol::battle_internal::PveResult::Victory as i32,
        ..Default::default()
    }
}

fn leave_party(party: &PartySnapshot) -> PartyLeaveReq {
    PartyLeaveReq {
        intent: Intent::LeaveParty as i32,
        party_id: party.party_id,
        party_revision: party.revision,
        ..Default::default()
    }
}

fn leave_run(intent: Intent) -> PartyLeaveReq {
    PartyLeaveReq {
        intent: intent as i32,
        battle_id: 71,
        party_dungeon_id: 902,
        ..Default::default()
    }
}

fn assert_echo(req: &PartyLeaveReq, resp: &PartyLeaveResp) {
    assert_eq!(resp.intent, req.intent);
    assert_eq!(resp.party_id, req.party_id);
    assert_eq!(resp.party_revision, req.party_revision);
    assert_eq!(resp.battle_id, req.battle_id);
    assert_eq!(resp.party_dungeon_id, req.party_dungeon_id);
}

#[tokio::test]
async fn departure_requires_one_complete_current_identity_and_echoes_raw_fields() {
    let (shared, party, _) = join_fixture();
    let delegate = join_delegate(&shared, 100, 7);
    let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let ordinary = leave_party(&party);
    let dungeon = leave_run(Intent::WithdrawDungeon);
    for req in [
        PartyLeaveReq::default(),
        PartyLeaveReq {
            intent: -9,
            ..ordinary.clone()
        },
        PartyLeaveReq {
            intent: 0,
            ..dungeon.clone()
        },
        PartyLeaveReq {
            party_id: 0,
            ..ordinary.clone()
        },
        PartyLeaveReq {
            party_revision: 0,
            ..ordinary.clone()
        },
        PartyLeaveReq {
            battle_id: 71,
            ..ordinary.clone()
        },
        PartyLeaveReq {
            party_dungeon_id: 902,
            ..ordinary.clone()
        },
        PartyLeaveReq {
            battle_id: 0,
            ..dungeon.clone()
        },
        PartyLeaveReq {
            party_dungeon_id: 0,
            ..dungeon.clone()
        },
        PartyLeaveReq {
            party_id: party.party_id,
            ..dungeon.clone()
        },
        PartyLeaveReq {
            party_revision: party.revision,
            ..dungeon.clone()
        },
        PartyLeaveReq {
            party_id: party.party_id + 1,
            ..ordinary.clone()
        },
        PartyLeaveReq {
            party_revision: party.revision - 1,
            ..ordinary.clone()
        },
        dungeon.clone(),
        leave_run(Intent::ReturnAfterVictory),
    ] {
        let response = delegate.handle_party_leave(req.clone(), &mut None).await;
        assert_ne!(response.code, 0);
        assert_echo(&req, &response);
        assert_eq!(
            shared.domain.party.party_for_player(100).as_ref(),
            Some(&party)
        );
        assert!(rx.try_recv().is_err());
    }
    let response = delegate
        .handle_party_leave(ordinary.clone(), &mut None)
        .await;
    assert_eq!(response.code, 0);
    assert_echo(&ordinary, &response);
    assert!(shared.domain.party.party_for_player(100).is_none());
    assert_eq!(
        shared
            .domain
            .party
            .party_for_player(200)
            .unwrap()
            .leader_player_id,
        200
    );
}

#[tokio::test]
async fn live_seat_rejects_ordinary_or_stale_departure_and_does_not_convert_phase_errors() {
    let (shared, party, _) = join_fixture();
    let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
    install_active_party_dungeon(&shared, &party);
    let delegate = join_delegate(&shared, 100, 7);
    let (sender, mut rx) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    for req in [
        leave_party(&party),
        PartyLeaveReq {
            battle_id: 70,
            ..leave_run(Intent::WithdrawDungeon)
        },
        PartyLeaveReq {
            party_dungeon_id: 901,
            ..leave_run(Intent::ReturnAfterVictory)
        },
    ] {
        let response = delegate.handle_party_leave(req.clone(), &mut None).await;
        assert_eq!(response.code, 409);
        assert_echo(&req, &response);
        assert!(rx.try_recv().is_err());
    }
    for (intent, code) in [
        (Intent::WithdrawDungeon, 2),
        (Intent::ReturnAfterVictory, 4),
        (Intent::WithdrawDungeon, 5),
        (Intent::ReturnAfterVictory, 6),
        (Intent::WithdrawDungeon, 7),
        (Intent::ReturnAfterVictory, 8),
        (Intent::WithdrawDungeon, 8),
        (Intent::ReturnAfterVictory, 1),
        (Intent::WithdrawDungeon, 3),
    ] {
        let request = leave_run(intent);
        let running = delegate.clone();
        let task = tokio::spawn(async move {
            running
                .handle_party_leave(leave_run(intent), &mut None)
                .await
        });
        let data = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let (_, message, serial, source) = transport_message(&data);
        let MessageType::BattleInternalBattleRemovePartyMemberReq(req) = message else {
            panic!("expected 60007")
        };
        assert_eq!(req.intent, request.intent);
        reply(
            &shared.session,
            serial,
            BattleRemovePartyMemberResp {
                intent: req.intent,
                battle_id: req.battle_id,
                party_dungeon_id: req.party_dungeon_id,
                player_id: req.player_id,
                session_id: req.session_id,
                code,
            }
            .into(),
            source,
        );
        let response = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            response.code,
            match code {
                1 | 3 => 202,
                2 | 4 | 5 => 503,
                6..=8 => 409,
                _ => unreachable!(),
            }
        );
        assert_echo(&request, &response);
        assert_eq!(
            shared.domain.party.party_dungeon_member_status(71, 7),
            if code == 3 {
                crate::domain::party::PartyDungeonMemberStatus::Removing(Intent::WithdrawDungeon)
            } else {
                crate::domain::party::PartyDungeonMemberStatus::Active
            }
        );
        assert_eq!(
            shared.domain.party.party_for_player(100).as_ref(),
            Some(&party)
        );
        assert!(shared.domain.battle.session_battle_matches(7, 71, 4));
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn delayed_success_after_route_or_reservation_replacement_cannot_remove_membership() {
    for new_route in [false, true] {
        let (shared, party, _) = join_fixture();
        let original = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        let run = install_active_party_dungeon(&shared, &party);
        let delegate = join_delegate(&shared, 100, 7);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(tx);
        let task = tokio::spawn(async move {
            delegate
                .handle_party_leave(leave_run(Intent::WithdrawDungeon), &mut None)
                .await
        });
        let data = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let (_, message, serial, source) = transport_message(&data);
        let MessageType::BattleInternalBattleRemovePartyMemberReq(req) = message else {
            panic!("expected 60007")
        };
        let current = if new_route {
            shared.domain.battle.bind_battle_session(7, 88, 9);
            original
        } else {
            shared
                .release_party_reservation(run.reservation_id)
                .unwrap();
            shared.set_party_dungeon(party.party_id, 100, true).unwrap()
        };
        while rx.try_recv().is_ok() {}
        reply(
            &shared.session,
            serial,
            BattleRemovePartyMemberResp {
                code: 0,
                intent: req.intent,
                battle_id: req.battle_id,
                party_dungeon_id: req.party_dungeon_id,
                player_id: req.player_id,
                session_id: req.session_id,
            }
            .into(),
            source,
        );
        let response = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.code, 202);
        assert_echo(&leave_run(Intent::WithdrawDungeon), &response);
        assert!(rx.try_recv().is_err());
        assert_eq!(shared.domain.party.party_for_player(100), Some(current));
        let (id, instance) = if new_route { (88, 9) } else { (71, 4) };
        assert!(shared.domain.battle.session_battle_matches(7, id, instance));
    }
}

#[tokio::test]
async fn result_or_offline_without_matching_evidence_releases_guard_but_keeps_party() {
    for (intent, offline, evidence) in [
        (Intent::WithdrawDungeon, true, vec![]),
        (Intent::WithdrawDungeon, false, vec![]),
        (Intent::WithdrawDungeon, false, vec![200]),
        (Intent::ReturnAfterVictory, false, vec![100]),
    ] {
        let (shared, party, _) = join_fixture();
        let party = shared.set_party_dungeon(party.party_id, 100, true).unwrap();
        let record = install_active_party_dungeon(&shared, &party);
        let delegate = join_delegate(&shared, 100, 7);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        shared.session.set_gateway_tx(tx);
        let _blocker = shared.account.try_begin_transition(&[8]).unwrap();
        let task = tokio::spawn(async move {
            delegate
                .handle_party_leave_with_timeout(
                    leave_run(intent),
                    Duration::from_millis(40),
                    &mut None,
                )
                .await
        });
        let data = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            transport_message(&data).1,
            MessageType::BattleInternalBattleRemovePartyMemberReq(_)
        ));
        if offline {
            shared.on_server_offline(SERVICE_ID_BATTLE, 4);
        } else {
            let mut result = party_result_for(&record);
            result.withdrawn_player_ids = evidence;
            let source = ServerSource::new(SERVICE_ID_BATTLE, 4);
            shared.handle_battle_result(source, result.clone()).await;
            result.withdrawn_player_ids = vec![100];
            shared.handle_battle_result(source, result).await;
        }
        let response = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.code, 202);
        assert_echo(&leave_run(intent), &response);
        assert_eq!(shared.domain.party.party_for_player(100), Some(party));
        assert!(shared.account.try_begin_transition(&[7]).is_some());
        assert_eq!(shared.domain.party.party_recovery_count(), 1);
        shared.on_session_offline(7);
        shared.on_session_offline(8);
        drop(_blocker);
        tokio::time::timeout(Duration::from_secs(1), async {
            while shared.domain.party.party_recovery_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}

async fn leave_member_then_complete_original_run(
    reply_mode: RemoveReply,
    recovery_trigger: RecoveryTrigger,
) {
    exercise_personal_departure(reply_mode, recovery_trigger, Intent::WithdrawDungeon).await;
}

async fn exercise_personal_departure(
    reply_mode: RemoveReply,
    recovery_trigger: RecoveryTrigger,
    intent: Intent,
) {
    let victory_return = intent == Intent::ReturnAfterVictory;
    let (shared, party, _) = join_fixture();
    let reserved = shared
        .set_party_dungeon(party.party_id, party.leader_player_id, true)
        .unwrap();
    let record = install_active_party_dungeon(&shared, &party);
    let delegate = join_delegate(&shared, 100, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);

    // A rejected selection must leave both routes intact for personal removal below.
    shared.pool.close().await;
    let active = shared.domain.battle.active_battle_for_player(100).unwrap();
    let switched = delegate
        .handle_select_character(SelectCharacterReq { character_id: 1200 })
        .await;
    assert_eq!(switched.code, 409);
    let same = delegate
        .handle_select_character(SelectCharacterReq {
            character_id: active.character_id,
        })
        .await;
    assert_eq!(
        (same.code, same.message.as_str()),
        (405, "player is in battle")
    );
    assert!(same.rejoin.is_none());
    assert!(
        receiver.try_recv().is_err(),
        "selection sent a gateway frame"
    );
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(active)
    );
    assert!(shared.domain.battle.session_battle_matches(
        7,
        record.battle_id,
        record.battle_instance_id
    ));

    // Keep group recovery behind the remaining member while the leaver returns
    // and receives a replacement Battle route.
    let recovery_blocker = shared.account.try_begin_transition(&[8]).unwrap();

    let running = delegate.clone();
    let mut leave = tokio::spawn(async move {
        running
            .handle_party_leave_with_timeout(
                leave_run(intent),
                Duration::from_millis(40),
                &mut None,
            )
            .await
    });
    let mut remove_requests = 0;
    let mut battle_unbinds = Vec::new();
    let mut return_pushes = HashMap::<u32, usize>::new();
    let mut town_present = HashSet::new();
    let mut town_latest: HashMap<u32, u64> = [(7, 2), (8, 2)].into_iter().collect();
    let mut town_accepted = HashMap::<u32, u64>::new();

    let result = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.expect("gateway frame"),
                result = &mut leave => break result.expect("leave task"),
            };
            let (frame, message, serial, source) = transport_message(&data);
            match message {
                MessageType::BattleInternalBattleRemovePartyMemberReq(req) => {
                    assert!(shared.account.try_begin_transition(&[7]).is_none());
                    assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
                    assert_eq!(
                        (
                            req.battle_id,
                            req.party_dungeon_id,
                            req.player_id,
                            req.session_id
                        ),
                        (71, 902, 100, 7)
                    );
                    assert_eq!(req.intent, intent as i32);
                    remove_requests += 1;
                    if matches!(recovery_trigger, RecoveryTrigger::DuringLeave)
                        && remove_requests == 1
                    {
                        let mut result = party_result_for(&record);
                        if matches!(reply_mode, RemoveReply::LoseFirst) {
                            result.withdrawn_player_ids = vec![100];
                        }
                        shared
                            .on_server_push(
                                backend_framework::server_source::ServerSource::new(
                                    SERVICE_ID_BATTLE,
                                    4,
                                ),
                                MessageType::BattleInternalBattleResultReq(result),
                            )
                            .await
                            .unwrap();
                    }
                    if matches!(reply_mode, RemoveReply::LoseFirst) && remove_requests == 1 {
                        continue;
                    }
                    let response: MessageType = BattleRemovePartyMemberResp {
                        intent: if matches!(reply_mode, RemoveReply::WrongIntentThenRetry)
                            && remove_requests == 1
                        {
                            Intent::ReturnAfterVictory as i32
                        } else {
                            req.intent
                        },
                        code: if matches!(reply_mode, RemoveReply::UnknownThenRetry)
                            && remove_requests == 1
                        {
                            99
                        } else {
                            0
                        },
                        battle_id: req.battle_id,
                        party_dungeon_id: req.party_dungeon_id,
                        player_id: req.player_id,
                        session_id: if matches!(reply_mode, RemoveReply::WrongSessionThenRetry)
                            && remove_requests == 1
                        {
                            999
                        } else {
                            req.session_id
                        },
                    }
                    .into();
                    reply(&shared.session, serial, response.clone(), source);
                    if matches!(reply_mode, RemoveReply::Duplicate) {
                        reply(&shared.session, serial, response, source);
                    }
                }
                MessageType::GatewayInternalUnbindServiceReq(req)
                    if req.service_id == SERVICE_ID_BATTLE =>
                {
                    assert!(shared.account.try_begin_transition(&[7]).is_none());
                    assert_eq!(
                        req.session_id, 7,
                        "personal return must only unbind its owner"
                    );
                    assert!(shared.domain.battle.session_in_battle(7));
                    battle_unbinds.push(req.session_id);
                    reply(
                        &shared.session,
                        serial,
                        UnbindServiceResp {
                            session_id: req.session_id,
                            service_id: SERVICE_ID_BATTLE,
                            code: 0,
                            message: String::new(),
                        }
                        .into(),
                        None,
                    );
                }
                MessageType::TownInternalTownScenePlayersReq(req) => {
                    assert!(shared.account.try_begin_transition(&[7]).is_none());
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert_eq!(req.session_id, 7);
                    assert!(!shared.domain.battle.session_in_battle(7));
                    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
                    assert_eq!(
                        shared.domain.party.party_dungeon(71).unwrap().members.len(),
                        2
                    );
                    assert!(
                        shared
                            .domain
                            .party
                            .inspect_party(party.party_id)
                            .unwrap()
                            .in_dungeon()
                    );
                    let accepted = town_accepted.get(&req.session_id).copied().unwrap_or(0);
                    reply(
                        &shared.session,
                        serial,
                        protocol::town_internal::TownScenePlayersResp {
                            code: 0,
                            scene: town_present
                                .contains(&req.session_id)
                                .then(|| record.members[0].scene.clone()),
                            player_ids: vec![req.player_id],
                            enter_ids: vec![*town_latest.get(&req.session_id).unwrap()],
                            accepted_enter_ids: vec![accepted],
                            ..Default::default()
                        }
                        .into(),
                        Some((SERVICE_ID_TOWN, 3)),
                    );
                }
                MessageType::TownInternalTownEnterSceneReq(req) => {
                    assert!(shared.account.try_begin_transition(&[7]).is_none());
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert_eq!(req.session_id, 7);
                    let latest = town_latest.entry(req.session_id).or_insert(0);
                    assert!(req.enter_id > *latest);
                    *latest = req.enter_id;
                    town_accepted.insert(req.session_id, req.enter_id);
                    town_present.insert(req.session_id);
                    reply(
                        &shared.session,
                        serial,
                        protocol::town_internal::TownEnterSceneResp {
                            code: 0,
                            town_instance_id: 3,
                            scene: Some(record.members[0].scene.clone()),
                            enter_id: req.enter_id,
                            ..Default::default()
                        }
                        .into(),
                        Some((SERVICE_ID_TOWN, 3)),
                    );
                }
                MessageType::GatewayInternalBindServiceReq(req)
                    if req.service_id == SERVICE_ID_TOWN =>
                {
                    assert!(shared.account.try_begin_transition(&[7]).is_none());
                    assert_eq!(req.session_id, 7);
                    assert_eq!(req.target_instance_id, 3);
                    assert_eq!(battle_unbinds, vec![7]);
                    assert!(!shared.domain.battle.session_in_battle(7));
                    reply(
                        &shared.session,
                        serial,
                        BindServiceResp {
                            session_id: req.session_id,
                            service_id: SERVICE_ID_TOWN,
                            instance_id: 3,
                            code: 0,
                            message: String::new(),
                        }
                        .into(),
                        None,
                    );
                }
                MessageType::GamePartyDungeonReturnPush(push) => {
                    assert_eq!(frame.session_id, 7);
                    assert_eq!(
                        (push.battle_id, push.party_dungeon_id, push.copy_id),
                        (71, 902, 17)
                    );
                    assert_eq!(push.enter_id, 3);
                    assert_eq!(shared.domain.town.town_instance_for_session(7), Some(3));
                    assert_eq!(
                        shared.domain.party.party_dungeon_member_status(71, 7),
                        crate::domain::party::PartyDungeonMemberStatus::Returned
                    );
                    *return_pushes.entry(frame.session_id).or_default() += 1;
                }
                MessageType::GamePartyStatePush(_) => assert!(!victory_return),
                _ => panic!("unexpected leave transport message"),
            }
        }
    })
    .await
    .expect("personal return completes");
    assert_eq!(
        result.code, 0,
        "leave must not fail with a transition conflict"
    );
    assert_echo(&leave_run(intent), &result);
    let retries_expected = matches!(
        reply_mode,
        RemoveReply::LoseFirst
            | RemoveReply::WrongSessionThenRetry
            | RemoveReply::WrongIntentThenRetry
            | RemoveReply::UnknownThenRetry
    ) && !matches!(recovery_trigger, RecoveryTrigger::DuringLeave);
    assert_eq!(remove_requests, if retries_expected { 2 } else { 1 });
    assert_eq!(battle_unbinds, vec![7]);
    assert_eq!(return_pushes.get(&7), Some(&1));
    assert_eq!(
        shared.domain.party.party_dungeon_member_status(71, 7),
        crate::domain::party::PartyDungeonMemberStatus::Returned
    );
    if victory_return {
        assert_eq!(
            shared.domain.party.party_for_player(100),
            Some(reserved.clone())
        );
    } else {
        assert_eq!(shared.domain.party.party_for_player(100), None);
    }
    let remaining = shared.domain.party.inspect_party(party.party_id).unwrap();
    assert!(remaining.in_dungeon());
    assert_eq!(remaining.reservation_id, reserved.reservation_id);
    assert_eq!(
        remaining.leader_player_id,
        if victory_return { 100 } else { 200 }
    );
    assert_eq!(
        remaining
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        if victory_return {
            vec![100, 200]
        } else {
            vec![200]
        }
    );
    assert_eq!(
        shared.domain.party.party_dungeon(71).unwrap().members.len(),
        2
    );
    assert_eq!(
        shared
            .domain
            .party
            .party_dungeon(71)
            .unwrap()
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    assert!(shared.domain.battle.session_in_battle(8));

    // The departed member can immediately be bound to another run. The old
    // frozen result roster must still validate, but its recovery cannot unbind
    // or clear the replacement route/index or send another return push.
    shared.domain.battle.bind_battle_session(7, 88, 9);
    shared.domain.battle.register_battle(
        88,
        crate::domain::battle::BattleRecord {
            battle_instance_id: 9,
            player_ids: vec![100],
        },
    );
    shared.domain.battle.bind_player_battle(
        100,
        crate::domain::battle::ActivePlayerBattle {
            duel_seat: None,
            battle_id: 88,
            battle_instance_id: 9,
            room_id: 30088,
            character_id: 1100,
            class_ids: vec![1],
        },
    );
    match recovery_trigger {
        RecoveryTrigger::Result => {
            shared
                .on_server_push(
                    backend_framework::server_source::ServerSource::new(SERVICE_ID_BATTLE, 4),
                    MessageType::BattleInternalBattleResultReq(party_result_for(&record)),
                )
                .await
                .unwrap();
        }
        RecoveryTrigger::BattleOffline => {
            shared
                .on_server_push(
                    backend_framework::server_source::ServerSource::new(SERVICE_ID_BATTLE, 4),
                    MessageType::BattleInternalBattleResultReq(party_result_for(&record)),
                )
                .await
                .unwrap();
            shared.on_server_offline(SERVICE_ID_BATTLE, 4);
        }
        RecoveryTrigger::DuringLeave => {}
    }
    assert!(shared.domain.party.party_recovery_pending(71));
    assert!(shared.domain.party.party_dungeon(71).is_some());
    drop(recovery_blocker);

    let mut recovery_unbinds = Vec::new();
    let mut recovered = HashSet::new();
    let mut recovery_done = tokio::spawn({
        let shared = shared.clone();
        async move {
            while shared.domain.party.party_dungeon(71).is_some() {
                tokio::task::yield_now().await;
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.expect("recovery gateway frame"),
                result = &mut recovery_done => { result.expect("recovery wait"); break; },
            };
            let (frame, message, serial, source) = transport_message(&data);
            match message {
                MessageType::GatewayInternalUnbindServiceReq(req)
                    if req.service_id == SERVICE_ID_BATTLE =>
                {
                    assert_eq!(
                        req.session_id, 8,
                        "old recovery must skip the departed session"
                    );
                    recovery_unbinds.push(req.session_id);
                    reply(
                        &shared.session,
                        serial,
                        UnbindServiceResp {
                            session_id: req.session_id,
                            service_id: SERVICE_ID_BATTLE,
                            code: 0,
                            message: String::new(),
                        }
                        .into(),
                        None,
                    );
                }
                MessageType::TownInternalTownScenePlayersReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert_eq!(
                        req.session_id, 8,
                        "departed session must not be queried again"
                    );
                    assert!(!shared.domain.battle.session_in_battle(8));
                    assert_eq!(
                        shared.domain.battle.active_battle_for_player(200).map(|battle| battle.battle_id),
                        Some(71),
                        "the remaining member stays indexed in the frozen run until their return completes"
                    );
                    reply(
                        &shared.session,
                        serial,
                        protocol::town_internal::TownScenePlayersResp {
                            code: 0,
                            scene: town_present
                                .contains(&req.session_id)
                                .then(|| record.members[1].scene.clone()),
                            player_ids: vec![req.player_id],
                            enter_ids: vec![*town_latest.get(&req.session_id).unwrap()],
                            accepted_enter_ids: vec![
                                town_accepted.get(&req.session_id).copied().unwrap_or(0),
                            ],
                            ..Default::default()
                        }
                        .into(),
                        Some((SERVICE_ID_TOWN, 3)),
                    );
                }
                MessageType::TownInternalTownEnterSceneReq(req) => {
                    assert_eq!(source, Some((SERVICE_ID_TOWN, 3)));
                    assert_eq!(req.session_id, 8);
                    let latest = town_latest.entry(req.session_id).or_insert(0);
                    assert!(req.enter_id > *latest);
                    *latest = req.enter_id;
                    town_accepted.insert(req.session_id, req.enter_id);
                    town_present.insert(req.session_id);
                    reply(
                        &shared.session,
                        serial,
                        protocol::town_internal::TownEnterSceneResp {
                            code: 0,
                            town_instance_id: 3,
                            scene: Some(record.members[1].scene.clone()),
                            enter_id: req.enter_id,
                            ..Default::default()
                        }
                        .into(),
                        Some((SERVICE_ID_TOWN, 3)),
                    );
                }
                MessageType::GatewayInternalBindServiceReq(req)
                    if req.service_id == SERVICE_ID_TOWN =>
                {
                    assert_eq!(req.session_id, 8);
                    reply(
                        &shared.session,
                        serial,
                        BindServiceResp {
                            session_id: req.session_id,
                            service_id: SERVICE_ID_TOWN,
                            instance_id: 3,
                            code: 0,
                            message: String::new(),
                        }
                        .into(),
                        None,
                    );
                }
                MessageType::GamePartyDungeonReturnPush(_) => {
                    *return_pushes.entry(frame.session_id).or_default() += 1;
                    recovered.insert(frame.session_id);
                }
                MessageType::GamePartyStatePush(_)
                | MessageType::GameBattleServerOfflinePush(_) => {}
                _ => panic!("unexpected group recovery message"),
            }
        }
    })
    .await
    .expect("group recovery completes");

    assert_eq!(recovery_unbinds, vec![8]);
    assert_eq!(recovered, HashSet::from([8]));
    assert_eq!(return_pushes.get(&7), Some(&1));
    assert_eq!(return_pushes.get(&8), Some(&1));
    assert!(shared.domain.battle.session_in_battle(7));
    assert_eq!(shared.domain.battle.active_battle_for_player(200), None);
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(crate::domain::battle::ActivePlayerBattle {
            duel_seat: None,
            battle_id: 88,
            battle_instance_id: 9,
            room_id: 30088,
            character_id: 1100,
            class_ids: vec![1],
        })
    );
    assert!(shared.domain.battle.session_in_battle(7));
    assert!(
        !shared
            .domain
            .party
            .inspect_party(party.party_id)
            .unwrap()
            .in_dungeon()
    );
    assert_eq!(
        shared
            .domain
            .party
            .inspect_party(party.party_id)
            .unwrap()
            .members
            .len(),
        if victory_return { 2 } else { 1 }
    );
    assert!(shared.domain.party.party_dungeon(71).is_none());
}

#[tokio::test]
async fn replacement_login_during_pending_party_removal_keeps_the_new_session_and_party() {
    use crate::domain::party::PartyDungeonMemberStatus;
    use crate::player::VerifiedLogin;

    let (shared, party, _) = join_fixture();
    shared
        .set_party_dungeon(party.party_id, party.leader_player_id, true)
        .unwrap();
    let record = install_active_party_dungeon(&shared, &party);
    let original = join_delegate(&shared, 100, 7);
    let character = original.selected_character().unwrap();
    let (identity, owner) = ConnectionIdentity::issue_owned(11);
    let replacement = PlayerSessionDelegate::new(11, shared.clone(), identity);
    replacement.bind_fixture_identity(owner);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);

    tokio::time::timeout(Duration::from_secs(3), async {
        let leave = original.on_client_request(MessageType::GamePartyLeaveReq(leave_run(
            Intent::WithdrawDungeon,
        )));
        tokio::pin!(leave);
        let data = tokio::select! {
            data = receiver.recv() => data.expect("member removal request"),
            _ = &mut leave => panic!("leave finished before the Battle reply"),
        };
        let (_, message, serial, source) = transport_message(&data);
        let MessageType::BattleInternalBattleRemovePartyMemberReq(req) = message else {
            panic!("expected 60007");
        };
        assert_eq!(source, Some((SERVICE_ID_BATTLE, 4)));
        assert_eq!(
            (
                req.battle_id,
                req.party_dungeon_id,
                req.player_id,
                req.session_id
            ),
            (71, 902, 100, 7)
        );
        assert!(shared.account.try_begin_transition(&[7]).is_none());
        assert_eq!(
            shared.domain.party.party_dungeon_member_status(71, 7),
            PartyDungeonMemberStatus::Removing(Intent::WithdrawDungeon)
        );

        // Keep 60008 withheld until the real login commit has replaced the original session.
        let login = replacement
            .complete_authenticated_login(
                VerifiedLogin {
                    player_id: 100,
                    nickname: character.character.name.clone(),
                    attempt: replacement.shared.account.login_orders.begin("captain"),
                },
                4,
            )
            .await;
        assert_eq!(login.code, 0);
        assert_eq!(shared.account.session_for_player(100), Some(11));
        shared
            .account
            .seed_selection_for_test(100, 11, (*character).clone());
        let retained = shared
            .confirm_party_member_session(100, 11, character.character.character_id)
            .unwrap()
            .unwrap();
        assert_eq!(retained.leader_player_id, 100);
        shared.domain.town.bind_town_session(11, 3);
        while receiver.try_recv().is_ok() {}
        reply(
            &shared.session,
            serial,
            BattleRemovePartyMemberResp {
                intent: req.intent,
                code: 0,
                battle_id: req.battle_id,
                party_dungeon_id: req.party_dungeon_id,
                player_id: req.player_id,
                session_id: req.session_id,
            }
            .into(),
            source,
        );
        let MessageType::GamePartyLeaveResp(resp) = leave.await.unwrap() else {
            panic!("expected a party leave response");
        };
        assert_eq!(resp.code, 401);
        assert_echo(&leave_run(Intent::WithdrawDungeon), &resp);
        assert!(
            receiver.try_recv().is_err(),
            "late reply triggered party or route changes"
        );
        assert!(original.selected_character().is_none());
        assert!(shared.account.try_begin_transition(&[7]).is_some());
        assert_eq!(
            shared.domain.party.party_dungeon_member_status(71, 7),
            PartyDungeonMemberStatus::Active
        );
        assert_eq!(shared.account.session_for_player(100), Some(11));
        assert_eq!(shared.account.character_for_session(11), Some(character));
        assert_eq!(shared.domain.town.town_instance_for_session(11), Some(3));
        assert_eq!(shared.domain.party.party_for_player(100), Some(retained));
        assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
        assert!(shared.domain.battle.session_battle_matches(8, 71, 4));
        assert_eq!(
            frozen_roster_ids(&shared.domain.party.party_dungeon(71).unwrap()),
            frozen_roster_ids(&record)
        );
    })
    .await
    .expect("replacement login and late leave reply must finish before the removal RPC timeout");
}

#[tokio::test]
async fn party_leave_personally_returns_one_member_and_old_result_skips_replacement_battle() {
    leave_member_then_complete_original_run(RemoveReply::LoseFirst, RecoveryTrigger::Result).await;
    leave_member_then_complete_original_run(RemoveReply::Duplicate, RecoveryTrigger::BattleOffline)
        .await;
    leave_member_then_complete_original_run(
        RemoveReply::WrongSessionThenRetry,
        RecoveryTrigger::Result,
    )
    .await;
    leave_member_then_complete_original_run(RemoveReply::Duplicate, RecoveryTrigger::DuringLeave)
        .await;
    leave_member_then_complete_original_run(RemoveReply::LoseFirst, RecoveryTrigger::DuringLeave)
        .await;
    leave_member_then_complete_original_run(
        RemoveReply::WrongIntentThenRetry,
        RecoveryTrigger::Result,
    )
    .await;
    leave_member_then_complete_original_run(RemoveReply::UnknownThenRetry, RecoveryTrigger::Result)
        .await;
}

#[tokio::test]
async fn victory_return_keeps_captain_and_reservation_until_group_recovery() {
    for trigger in [
        RecoveryTrigger::Result,
        RecoveryTrigger::DuringLeave,
        RecoveryTrigger::BattleOffline,
    ] {
        exercise_personal_departure(RemoveReply::Duplicate, trigger, Intent::ReturnAfterVictory)
            .await;
    }
}

fn frozen_roster_ids(record: &PartyDungeonRecord) -> Vec<(i64, u32)> {
    record
        .members
        .iter()
        .map(|member| (member.player_id, member.session_id))
        .collect()
}

#[tokio::test]
async fn active_party_dungeon_never_sends_a_duel_rejoin_or_gateway_bind() {
    let (shared, party, _) = join_fixture();
    shared
        .set_party_dungeon(party.party_id, party.leader_player_id, true)
        .unwrap();
    let record = install_active_party_dungeon(&shared, &party);
    let delegate = join_delegate(&shared, 100, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let active = shared.domain.battle.active_battle_for_player(100).unwrap();
    let outcome = tokio::select! {
        result = delegate.rejoin_active_battle(100, active.clone()) => result,
        _ = receiver.recv() => panic!("party dungeon rejoin sent a gateway frame"),
    };
    assert!(matches!(
        outcome,
        crate::domain::rejoin::RejoinOutcome::Unavailable
    ));
    assert!(receiver.try_recv().is_err());
    assert_eq!(
        shared.domain.battle.active_battle_for_player(100),
        Some(active)
    );
    assert!(shared.domain.battle.session_battle_matches(
        7,
        record.battle_id,
        record.battle_instance_id
    ));
}

#[tokio::test]
async fn abnormal_pve_disconnect_leave_is_ordinary_without_old_run_messages() {
    let (shared, party, _) = join_fixture();
    shared
        .set_party_dungeon(party.party_id, party.leader_player_id, true)
        .unwrap();
    let record = install_active_party_dungeon(&shared, &party);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let returning = reconnect_same_character(&shared, 100, 7, 11).await;
    let after_reconnect = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(after_reconnect.leader_player_id, 200);
    assert!(after_reconnect.members[0].online);
    assert!(after_reconnect.in_dungeon());
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);
    assert!(!shared.domain.battle.session_in_battle(11));
    shared.pool.close().await;
    assert_eq!(
        returning.validate_party_character_selection(100, 1100),
        Ok(())
    );
    let selection = returning
        .handle_select_character(SelectCharacterReq { character_id: 1100 })
        .await;
    assert_eq!(selection.code, -1, "selection should reach the closed pool");
    assert!(shared.domain.battle.session_in_battle(8));
    assert_eq!(
        frozen_roster_ids(&shared.domain.party.party_dungeon(71).unwrap()),
        vec![(100, 7), (200, 8)]
    );
    while receiver.try_recv().is_ok() {}

    for intent in [Intent::WithdrawDungeon, Intent::ReturnAfterVictory] {
        let req = leave_run(intent);
        let response = returning.handle_party_leave(req.clone(), &mut None).await;
        assert_eq!(response.code, 409);
        assert_echo(&req, &response);
        assert_eq!(
            shared.domain.party.party_for_player(100).as_ref(),
            Some(&after_reconnect)
        );
        assert!(receiver.try_recv().is_err());
    }
    let running = returning.clone();
    let mut leave = tokio::spawn(async move {
        running
            .handle_party_leave_with_timeout(
                leave_party(&after_reconnect),
                Duration::from_millis(40),
                &mut None,
            )
            .await
    });
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.expect("gateway frame"),
                result = &mut leave => break result.expect("leave task"),
            };
            let (_, message, _, _) = transport_message(&data);
            match message {
                MessageType::BattleInternalBattleRemovePartyMemberReq(_) => {
                    panic!("returning session without run ownership must not send 60007");
                }
                MessageType::GatewayInternalUnbindServiceReq(_) => {
                    panic!("ordinary leave must not unbind the old run");
                }
                MessageType::GamePartyDungeonReturnPush(_) => {
                    panic!("ordinary leave must not push a return for the old run");
                }
                MessageType::GamePartyStatePush(_) => {}
                _ => panic!("unexpected ordinary leave transport message"),
            }
        }
    })
    .await
    .expect("ordinary dungeon-party leave completes");
    assert_eq!(result.code, 0);
    assert_eq!(shared.domain.party.party_for_player(100), None);
    let remaining = shared.domain.party.inspect_party(party.party_id).unwrap();
    assert!(remaining.in_dungeon());
    assert_eq!(remaining.leader_player_id, 200);
    assert_eq!(
        remaining
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![200]
    );
    assert!(remaining.members[0].online);
    assert_eq!(
        frozen_roster_ids(&shared.domain.party.party_dungeon(71).unwrap()),
        frozen_roster_ids(&record)
    );
    assert!(shared.domain.battle.session_in_battle(8));
    assert_eq!(
        shared
            .domain
            .battle
            .active_battle_for_player(200)
            .map(|battle| battle.battle_id),
        Some(71)
    );
    assert!(!shared.domain.battle.session_in_battle(11));
    assert_eq!(shared.domain.battle.active_battle_for_player(100), None);

    shared.domain.battle.bind_battle_session(11, 88, 9);
    shared.domain.battle.bind_player_battle(
        100,
        crate::domain::battle::ActivePlayerBattle {
            duel_seat: None,
            battle_id: 88,
            battle_instance_id: 9,
            room_id: 30088,
            character_id: 1100,
            class_ids: vec![1],
        },
    );
    assert!(shared.domain.battle.session_in_battle(11));
    assert_eq!(
        shared
            .domain
            .battle
            .active_battle_for_player(100)
            .map(|battle| battle.battle_id),
        Some(88)
    );
    assert_eq!(
        frozen_roster_ids(&shared.domain.party.party_dungeon(71).unwrap()),
        vec![(100, 7), (200, 8)]
    );
}

#[tokio::test]
async fn inconsistent_live_battle_ownership_does_not_ordinary_leave_dungeon_party() {
    let (shared, party, _) = join_fixture();
    shared
        .set_party_dungeon(party.party_id, party.leader_player_id, true)
        .unwrap();
    let record = install_active_party_dungeon(&shared, &party);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    let returning = reconnect_same_character(&shared, 100, 7, 11).await;
    shared.domain.battle.bind_battle_session(11, 88, 9);
    shared.domain.battle.register_battle(
        88,
        crate::domain::battle::BattleRecord {
            battle_instance_id: 9,
            player_ids: vec![100],
        },
    );
    shared.domain.battle.bind_player_battle(
        100,
        crate::domain::battle::ActivePlayerBattle {
            duel_seat: None,
            battle_id: 88,
            battle_instance_id: 9,
            room_id: 30088,
            character_id: 1100,
            class_ids: vec![1],
        },
    );
    while receiver.try_recv().is_ok() {}

    let current = shared.domain.party.party_for_player(100).unwrap();
    let running = returning.clone();
    let mut leave = tokio::spawn(async move {
        running
            .handle_party_leave_with_timeout(
                leave_party(&current),
                Duration::from_millis(40),
                &mut None,
            )
            .await
    });
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.expect("gateway frame"),
                result = &mut leave => break result.expect("leave task"),
            };
            let (_, message, _, _) = transport_message(&data);
            match message {
                MessageType::BattleInternalBattleRemovePartyMemberReq(_) => {
                    panic!("inconsistent ownership must not send 60007 for the old run");
                }
                MessageType::GatewayInternalUnbindServiceReq(_) => {
                    panic!("inconsistent ownership must not unbind the new run");
                }
                MessageType::GamePartyDungeonReturnPush(_) => {
                    panic!("inconsistent ownership must not push a return for the old run");
                }
                MessageType::GamePartyStatePush(_) => {}
                _ => panic!("unexpected inconsistent leave transport message"),
            }
        }
    })
    .await
    .expect("inconsistent leave returns");
    assert_eq!(result.code, 409);
    let current = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(current.party_id, party.party_id);
    assert!(current.in_dungeon());
    assert_eq!(current.leader_player_id, 200);
    assert_eq!(
        current
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
    assert_eq!(
        frozen_roster_ids(&shared.domain.party.party_dungeon(71).unwrap()),
        frozen_roster_ids(&record)
    );
    assert!(shared.domain.battle.session_in_battle(11));
    assert_eq!(
        shared
            .domain
            .battle
            .active_battle_for_player(100)
            .map(|battle| battle.battle_id),
        Some(88)
    );
    assert!(shared.domain.battle.session_in_battle(8));
}

#[tokio::test]
async fn enrolled_session_mismatched_route_does_not_exact_run_old_dungeon() {
    let (shared, party, _) = join_fixture();
    shared
        .set_party_dungeon(party.party_id, party.leader_player_id, true)
        .unwrap();
    let record = install_active_party_dungeon(&shared, &party);
    let delegate = join_delegate(&shared, 100, 7);
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    shared.session.set_gateway_tx(sender);
    // Original enrolled sid stays live; player_battles/record still name 71/4,
    // but the session route is rebound to another battle. ExactRun must not
    // fire 60007 at the frozen dungeon from this mismatched route.
    shared.domain.battle.bind_battle_session(7, 88, 9);
    assert_eq!(
        shared
            .domain
            .battle
            .active_battle_for_player(100)
            .map(|battle| (battle.battle_id, battle.battle_instance_id)),
        Some((71, 4))
    );
    assert!(shared.domain.battle.session_battle_matches(7, 88, 9));
    assert!(!shared.domain.battle.session_battle_matches(7, 71, 4));
    assert!(shared.domain.battle.session_battle_matches(8, 71, 4));
    assert_eq!(
        frozen_roster_ids(&shared.domain.party.party_dungeon(71).unwrap()),
        vec![(100, 7), (200, 8)]
    );
    while receiver.try_recv().is_ok() {}

    let running = delegate.clone();
    let mut leave = tokio::spawn(async move {
        running
            .handle_party_leave_with_timeout(
                leave_run(Intent::WithdrawDungeon),
                Duration::from_millis(40),
                &mut None,
            )
            .await
    });
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = tokio::select! {
                biased;
                data = receiver.recv() => data.expect("gateway frame"),
                result = &mut leave => break result.expect("leave task"),
            };
            let (_, message, serial, source) = transport_message(&data);
            match message {
                MessageType::BattleInternalBattleRemovePartyMemberReq(req) => {
                    // Baseline without route identity would ExactRun and send
                    // 60007 to instance 4. Reply so a timeout is not the sole fail.
                    reply(
                        &shared.session,
                        serial,
                        BattleRemovePartyMemberResp {
                            intent: req.intent,
                            code: 0,
                            battle_id: req.battle_id,
                            party_dungeon_id: req.party_dungeon_id,
                            player_id: req.player_id,
                            session_id: req.session_id,
                        }
                        .into(),
                        source,
                    );
                    panic!("mismatched session route must not send 60007 for the old run");
                }
                MessageType::GatewayInternalUnbindServiceReq(_) => {
                    panic!("mismatched session route must not unbind the live 88 route");
                }
                MessageType::GamePartyDungeonReturnPush(_) => {
                    panic!("mismatched session route must not push a return for the old run");
                }
                MessageType::GamePartyStatePush(_) => {}
                _ => panic!("unexpected mismatched-route leave transport message"),
            }
        }
    })
    .await
    .expect("mismatched-route leave returns");
    assert_eq!(result.code, 409);
    assert_eq!(result.message, "party dungeon changed during leave");
    let current = shared.domain.party.party_for_player(100).unwrap();
    assert_eq!(current.party_id, party.party_id);
    assert!(current.in_dungeon());
    assert_eq!(current.leader_player_id, 100);
    assert_eq!(
        current
            .members
            .iter()
            .map(|member| member.player_id)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );
    assert_eq!(
        frozen_roster_ids(&shared.domain.party.party_dungeon(71).unwrap()),
        frozen_roster_ids(&record)
    );
    assert!(shared.domain.battle.session_battle_matches(7, 88, 9));
    assert!(!shared.domain.battle.session_battle_matches(7, 71, 4));
    assert!(shared.domain.battle.session_battle_matches(8, 71, 4));
    assert_eq!(
        shared
            .domain
            .battle
            .active_battle_for_player(100)
            .map(|battle| (battle.battle_id, battle.battle_instance_id)),
        Some((71, 4))
    );
}
