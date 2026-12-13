use super::GameShared;
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord,
};
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::gateway_internal::UnbindServiceReq;
use protocol::message_map::MessageType;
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
        let connected: Vec<_> = record
            .members
            .iter()
            .filter(|member| {
                let status = self
                    .domain
                    .party
                    .party_dungeon_member_status(record.battle_id, member.session_id);
                // 建房确认前，队长的预选绑定也需要等待启动方移交切换权。
                let attempted = self
                    .domain
                    .party
                    .lock_route_attempts()
                    .instance_for(record.battle_id, member.session_id)
                    == Some(&record.battle_instance_id);
                status != PartyDungeonMemberStatus::Returned
                    && (session_ids.contains(&member.session_id)
                        || attempted
                        || matches!(
                            status,
                            PartyDungeonMemberStatus::Removing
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
            if let Some(guard) = self.account.try_begin_transition(&connected) {
                break guard;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Entry rollback may have completed while this task waited for its guard.
        if self.domain.party.party_dungeon(record.battle_id).is_none() {
            self.domain.party.finish_party_recovery(record.battle_id);
            return;
        }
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
                self.unbind_party_battle_for_run(
                    member,
                    record.battle_id,
                    record.battle_instance_id,
                    Duration::from_secs(10),
                )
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
        self.domain.battle.clear_player_battles_of(record.battle_id);
        self.domain
            .battle
            .active_battles
            .lock()
            .unwrap()
            .remove(&record.battle_id);
        self.domain.party.clear_party_dungeon(record.battle_id);
        self.domain.party.finish_party_recovery(record.battle_id);
    }

    // A failed or lost bind response is still an attempted route mutation. Keep
    // the original session's intent until a matching unbind ACK or its disconnect.
    pub(crate) async fn unbind_party_battle(
        &self,
        member: &PartyDungeonMemberReturn,
        timeout: Duration,
    ) {
        while self.account.session_for_player(member.player_id) == Some(member.session_id) {
            let result = self
                .request_gateway_timeout(
                    MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                        session_id: member.session_id,
                        service_id: SERVICE_ID_BATTLE,
                    }),
                    timeout,
                )
                .await;
            if matches!(result, Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0 && resp.session_id == member.session_id && resp.service_id == SERVICE_ID_BATTLE)
            {
                break;
            }
            warn!(
                "party battle unbind unconfirmed session={}",
                member.session_id
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.domain.battle.clear_battle_session(member.session_id);
    }

    async fn unbind_party_battle_for_run(
        &self,
        member: &PartyDungeonMemberReturn,
        battle_id: u32,
        battle_instance_id: u32,
        timeout: Duration,
    ) {
        let route_is_owned = || match self
            .domain
            .battle
            .battle_sessions
            .lock()
            .unwrap()
            .get(&member.session_id)
            .copied()
        {
            Some(state) => {
                state.battle_id == battle_id && state.battle_instance_id == battle_instance_id
            }
            None => {
                self.domain
                    .party
                    .lock_route_attempts()
                    .instance_for(battle_id, member.session_id)
                    == Some(&battle_instance_id)
            }
        };
        while self.account.session_for_player(member.player_id) == Some(member.session_id)
            && route_is_owned()
        {
            let result = self
                .request_gateway_timeout(
                    MessageType::GatewayInternalUnbindServiceReq(UnbindServiceReq {
                        session_id: member.session_id,
                        service_id: SERVICE_ID_BATTLE,
                    }),
                    timeout,
                )
                .await;
            if matches!(result, Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0 && resp.session_id == member.session_id && resp.service_id == SERVICE_ID_BATTLE)
            {
                break;
            }
            warn!(
                "party battle unbind unconfirmed session={}",
                member.session_id
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.domain.battle.clear_battle_session_for_run(
            member.session_id,
            battle_id,
            battle_instance_id,
        );
        self.domain.party.clear_party_battle_route_attempt(
            battle_id,
            member.session_id,
            battle_instance_id,
        );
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
        self.unbind_party_battle_for_run(
            member,
            record.battle_id,
            record.battle_instance_id,
            Duration::from_secs(10),
        )
        .await;
        self.domain
            .battle
            .clear_player_battle(player_id, record.battle_id);
        self.return_party_dungeon_timeout(record, &[session_id], Duration::from_secs(10), false)
            .await;
    }
}
