use super::GameShared;
use super::town_snapshot::{EntryIds, unique_entry};
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord,
};
use crate::domain::town::TownSessionState;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::message_map::MessageType;
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::time::Duration;

use protocol::town_internal::{TownEnterSceneReq, TownScenePlayersResp, TownUpdateAppearanceReq};
use protocol::types::TownAppearance;

enum ReturnPresence {
    NeedsEnter,
    Accepted(TownScenePlayersResp),
}

struct ReturnTarget<'a> {
    run: &'a PartyDungeonRecord,
    epoch: u128,
    original: Option<TownSessionState>,
    timeout: Duration,
}

impl GameShared {
    // Gateway mutations are keyed only by session. Keep the login, Town generation,
    // frozen seat and absence of a newer Battle binding stable through first poll.
    fn with_return_target<T>(
        &self,
        target: &ReturnTarget<'_>,
        member: &PartyDungeonMemberReturn,
        apply: impl FnOnce(&mut HashMap<u32, TownSessionState>) -> T,
    ) -> Option<T> {
        let (pid, sid) = (member.player_id, member.session_id);
        let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut towns = self.domain.town.town_sessions.lock().unwrap();
        let runs = self.domain.party.party_dungeons.lock().unwrap();
        let players = self.domain.battle.player_battles.lock().unwrap();
        let routes = self.domain.battle.battle_sessions.lock().unwrap();
        if lifecycle.epoch != target.epoch
            || lifecycle.instances.get(&member.town_instance_id) == Some(&false)
            || sessions.get(&pid) != Some(&sid)
            || towns.get(&sid).copied() != target.original
            || !target.run.owns_seat(&runs, pid, sid)
            || routes.contains_key(&sid)
            || players.get(&pid).is_some_and(|p| {
                p.battle_id != target.run.battle_id
                    || p.battle_instance_id != target.run.battle_instance_id
            })
        {
            return None;
        }
        Some(apply(&mut towns))
    }

    async fn return_rpc<T, E>(
        &self,
        target: &ReturnTarget<'_>,
        member: &PartyDungeonMemberReturn,
        request: impl Future<Output = Result<T, E>>,
    ) -> Option<T> {
        tokio::pin!(request);
        let mut sent = false;
        poll_fn(|cx| {
            if sent {
                return request.as_mut().poll(cx).map(Result::ok);
            }
            self.with_return_target(target, member, |_| {
                sent = true;
                request.as_mut().poll(cx).map(Result::ok)
            })
            .unwrap_or(std::task::Poll::Ready(None))
        })
        .await
    }

    pub(super) async fn return_party_dungeon_timeout(
        &self,
        mut record: PartyDungeonRecord,
        battle_sessions: &[u32],
        rpc_timeout: Duration,
        finish_party: bool,
    ) {
        record
            .members
            .retain(|m| battle_sessions.contains(&m.session_id));
        self.restore_party_members(record, rpc_timeout, finish_party, None)
            .await;
    }

    pub(super) async fn restore_cancelled_party_entry(&self, record: &PartyDungeonRecord) {
        self.restore_party_members(record.clone(), Duration::from_secs(10), true, Some(record))
            .await;
    }

    async fn restore_party_members(
        &self,
        mut record: PartyDungeonRecord,
        rpc_timeout: Duration,
        finish_party: bool,
        entry: Option<&PartyDungeonRecord>,
    ) {
        let run = record.clone();
        let mut observed: HashMap<u32, Option<TownSessionState>> = HashMap::new();
        let mut bindings = HashMap::new();
        let mut appearances = HashMap::new();
        let mut epoch = self.domain.town.town_service_epoch();
        loop {
            if entry.is_some_and(|run| !self.party_entry_active(run)) {
                return;
            }
            let current = self.domain.town.town_service_epoch();
            if epoch != current {
                bindings.clear();
                epoch = current;
            }
            let battle_id = record.battle_id;
            if !self
                .domain
                .party
                .party_dungeon(battle_id)
                .is_some_and(|stored| run.same_run(&stored))
            {
                return;
            }
            record.members.retain(|m| {
                self.account.session_for_player(m.player_id) == Some(m.session_id)
                    && !self.domain.battle.session_in_battle(m.session_id)
                    && self
                        .domain
                        .battle
                        .active_battle_for_player(m.player_id)
                        .is_none_or(|p| {
                            p.battle_id == battle_id
                                && p.battle_instance_id == run.battle_instance_id
                        })
                    && {
                        let current = self
                            .domain
                            .town
                            .town_sessions
                            .lock()
                            .unwrap()
                            .get(&m.session_id)
                            .copied();
                        let previous = observed.entry(m.session_id).or_insert(current);
                        if current.is_none() {
                            *previous = None;
                        }
                        current == *previous
                            && current.is_none_or(|state| state.instance_id == m.town_instance_id)
                    }
                    && self
                        .domain
                        .party
                        .party_dungeon_member_status(battle_id, m.session_id)
                        != PartyDungeonMemberStatus::Returned
            });
            let mut ready = true;
            for member in &mut record.members {
                let sid = member.session_id;
                let original = observed[&sid];
                if original.is_some() && bindings.get(&sid).copied() == original {
                    continue;
                }
                if let Some(binding) = self
                    .prepare_party_return(
                        &ReturnTarget {
                            run: &run,
                            epoch,
                            original,
                            timeout: rpc_timeout,
                        },
                        member,
                        appearances.entry(sid).or_default(),
                    )
                    .await
                {
                    observed.insert(sid, Some(binding));
                    bindings.insert(sid, binding);
                } else {
                    ready = false;
                }
            }

            // Only a fresh, post-batch AOI query may supply the published roster.
            let mut snapshots = HashMap::new();
            if ready {
                for member in &mut record.members {
                    if self.account.session_for_player(member.player_id) != Some(member.session_id)
                    {
                        continue;
                    }
                    if self.domain.town.town_service_epoch() != epoch {
                        ready = false;
                        break;
                    }
                    let target = ReturnTarget {
                        run: &run,
                        epoch,
                        original: bindings.get(&member.session_id).copied(),
                        timeout: rpc_timeout,
                    };
                    match self.return_presence(&target, member).await {
                        Some(ReturnPresence::Accepted(snapshot)) => {
                            snapshots.insert(member.session_id, snapshot);
                        }
                        Some(ReturnPresence::NeedsEnter) => {
                            bindings.remove(&member.session_id);
                            ready = false;
                        }
                        None => ready = false,
                    }
                }
            }
            if entry.is_some_and(|run| !self.party_entry_active(run)) {
                return;
            }
            if ready
                && self.publish_party_return(&record, epoch, &bindings, snapshots, finish_party)
            {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    // Unavailable evidence must never trigger a speculative enter.
    async fn return_presence(
        &self,
        target: &ReturnTarget<'_>,
        member: &mut PartyDungeonMemberReturn,
    ) -> Option<ReturnPresence> {
        let request = self.query_town_presence_timeout(
            member.session_id,
            member.player_id,
            member.town_instance_id,
            true,
            target.timeout,
        );
        let snapshot = self.return_rpc(target, member, request).await?;
        self.with_return_target(target, member, |_| ())?;
        let EntryIds { latest, accepted } = unique_entry(&snapshot, member.player_id)?;
        if latest == member.return_enter_id
            && accepted == latest
            && snapshot.scene.as_ref() == Some(&member.scene)
        {
            return Some(ReturnPresence::Accepted(snapshot));
        }
        // A rejected attempt also consumes its ID. Retain the successor through
        // timeouts and Town restarts even if the next snapshot has a lower mark.
        if latest >= member.return_enter_id {
            let next = latest.checked_add(1)?;
            member.return_enter_id = next;
            let mut records = self.domain.party.party_dungeons.lock().unwrap();
            if let Some(stored) = records.get_mut(&target.run.battle_id)
                && target.run.same_run(stored)
                && let Some(entry) = stored
                    .members
                    .iter_mut()
                    .find(|m| m.player_id == member.player_id && m.session_id == member.session_id)
            {
                entry.return_enter_id = entry.return_enter_id.max(next);
                member.return_enter_id = entry.return_enter_id;
            }
        }
        Some(ReturnPresence::NeedsEnter)
    }

    async fn prepare_party_return(
        &self,
        target: &ReturnTarget<'_>,
        member: &mut PartyDungeonMemberReturn,
        sent: &mut Option<TownAppearance>,
    ) -> Option<TownSessionState> {
        let sid = member.session_id;
        let instance = member.town_instance_id;
        let player_id = member.player_id;
        if let ReturnPresence::NeedsEnter = self.return_presence(target, member).await? {
            let character = self.account.character_for_session(sid)?;
            *sent = Some(crate::mapping::appearance_from_character(&self.tables, &character).ok()?);
            let enter = MessageType::TownInternalTownEnterSceneReq(TownEnterSceneReq {
                session_id: sid,
                player_id,
                r#type: member.scene.r#type,
                map_id: member.scene.map_id,
                owner_uid: member.scene.owner_uid,
                movement: Some(member.movement.clone()),
                appearance: sent.clone(),
                enter_id: member.return_enter_id,
            });
            let request = self.request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, instance as i32),
                enter,
                target.timeout,
            );
            let response = self.return_rpc(target, member, request).await?;
            if !matches!(response, MessageType::TownInternalTownEnterSceneResp(resp)
                if resp.code == 0 && resp.enter_id == member.return_enter_id
                    && resp.town_instance_id == instance && resp.scene.as_ref() == Some(&member.scene))
            {
                return None;
            }
        }
        let bind = MessageType::GatewayInternalBindServiceReq(
            protocol::gateway_internal::BindServiceReq {
                session_id: sid,
                service_id: SERVICE_ID_TOWN,
                target_instance_id: instance as i32,
            },
        );
        let request = self.request_gateway_timeout(bind, target.timeout);
        if !matches!(self.return_rpc(target, member, request).await,
            Some(MessageType::GatewayInternalBindServiceResp(resp)) if resp.code == 0
                && resp.session_id == sid && resp.service_id == SERVICE_ID_TOWN && resp.instance_id == instance)
        {
            return None;
        }
        self.with_return_target(target, member, |towns| {
            // Appearance writers commit their cache before looking up the Town route.
            // Serialize the latest read and enqueue with both operations, including
            // when a lost Enter ACK was recovered via the accepted entry ID.
            let selections = self.account.selections.lock().unwrap();
            if let Some(previous) = sent.as_ref() {
                let (identity, selected) = selections.ready(sid)?;
                if identity.player_id != player_id {
                    return None;
                }
                let latest =
                    crate::mapping::appearance_from_character(&self.tables, selected).ok()?;
                if previous != &latest {
                    let update =
                        MessageType::TownInternalTownUpdateAppearanceReq(TownUpdateAppearanceReq {
                            session_id: sid,
                            player_id,
                            appearance: Some(latest.clone()),
                        });
                    self.session
                        .send_server_msg(
                            ServerSource::new(SERVICE_ID_TOWN, instance as i32),
                            &update,
                            0,
                        )
                        .ok()?;
                    *sent = Some(latest);
                }
            }
            self.domain.town.bind_town_locked(towns, sid, instance);
            towns.get(&sid).copied()
        })?
    }

    fn publish_party_return(
        &self,
        record: &PartyDungeonRecord,
        epoch: u128,
        bindings: &HashMap<u32, TownSessionState>,
        mut snapshots: HashMap<u32, TownScenePlayersResp>,
        finish_party: bool,
    ) -> bool {
        let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let towns = self.domain.town.town_sessions.lock().unwrap();
        let mut authority = self.domain.party.party_authority.lock().unwrap();
        let runs = self.domain.party.party_dungeons.lock().unwrap();
        if !runs
            .get(&record.battle_id)
            .is_some_and(|run| record.same_run(run))
        {
            return false;
        }
        let mut statuses = self
            .domain
            .party
            .party_dungeon_member_status
            .lock()
            .unwrap();
        let players = self.domain.battle.player_battles.lock().unwrap();
        let routes = self.domain.battle.battle_sessions.lock().unwrap();
        let live: Vec<_> = record
            .members
            .iter()
            .filter(|m| {
                sessions.get(&m.player_id) == Some(&m.session_id)
                    && statuses.get(&(record.battle_id, m.session_id))
                        != Some(&PartyDungeonMemberStatus::Returned)
            })
            .collect();
        if live.iter().any(|m| {
            !record.owns_seat(&runs, m.player_id, m.session_id)
                || routes.contains_key(&m.session_id)
                || players.get(&m.player_id).is_some_and(|p| {
                    p.battle_id != record.battle_id
                        || p.battle_instance_id != record.battle_instance_id
                })
                || lifecycle.epoch != epoch
                || lifecycle.instances.get(&m.town_instance_id) == Some(&false)
                || towns
                    .get(&m.session_id)
                    .is_none_or(|state| bindings.get(&m.session_id) != Some(state))
                || !snapshots.contains_key(&m.session_id)
        }) {
            return false;
        }
        if finish_party {
            use crate::domain::party::PartyError;
            match authority.release_reservation(record.reservation_id) {
                Ok(updated) => self.notify_party_with_sessions(&updated, &sessions),
                // Disbanded or already superseded: there is nothing from this run to release.
                Err(PartyError::UnknownParty | PartyError::PartyChanged) => {}
                Err(_) => return false,
            }
        }
        for member in live {
            let sid = member.session_id;
            let snapshot = snapshots.remove(&sid).unwrap();
            statuses.insert((record.battle_id, sid), PartyDungeonMemberStatus::Returned);
            self.send_msg(
                &MessageType::GamePartyDungeonReturnPush(protocol::game::PartyDungeonReturnPush {
                    battle_id: record.battle_id,
                    copy_id: record.copy_id,
                    party_dungeon_id: record.party_dungeon_id,
                    scene: snapshot.scene,
                    players: snapshot.players,
                    enter_id: member.return_enter_id,
                }),
                0,
                sid,
            );
        }
        true
    }
}
