use super::GameShared;
use crate::domain::party::{
    PartyDeparture, PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord,
};
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::gateway_internal::UnbindServiceReq;
use protocol::message_map::MessageType;
use protocol::types::PartyDepartureIntent;
use std::future::{Future, poll_fn};
use std::time::Duration;
use tracing::warn;

// Scoped to the current-thread test runtime, including its spawned recovery task.
#[cfg(test)]
thread_local! {
    static RECOVERY_SNAPSHOT: std::cell::Cell<Option<tokio::sync::oneshot::Sender<(u32, u64, Vec<u32>)>>> = const { std::cell::Cell::new(None) };
}

impl GameShared {
    #[cfg(test)]
    pub(crate) fn observe_next_recovery_snapshot()
    -> tokio::sync::oneshot::Receiver<(u32, u64, Vec<u32>)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        RECOVERY_SNAPSHOT.set(Some(tx));
        rx
    }

    pub(super) fn schedule_party_recovery(
        &self,
        record: PartyDungeonRecord,
        session_ids: Vec<u32>,
    ) {
        if !self
            .domain
            .party
            .try_schedule_party_recovery(record.battle_id)
        {
            return;
        }
        let shared = self.arc_self();
        tokio::spawn(async move {
            shared.run_party_recovery(record, session_ids).await;
        });
    }

    async fn run_party_recovery(&self, record: PartyDungeonRecord, session_ids: Vec<u32>) {
        let mut connected: Vec<_> = record
            .members
            .iter()
            .filter(|member| {
                // 建房确认前，队长的预选绑定也需要等待启动方移交切换权。
                let attempted = self
                    .domain
                    .party
                    .lock_route_attempts()
                    .instance_for(record.battle_id, member.session_id)
                    == Some(&record.battle_instance_id);
                // Read the attempt before status: rollback publishes Returning
                // before removing its acknowledged route attempt.
                let status = self
                    .domain
                    .party
                    .party_dungeon_member_status(record.battle_id, member.session_id);
                status != PartyDungeonMemberStatus::Returned
                    && (session_ids.contains(&member.session_id)
                        || attempted
                        || matches!(
                            status,
                            PartyDungeonMemberStatus::Removing(_)
                                | PartyDungeonMemberStatus::WithdrawalConfirmed
                                | PartyDungeonMemberStatus::Returning
                        ))
                    && self.account.session_for_player(member.player_id) == Some(member.session_id)
            })
            .map(|member| member.session_id)
            .collect();
        #[cfg(test)]
        if let Some(tx) = RECOVERY_SNAPSHOT.take() {
            let _ = tx.send((record.battle_id, record.party_dungeon_id, connected.clone()));
        }
        let _guard = loop {
            connected.retain(|sid| {
                record.members.iter().any(|m| {
                    m.session_id == *sid
                        && self.account.session_for_player(m.player_id) == Some(*sid)
                }) && self
                    .domain
                    .party
                    .party_dungeon_member_status(record.battle_id, *sid)
                    != PartyDungeonMemberStatus::Returned
            });
            if let Some(guard) = self.account.try_begin_transition(&connected) {
                break guard;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Entry rollback may have completed while this task waited for its guard.
        let Some(record) = self
            .domain
            .party
            .party_dungeon(record.battle_id)
            .filter(|current| record.same_run(current))
        else {
            let _lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
            if self.domain.party.party_dungeon(record.battle_id).is_none() {
                self.domain.party.finish_party_recovery(record.battle_id);
            }
            return;
        };
        for member in &record.members {
            // A personal return can finish while recovery waits for the guards.
            // Its session may already have entered another battle by now.
            if self
                .domain
                .party
                .party_dungeon_member_status(record.battle_id, member.session_id)
                == PartyDungeonMemberStatus::Returned
            {
                continue;
            }
            if connected.contains(&member.session_id) {
                // A lost ACK followed by a missing room may have released the
                // personal guard before the final result supplied the proof.
                if self
                    .domain
                    .party
                    .party_dungeon_member_status(record.battle_id, member.session_id)
                    == PartyDungeonMemberStatus::WithdrawalConfirmed
                {
                    let op = PartyDeparture {
                        run: &record,
                        player_id: member.player_id,
                        session_id: member.session_id,
                        intent: PartyDepartureIntent::WithdrawDungeon,
                    };
                    let _ = self.finish_party_departure(&op, None);
                }
                self.unbind_party_battle(Some(&record), member, Duration::from_secs(10))
                    .await;
            } else {
                self.domain.battle.clear_battle_session_for_run(
                    member.session_id,
                    record.battle_id,
                    record.battle_instance_id,
                );
            }
        }
        self.return_party_dungeon(record.clone(), &connected).await;
        // Result/offline already claimed active_battles. Do not remove a new enrollment.
        let _lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        if !self
            .domain
            .party
            .party_dungeon(record.battle_id)
            .is_some_and(|run| record.same_run(&run))
        {
            return;
        }
        self.domain
            .battle
            .player_battles
            .lock()
            .unwrap()
            .retain(|pid, player| {
                player.battle_id != record.battle_id
                    || player.battle_instance_id != record.battle_instance_id
                    || !record.members.iter().any(|m| m.player_id == *pid)
            });
        self.domain.party.clear_party_dungeon(record.battle_id);
        self.domain.party.finish_party_recovery(record.battle_id);
    }

    // A failed or lost bind response is still an attempted route mutation. Keep
    // the original session's intent until a matching unbind ACK or its disconnect.
    pub(crate) async fn unbind_party_battle(
        &self,
        run: Option<&PartyDungeonRecord>,
        member: &PartyDungeonMemberReturn,
        timeout: Duration,
    ) {
        let (pid, sid) = (member.player_id, member.session_id);
        loop {
            let request = self.request_gateway_timeout(
                MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                    session_id: sid,
                    service_id: SERVICE_ID_BATTLE,
                }),
                timeout,
            );
            tokio::pin!(request);
            let mut sent = false;
            let result = poll_fn(|cx| {
                if sent {
                    return request.as_mut().poll(cx).map(Some);
                }
                let sessions = self.account.account_sessions.lock().unwrap();
                let runs = self.domain.party.party_dungeons.lock().unwrap();
                let players = self.domain.battle.player_battles.lock().unwrap();
                let routes = self.domain.battle.battle_sessions.lock().unwrap();
                let attempts = self.domain.party.lock_route_attempts();
                let owned = match run {
                    // Before enrollment only the captain's speculative bind exists.
                    None => !players.contains_key(&pid) && !routes.contains_key(&sid),
                    Some(run) => {
                        let (id, instance) = (run.battle_id, run.battle_instance_id);
                        run.owns_seat(&runs, pid, sid)
                            && players.get(&pid).is_none_or(|p| {
                                p.battle_id == id && p.battle_instance_id == instance
                            })
                            && match routes.get(&sid) {
                                Some(r) => r.battle_id == id && r.battle_instance_id == instance,
                                None => attempts.instance_for(id, sid) == Some(&instance),
                            }
                    }
                };
                if !owned || sessions.get(&pid) != Some(&sid) {
                    return std::task::Poll::Ready(None);
                }
                sent = true;
                request.as_mut().poll(cx).map(Some)
            })
            .await;
            let Some(result) = result else { return };
            if matches!(result, Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0 && resp.session_id == sid && resp.service_id == SERVICE_ID_BATTLE)
            {
                let runs = self.domain.party.party_dungeons.lock().unwrap();
                if let Some(run) = run
                    && run.owns_seat(&runs, pid, sid)
                {
                    self.domain.battle.clear_battle_session_for_run(
                        sid,
                        run.battle_id,
                        run.battle_instance_id,
                    );
                    self.domain.party.clear_party_battle_route_attempt(
                        run.battle_id,
                        sid,
                        run.battle_instance_id,
                    );
                }
                return;
            }
            warn!("party battle unbind unconfirmed session={}", sid);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub(crate) async fn return_party_dungeon(
        &self,
        record: PartyDungeonRecord,
        battle_sessions: &[u32],
    ) {
        self.return_party_dungeon_timeout(record, battle_sessions, Duration::from_secs(10), true)
            .await;
    }

    pub(crate) async fn return_party_dungeon_member(
        &self,
        record: PartyDungeonRecord,
        player_id: i64,
        session_id: u32,
    ) {
        let Some(member) = record
            .members
            .iter()
            .find(|member| member.player_id == player_id && member.session_id == session_id)
        else {
            return;
        };
        if self
            .domain
            .party
            .party_dungeon_member_status(record.battle_id, session_id)
            != PartyDungeonMemberStatus::Returning
        {
            return;
        }
        // The caller owns this original session's transition through the unbind
        // ACK and Town return. Keep the shared run and its frozen roster intact.
        self.unbind_party_battle(Some(&record), member, Duration::from_secs(10))
            .await;
        {
            let runs = self.domain.party.party_dungeons.lock().unwrap();
            if !record.owns_seat(&runs, player_id, session_id) {
                return;
            }
            let mut players = self.domain.battle.player_battles.lock().unwrap();
            if players.get(&player_id).is_some_and(|p| {
                p.battle_id == record.battle_id && p.battle_instance_id == record.battle_instance_id
            }) {
                players.remove(&player_id);
            }
        }
        self.return_party_dungeon_timeout(record, &[session_id], Duration::from_secs(10), false)
            .await;
    }
}
