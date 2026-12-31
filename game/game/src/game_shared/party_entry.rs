use super::GameShared;
use crate::domain::battle::{ActivePlayerBattle, BattleRecord};
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord, PartySnapshot,
};
use backend_framework::service_id::SERVICE_ID_BATTLE;
use protocol::gateway_internal::UnbindServiceReq;
use protocol::message_map::MessageType;
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::time::Duration;
use tracing::warn;

impl PartyDungeonMemberReturn {
    pub(super) fn standing_entry_matches(
        &self,
        lifecycle: &crate::domain::town::TownServiceLifecycle,
        selection: crate::account::SelectionRef,
    ) -> bool {
        self.standing_return.is_none_or(|anchor| {
            let binding = anchor.binding();
            binding.selection == selection
                && selection.session_id == self.session_id
                && selection.player_id == self.player_id
                && binding.instance_id == self.town_instance_id
                && binding.epoch == lifecycle.epoch
                && lifecycle.instances.get(&binding.instance_id) != Some(&false)
        })
    }
}

impl PartyDungeonRecord {
    pub(super) fn same_run(&self, run: &Self) -> bool {
        run.battle_id == self.battle_id
            && run.battle_instance_id == self.battle_instance_id
            && run.party_dungeon_id == self.party_dungeon_id
            && run.reservation_id == self.reservation_id
            && run.copy_id == self.copy_id
            && run.room_id == self.room_id
    }

    pub(super) fn owns_seat(&self, runs: &HashMap<u32, Self>, pid: i64, sid: u32) -> bool {
        runs.get(&self.battle_id).is_some_and(|run| {
            self.same_run(run)
                && run
                    .members
                    .iter()
                    .any(|m| m.player_id == pid && m.session_id == sid)
        })
    }

    // Return attempts may advance during recovery. The run and its ordered seats are frozen.
    pub(super) fn owns_entry(
        &self,
        battles: &HashMap<u32, BattleRecord>,
        runs: &HashMap<u32, PartyDungeonRecord>,
    ) -> bool {
        let Some(active) = battles.get(&self.battle_id) else {
            return false;
        };
        let Some(run) = runs.get(&self.battle_id) else {
            return false;
        };
        active.battle_instance_id == self.battle_instance_id
            && self.same_run(run)
            && active
                .player_ids
                .iter()
                .copied()
                .eq(self.members.iter().map(|m| m.player_id))
            && run
                .members
                .iter()
                .map(|m| (m.player_id, m.session_id, m.standing_return))
                .eq(self.members.iter().map(|m| (m.player_id, m.session_id, m.standing_return)))
    }
}

impl GameShared {
    pub(crate) fn try_mark_party_battle_route_attempt(
        &self,
        record: &PartyDungeonRecord,
        session_id: u32,
    ) -> bool {
        // Match result claim's active lock and offline handling's lifecycle lock so
        // recovery either sees this attempt or prevents the bind from starting.
        let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        if lifecycle.instances.get(&record.battle_instance_id) == Some(&false) {
            return false;
        }
        let active = self.domain.battle.active_battles.lock().unwrap();
        if !record.owns_entry(&active, &self.domain.party.party_dungeons.lock().unwrap())
            || self.domain.party.party_recovery_pending(record.battle_id)
        {
            return false;
        }
        self.domain.party.mark_party_battle_route_attempt(
            record.battle_id,
            session_id,
            record.battle_instance_id,
        )
    }

    pub(crate) fn party_entry_active(&self, record: &PartyDungeonRecord) -> bool {
        // A result claims the active record before scheduling recovery. Its task may
        // even have finished by the time a pending Cancel response arrives.
        let active = self.domain.battle.active_battles.lock().unwrap();
        let runs = self.domain.party.party_dungeons.lock().unwrap();
        record.owns_entry(&active, &runs)
            && !self.domain.party.party_recovery_pending(record.battle_id)
    }

    pub(crate) fn commit_party_entry_players(
        &self,
        party: &PartySnapshot,
        record: &PartyDungeonRecord,
    ) -> bool {
        self.commit_party_entry(party, record, None)
    }

    pub(crate) fn commit_party_entry_route(
        &self,
        party: &PartySnapshot,
        record: &PartyDungeonRecord,
        slot: usize,
    ) -> bool {
        self.commit_party_entry(party, record, Some(slot))
    }

    // Create commits the entire player batch. Each Bind commits one route in roster order.
    // Hold the same lifecycle, login and battle locks through validation and mutation.
    fn commit_party_entry(
        &self,
        party: &PartySnapshot,
        record: &PartyDungeonRecord,
        route_slot: Option<usize>,
    ) -> bool {
        let id = record.battle_id;
        let instance = record.battle_instance_id;
        let lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        let town = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let authority = self.domain.party.party_authority.lock().unwrap();
        let active = self.domain.battle.active_battles.lock().unwrap();
        let runs = self.domain.party.party_dungeons.lock().unwrap();
        if lifecycle.instances.get(&instance) == Some(&false)
            || !record.owns_entry(&active, &runs)
            || self.domain.party.party_recovery_pending(id)
            || party.reservation_id != Some(record.reservation_id)
            || authority.inspect(party.party_id).as_ref() != Some(party)
            || party.members.len() != record.members.len()
        {
            return false;
        }
        let statuses = self
            .domain
            .party
            .party_dungeon_member_status
            .lock()
            .unwrap();
        let mut players = self.domain.battle.player_battles.lock().unwrap();
        let mut routes = self.domain.battle.battle_sessions.lock().unwrap();
        let selections = self.account.selections.lock().unwrap();
        let class_ids: Vec<_> = party.members.iter().map(|m| m.class_id).collect();
        for (slot, (member, seat)) in party.members.iter().zip(&record.members).enumerate() {
            let sid = seat.session_id;
            let pid = seat.player_id;
            if member.player_id != pid
                || !member.online
                || sessions.get(&pid) != Some(&sid)
                || statuses.get(&(id, sid)) != Some(&PartyDungeonMemberStatus::Active)
                || selections.ready(sid).is_none_or(|(identity, selected)| {
                    identity.player_id != pid
                        || identity.character_id != member.character_id
                        || selected.character.class_id != member.class_id
                        || !seat.standing_entry_matches(&town, identity)
                })
            {
                return false;
            }
            let player_matches = match route_slot {
                None => !players.contains_key(&pid),
                Some(_) => players.get(&pid).is_some_and(|player| {
                    player.battle_id == id
                        && player.battle_instance_id == instance
                        && player.room_id == record.room_id
                        && player.character_id == member.character_id
                        && player.class_ids == class_ids
                }),
            };
            let already_bound = route_slot.is_some_and(|next| slot < next);
            let route_matches = match routes.get(&sid) {
                Some(route) => {
                    already_bound && route.battle_id == id && route.battle_instance_id == instance
                }
                None => !already_bound,
            };
            if !player_matches || !route_matches {
                return false;
            }
        }
        if let Some(slot) = route_slot {
            let Some(seat) = record.members.get(slot) else {
                return false;
            };
            let sid = seat.session_id;
            let attempts = self.domain.party.lock_route_attempts();
            if attempts.instance_for(id, sid) != Some(&instance) {
                return false;
            }
            self.domain
                .battle
                .bind_battle_session_locked(&mut routes, sid, id, instance);
        } else {
            for member in &party.members {
                players.insert(
                    member.player_id,
                    ActivePlayerBattle {
                        duel_seat: None,
                        battle_id: id,
                        battle_instance_id: instance,
                        room_id: record.room_id,
                        character_id: member.character_id,
                        class_ids: class_ids.clone(),
                    },
                );
            }
        }
        true
    }

    // A rollback can lose ownership between retries. The Gateway unbind is keyed
    // only by session, so validate the current route through the enqueue itself.
    async fn unbind_cancelled_party_entry(
        &self,
        record: &PartyDungeonRecord,
        member: &PartyDungeonMemberReturn,
        timeout: Duration,
    ) {
        let id = record.battle_id;
        let instance = record.battle_instance_id;
        let sid = member.session_id;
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
            let response = poll_fn(|cx| {
                if sent {
                    return request.as_mut().poll(cx).map(Some);
                }
                let sessions = self.account.account_sessions.lock().unwrap();
                let active = self.domain.battle.active_battles.lock().unwrap();
                let runs = self.domain.party.party_dungeons.lock().unwrap();
                let routes = self.domain.battle.battle_sessions.lock().unwrap();
                let attempts = self.domain.party.lock_route_attempts();
                if sessions.get(&member.player_id) != Some(&sid)
                    || !record.owns_entry(&active, &runs)
                    || self.domain.party.party_recovery_pending(id)
                    || attempts.instance_for(id, sid) != Some(&instance)
                    || routes.get(&sid).is_some_and(|route| {
                        route.battle_id != id || route.battle_instance_id != instance
                    })
                {
                    return std::task::Poll::Ready(None);
                }
                sent = true;
                request.as_mut().poll(cx).map(Some)
            })
            .await;
            let Some(response) = response else {
                return;
            };
            if matches!(response, Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0 && resp.session_id == sid && resp.service_id == SERVICE_ID_BATTLE)
            {
                // Retain the recovery obligation, not an already acknowledged route.
                let runs = self.domain.party.party_dungeons.lock().unwrap();
                if record.owns_seat(&runs, member.player_id, sid) {
                    let mut statuses = self
                        .domain
                        .party
                        .party_dungeon_member_status
                        .lock()
                        .unwrap();
                    statuses.insert((id, sid), PartyDungeonMemberStatus::Returning);
                    self.domain
                        .battle
                        .clear_battle_session_for_run(sid, id, instance);
                    self.domain
                        .party
                        .clear_party_battle_route_attempt(id, sid, instance);
                }
                return;
            }
            if !self.party_entry_active(record) {
                return;
            }
            warn!("party battle unbind unconfirmed session={}", sid);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub(crate) async fn rollback_cancelled_party_entry(
        &self,
        record: &PartyDungeonRecord,
        attempted: &[PartyDungeonMemberReturn],
        restore_town: bool,
        timeout: Duration,
    ) {
        for member in attempted {
            if !self.party_entry_active(record) {
                return;
            }
            self.unbind_cancelled_party_entry(record, member, timeout)
                .await;
        }
        if restore_town {
            self.restore_cancelled_party_entry(record).await;
        }

        // Claim this exact run before clearing its reservation. A result may have
        // won the claim while an Unbind or Town RPC was outstanding.
        let _lifecycle = self.domain.battle.battle_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let mut active = self.domain.battle.active_battles.lock().unwrap();
        let runs = self.domain.party.party_dungeons.lock().unwrap();
        if !record.owns_entry(&active, &runs)
            || self.domain.party.party_recovery_pending(record.battle_id)
        {
            return;
        }
        active.remove(&record.battle_id);
        drop(runs);
        self.domain.battle.clear_player_battles_of(record.battle_id);
        self.domain.party.clear_party_dungeon(record.battle_id);
        if !restore_town && let Ok(updated) = authority.release_reservation(record.reservation_id) {
            self.notify_party_with_sessions(&updated, &sessions);
        }
    }
}
