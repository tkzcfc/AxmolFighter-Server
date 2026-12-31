use super::GameShared;
use crate::domain::battle::BattleRecord;
use crate::domain::party::{
    PartyAuthority, PartyDeparture, PartyDungeonMemberStatus, PartyDungeonRecord, PartyError,
    PartySnapshot,
};
use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::battle_internal::BattleRemovePartyMemberReq;
use protocol::message_map::MessageType;
use protocol::types::PartyDepartureIntent as Intent;
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::task::Poll;
use std::time::Duration;

impl GameShared {
    // The first enqueue, retries and the final membership commit use the same seat
    // fence. A claim can end sending, but cannot invalidate an already sent ACK.
    fn with_party_departure<T>(
        &self,
        op: &PartyDeparture<'_>,
        apply: impl FnOnce(
            bool,
            &mut PartyDungeonMemberStatus,
            &mut PartyAuthority,
            &HashMap<i64, u32>,
        ) -> Result<T, PartyError>,
    ) -> Result<T, PartyError> {
        use PartyDungeonMemberStatus::*;
        let (run, pid, sid) = (op.run, op.player_id, op.session_id);
        let battle = &self.domain.battle;
        let party = &self.domain.party;
        let lifecycle = battle.battle_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut authority = party.party_authority.lock().unwrap();
        let active = battle.active_battles.lock().unwrap();
        let runs = party.party_dungeons.lock().unwrap();
        if !run.owns_seat(&runs, pid, sid) {
            return Err(PartyError::PartyChanged);
        }
        let mut statuses = party.party_dungeon_member_status.lock().unwrap();
        let state = statuses
            .get_mut(&(run.battle_id, sid))
            .ok_or(PartyError::PartyChanged)?;
        let players = battle.player_battles.lock().unwrap();
        let routes = battle.battle_sessions.lock().unwrap();
        let live = sessions.get(&pid) == Some(&sid);
        if !live
            || !authority.is_online(pid)
            || !authority
                .party_for(pid)
                .is_some_and(|p| p.dungeon_started && p.reservation_id == Some(run.reservation_id))
            || !players.get(&pid).is_some_and(|p| {
                p.battle_id == run.battle_id && p.battle_instance_id == run.battle_instance_id
            })
            || !routes.get(&sid).is_some_and(|r| {
                r.battle_id == run.battle_id && r.battle_instance_id == run.battle_instance_id
            })
        {
            if *state == Removing(op.intent)
                || (*state == WithdrawalConfirmed && op.intent == Intent::WithdrawDungeon)
            {
                *state = Active;
            }
            return Err(if live {
                PartyError::PartyChanged
            } else {
                PartyError::InactiveSession
            });
        }
        let running = lifecycle.instances.get(&run.battle_instance_id) != Some(&false)
            && run.owns_entry(&active, &runs)
            && !party.party_recovery_pending(run.battle_id);
        apply(running, state, &mut authority, &sessions)
    }

    // None means group recovery won the claim. Unknown replies are neither
    // rejection nor acceptance: retry the identical operation while it is live.
    pub(crate) async fn request_party_departure(
        &self,
        op: &PartyDeparture<'_>,
        timeout: Duration,
    ) -> Result<Option<i32>, PartyError> {
        use PartyDungeonMemberStatus::*;
        if !matches!(
            op.intent,
            Intent::WithdrawDungeon | Intent::ReturnAfterVictory
        ) {
            return Err(PartyError::PartyChanged);
        }
        let run = op.run;
        let mut first = true;
        loop {
            let request = self.request_server_timeout(
                ServerSource::new(SERVICE_ID_BATTLE, run.battle_instance_id as i32),
                MessageType::BattleInternalBattleRemovePartyMemberReq(BattleRemovePartyMemberReq {
                    battle_id: run.battle_id,
                    party_dungeon_id: run.party_dungeon_id,
                    player_id: op.player_id,
                    session_id: op.session_id,
                    intent: op.intent as i32,
                }),
                timeout,
            );
            tokio::pin!(request);
            let mut sent = false;
            let response = poll_fn(|cx| {
                let mut poll = || request.as_mut().poll(cx).map(|response| Ok(Some(response)));
                if sent {
                    return poll();
                }
                self.with_party_departure(op, |running, state, _, _| {
                    if first && (!running || *state != Active) {
                        return Err(PartyError::PartyChanged);
                    }
                    if !running {
                        return Ok(Poll::Ready(Ok(None)));
                    }
                    if !first && *state != Removing(op.intent) {
                        return Err(PartyError::PartyChanged);
                    }
                    *state = Removing(op.intent);
                    sent = true;
                    Ok(poll())
                })
                .unwrap_or_else(|err| {
                    if !first && err == PartyError::PartyChanged {
                        Poll::Ready(Ok(None))
                    } else {
                        Poll::Ready(Err(err))
                    }
                })
            })
            .await?;
            let Some(response) = response else {
                return Ok(None);
            };
            if let Ok(MessageType::BattleInternalBattleRemovePartyMemberResp(resp)) = response
                && resp.battle_id == run.battle_id
                && resp.party_dungeon_id == run.party_dungeon_id
                && resp.player_id == op.player_id
                && resp.session_id == op.session_id
                && resp.intent == op.intent as i32
                && (0..=8).contains(&resp.code)
            {
                return Ok(Some(resp.code));
            }
            first = false;
            if !self.domain.party.party_recovery_pending(run.battle_id) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    pub(crate) fn finish_party_departure(
        &self,
        op: &PartyDeparture<'_>,
        reply: Option<i32>,
    ) -> Result<bool, PartyError> {
        use PartyDungeonMemberStatus::*;
        self.with_party_departure(op, |running, state, authority, sessions| {
            let confirmed = *state == WithdrawalConfirmed && op.intent == Intent::WithdrawDungeon;
            if *state != Removing(op.intent) && !confirmed {
                return Err(PartyError::PartyChanged);
            }
            if reply != Some(0) && !(confirmed && matches!(reply, None | Some(1 | 3))) {
                // A missing/ended room can follow a lost success. Keep only the
                // pending withdrawal for a later exact result, never the guard.
                if !running || op.intent != Intent::WithdrawDungeon || !matches!(reply, Some(1 | 3))
                {
                    *state = Active;
                }
                return Ok(false);
            }
            if op.intent == Intent::WithdrawDungeon {
                self.remove_party_member_locked(authority, op.player_id, sessions)
                    .ok_or(PartyError::PartyChanged)?;
            }
            *state = Returning;
            Ok(true)
        })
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
            || self.domain.party.party_dungeon(record.battle_id).is_some()
            || self.domain.party.party_recovery_pending(record.battle_id)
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
        if active.contains_key(&record.battle_id) {
            return false;
        }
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
        specs: &[protocol::types::BattlePlayerSpec],
        pins: &[crate::player::SelectionPin],
    ) -> Option<PartySnapshot> {
        let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        let town = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let active = self.domain.battle.active_battles.lock().unwrap();
        let runs = self.domain.party.party_dungeons.lock().unwrap();
        let players = self.domain.battle.player_battles.lock().unwrap();
        let routes = self.domain.battle.battle_sessions.lock().unwrap();
        let selections = self.account.selections.lock().unwrap();
        if lifecycle.instances.get(&record.battle_instance_id) == Some(&false)
            || authority.inspect(expected.party_id).as_ref() != Some(expected)
            || expected.reservation_id != Some(record.reservation_id)
            || !expected
                .members
                .iter()
                .map(|m| m.player_id)
                .eq(record.members.iter().map(|m| m.player_id))
            || !record.owns_entry(&active, &runs)
            || self.domain.party.party_recovery_pending(record.battle_id)
            || record.members.iter().any(|member| {
                sessions.get(&member.player_id) != Some(&member.session_id)
                    || (member.standing_return.is_some()
                        && selections.ready(member.session_id).is_none_or(|(identity, _)| {
                            !member.standing_entry_matches(&town, identity)
                        }))
                    || players.get(&member.player_id).is_none_or(|p| {
                        p.battle_id != record.battle_id
                            || p.battle_instance_id != record.battle_instance_id
                    })
                    || routes.get(&member.session_id).is_none_or(|r| {
                        r.battle_id != record.battle_id
                            || r.battle_instance_id != record.battle_instance_id
                    })
            })
        {
            return None;
        }
        if specs.len() != record.members.len() || pins.len() != specs.len() { return None; }
        let mut members = expected.members.clone();
        for (slot, member) in members.iter_mut().enumerate() {
            let pin = &pins[slot];
            let spec = &specs[slot];
            if !pin.matches(&selections) || pin.owner.session_id != record.members[slot].session_id
                || pin.owner.player_id != member.player_id || pin.owner.character_id != member.character_id
                || spec.slot != slot as i32 || spec.session_id != pin.owner.session_id
                || spec.player_id != member.player_id || spec.character_id != member.character_id
                || spec.name != member.name || spec.class_id != member.class_id
                || spec.profession_id != member.profession_id || spec.level != pin.selected.character.level
            {
                return None;
            }
            member.level = spec.level;
        }
        let started = authority.publish_roster(record.reservation_id, members)?;
        self.notify_party_with_sessions(&started, &sessions);
        let roster = started.member_info();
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
        Some(started)
    }
}
