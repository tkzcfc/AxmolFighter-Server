use super::GameShared;
use crate::domain::battle::BattleRecord;
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord, PartyError,
    PartySnapshot,
};
use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::message_map::MessageType;
use std::future::{Future, poll_fn};
use std::time::Duration;

impl GameShared {
    pub(crate) fn begin_party_dungeon_member_leave(
        &self,
        player_id: i64,
        session_id: u32,
    ) -> Result<(PartyDungeonRecord, PartyDungeonMemberReturn), PartyError> {
        let sessions = self.account.account_sessions.lock().unwrap();
        if sessions.get(&player_id) != Some(&session_id) {
            return Err(PartyError::InactiveSession);
        }
        let authority = self.domain.party.party_authority.lock().unwrap();
        let party = authority
            .party_for(player_id)
            .ok_or(PartyError::NotInParty)?;
        if !party.in_dungeon || !authority.is_online(player_id) {
            return Err(PartyError::PartyChanged);
        }
        let records = self.domain.party.party_dungeons.lock().unwrap();
        let record = records
            .get(
                &self
                    .domain
                    .battle
                    .active_battle_for_player(player_id)
                    .ok_or(PartyError::PartyChanged)?
                    .battle_id,
            )
            .filter(|record| record.party_id == party.party_id)
            .cloned()
            .ok_or(PartyError::PartyChanged)?;
        let member = record
            .members
            .iter()
            .find(|member| member.player_id == player_id && member.session_id == session_id)
            .cloned()
            .ok_or(PartyError::PartyChanged)?;
        let mut statuses = self
            .domain
            .party
            .party_dungeon_member_status
            .lock()
            .unwrap();
        let state = statuses.entry((record.battle_id, session_id)).or_default();
        if *state != PartyDungeonMemberStatus::Active {
            return Err(PartyError::PartyChanged);
        }
        *state = PartyDungeonMemberStatus::Removing;
        Ok((record, member))
    }

    pub(crate) fn commit_party_member_departure(
        &self,
        battle_id: u32,
        party_dungeon_id: u64,
        player_id: i64,
        session_id: u32,
    ) -> Result<(), PartyError> {
        let sessions = self.account.account_sessions.lock().unwrap();
        let active = sessions.get(&player_id) == Some(&session_id);
        let finished = self.domain.party.finish_party_dungeon_member_removal(
            battle_id,
            party_dungeon_id,
            player_id,
            session_id,
            active,
        );
        if !active {
            return Err(PartyError::InactiveSession);
        }
        if !finished {
            return Err(PartyError::PartyChanged);
        }
        self.remove_party_member_with_sessions(player_id, &sessions);
        Ok(())
    }

    pub(crate) fn enroll_party_dungeon(&self, epoch: u128, record: PartyDungeonRecord) -> bool {
        self.enroll_party_dungeon_with_route_attempts(epoch, record, &[])
    }

    pub(crate) fn enroll_party_dungeon_with_route_attempts(
        &self,
        epoch: u128,
        record: PartyDungeonRecord,
        initially_bound_sessions: &[u32],
    ) -> bool {
        let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        if lifecycle.epoch != epoch
            || lifecycle.instances.get(&record.battle_instance_id) == Some(&false)
        {
            return false;
        }
        assert!(initially_bound_sessions.iter().all(|session_id| {
            record
                .members
                .iter()
                .any(|member| member.session_id == *session_id)
        }));
        // Lifecycle -> active battles -> party records is also the result validation order.
        let mut active = self.domain.battle.active_battles.lock().unwrap();
        self.domain
            .party
            .register_party_dungeon(record.clone())
            .expect("validated return intent");
        let mut route_attempts = self.domain.party.lock_route_attempts();
        route_attempts.record_initial_bindings(&record, initially_bound_sessions);
        active.insert(
            record.battle_id,
            BattleRecord {
                battle_instance_id: record.battle_instance_id,
                player_ids: record
                    .members
                    .iter()
                    .map(|member| member.player_id)
                    .collect(),
            },
        );
        true
    }

    pub(crate) async fn request_party_battle_timeout(
        &self,
        record: &PartyDungeonRecord,
        message: MessageType,
        timeout: Duration,
    ) -> Result<MessageType, RpcError> {
        let request = self.request_server_timeout(
            ServerSource::new(SERVICE_ID_BATTLE, record.battle_instance_id as i32),
            message,
            timeout,
        );
        tokio::pin!(request);
        let mut sent = false;
        poll_fn(|cx| {
            if sent {
                // Complete the original RPC so its response/timeout removes its
                // pending entry. Offline recovery supersedes any subsequent send.
                return request.as_mut().poll(cx);
            }
            // Polling first enqueues the RPC synchronously. Serialize that send with
            // offline/online, so an old room can never be canceled on a replacement process.
            let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
            if lifecycle.instances.get(&record.battle_instance_id) == Some(&false)
                || self
                    .domain
                    .battle
                    .active_battles
                    .lock()
                    .unwrap()
                    .get(&record.battle_id)
                    .is_none_or(|active| active.battle_instance_id != record.battle_instance_id)
            {
                return std::task::Poll::Ready(Err(RpcError::Send(
                    "party battle destination is no longer active".into(),
                )));
            }
            sent = true;
            request.as_mut().poll(cx)
        })
        .await
    }

    pub(crate) fn publish_party_dungeon_start(
        &self,
        expected: &PartySnapshot,
        record: &PartyDungeonRecord,
    ) -> bool {
        let _lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let authority = self.domain.party.party_authority.lock().unwrap();
        let active = self.domain.battle.active_battles.lock().unwrap();
        if authority.inspect(expected.party_id).as_ref() != Some(expected)
            || !active.contains_key(&record.battle_id)
            || record
                .members
                .iter()
                .any(|member| sessions.get(&member.player_id) != Some(&member.session_id))
        {
            return false;
        }
        let roster = expected.member_info();
        let push = MessageType::GamePartyDungeonStartPush(protocol::game::PartyDungeonStartPush {
            battle_id: record.battle_id,
            room_id: record.room_id,
            copy_id: record.copy_id,
            party_dungeon_id: record.party_dungeon_id,
            class_ids: roster.iter().map(|member| member.class_id).collect(),
            roster,
        });
        // Enqueue the complete batch before an offline event can alter its recipients.
        for member in &record.members {
            self.send_msg(&push, 0, member.session_id);
        }
        true
    }
}
