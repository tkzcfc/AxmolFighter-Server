use super::GameShared;
use super::town_presence::standing_entry_reply;
use super::town_snapshot::{EntryIds, is_absent, standing_scene_id, unique_entry};
use crate::domain::party::{
    PartyDungeonMemberReturn, PartyDungeonMemberStatus, PartyDungeonRecord,
};
use crate::domain::town::{StandingTownBinding, TownSessionState};
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::message_map::MessageType;
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::num::NonZeroU64;
use std::time::Duration;

use protocol::town_internal::{
    TownEnterSceneReq, TownEnterStandingSceneReq, TownScenePlayersResp, TownUpdateAppearanceReq,
    town_enter_standing_scene_req::Anchor,
};
use protocol::types::TownAppearance;

enum ReturnPresence {
    NeedsEnter,
    Accepted(TownScenePlayersResp),
}

#[derive(Default)]
struct ReturnProgress {
    sent: Option<TownAppearance>,
    standing_attempt: Option<u64>,
    // Keep the first proven scene through lost Gateway ACKs and final AOI reconciliation.
    confirmed: Option<StandingTownBinding>,
}

impl ReturnProgress {
    fn confirm(&mut self, binding: StandingTownBinding) -> Option<()> {
        if self.confirmed.is_some_and(|previous| previous != binding) {
            return None;
        }
        self.confirmed = Some(binding);
        Some(())
    }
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
        let stored = runs.get(&target.run.battle_id)?.members.iter()
            .find(|m| m.player_id == pid && m.session_id == sid)?;
        if stored.standing_return != member.standing_return {
            return None;
        }
        if let Some(anchor) = member.standing_return {
            let original = anchor.binding();
            let selection = self.account.ready_selection_ref_for_session(sid)?;
            if !member.standing_entry_matches(&lifecycle, selection)
                || original.map_id.get() != member.scene.map_id
                || original.accepted_enter_id.get() > member.enter_id
                || i32::try_from(original.instance_id).is_err()
                || stored.return_enter_id != member.return_enter_id
                || target.original.is_some_and(|state| {
                    state.standing(original.selection, original.epoch).is_none_or(|current| {
                        current != original && current.accepted_enter_id.get() != member.return_enter_id
                    })
                })
            {
                return None;
            }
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
        let mut progress = HashMap::new();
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
                        progress.entry(sid).or_default(),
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
                    let state = progress.entry(member.session_id).or_default();
                    match self.return_presence(&target, member, state).await {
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
        progress: &mut ReturnProgress,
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
        if let Some(anchor) = member.standing_return {
            let original = anchor.binding();
            if accepted != 0 {
                let accepted_enter_id = NonZeroU64::new(accepted)?;
                let scene_id = standing_scene_id(
                    &snapshot, member.player_id, accepted_enter_id, original.map_id.get(),
                )?;
                let current = StandingTownBinding { accepted_enter_id, scene_id, ..original };
                if accepted == member.return_enter_id {
                    let bound = target.original.and_then(|state| {
                        state.standing(original.selection, original.epoch)
                    });
                    if progress.standing_attempt != Some(accepted) && bound != Some(current) {
                        return None;
                    }
                    // A confirmed reply pins the new scene. If its ACK was lost, this is
                    // the first exact proof; a later rejected attempt does not undo it.
                    progress.confirm(current)?;
                } else if current == original
                    && target.original?.standing(original.selection, original.epoch) == Some(original)
                    && progress.sent.is_none()
                {
                    // Cancellation before departure: the original entry is still live.
                    progress.confirm(original)?;
                } else {
                    return None;
                }
                return Some(ReturnPresence::Accepted(snapshot));
            }
            if !is_absent(&snapshot, member.player_id)
                || latest < member.enter_id
                || progress.confirmed.is_some()
            {
                return None;
            }
        } else if latest == member.return_enter_id
            && accepted == latest
            && snapshot.scene.as_ref() == Some(&member.scene)
        {
            if snapshot.standing_enter_id.is_some() {
                return None;
            }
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
        progress: &mut ReturnProgress,
    ) -> Option<TownSessionState> {
        let sid = member.session_id;
        let instance = member.town_instance_id;
        let player_id = member.player_id;
        if let ReturnPresence::NeedsEnter = self.return_presence(target, member, progress).await? {
            let character = self.account.character_for_session(sid)?;
            progress.sent = Some(crate::mapping::appearance_from_character(&self.tables, &character).ok()?);
            let standing = member.standing_return.map(|anchor| TownEnterStandingSceneReq {
                session_id: sid,
                player_id,
                enter_id: member.return_enter_id,
                map_id: anchor.binding().map_id.get(),
                appearance: progress.sent.clone(),
                anchor: Some(Anchor::DepartedEnterId(anchor.binding().accepted_enter_id.get())),
            });
            let enter = match &standing {
                Some(req) => MessageType::TownInternalTownEnterStandingSceneReq(req.clone()),
                None => MessageType::TownInternalTownEnterSceneReq(TownEnterSceneReq {
                    session_id: sid,
                    player_id,
                    r#type: member.scene.r#type,
                    map_id: member.scene.map_id,
                    owner_uid: member.scene.owner_uid,
                    movement: Some(member.movement.clone()),
                    appearance: progress.sent.clone(),
                    enter_id: member.return_enter_id,
                }),
            };
            let request = self.request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, instance as i32),
                enter,
                target.timeout,
            );
            // Record the attempt only when the guarded RPC is actually polled.
            let response = self.return_rpc(target, member, async {
                progress.standing_attempt = standing.as_ref().map(|req| req.enter_id);
                request.await
            }).await?;
            match (standing, response) {
                (Some(req), MessageType::TownInternalTownEnterStandingSceneResp(resp)) => {
                    let (scene_id, _) = standing_entry_reply(resp, instance, &req).ok()?;
                    progress.confirm(StandingTownBinding {
                        scene_id,
                        accepted_enter_id: NonZeroU64::new(member.return_enter_id)?,
                        ..member.standing_return?.binding()
                    })?;
                }
                (None, MessageType::TownInternalTownEnterSceneResp(resp))
                    if resp.code == 0 && resp.enter_id == member.return_enter_id
                        && resp.town_instance_id == instance && resp.scene.as_ref() == Some(&member.scene) => {}
                _ => return None,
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
            if let Some(anchor) = member.standing_return {
                if selections.ready(sid)?.0 != anchor.binding().selection || progress.confirmed.is_none() {
                    return None;
                }
            }
            if let Some(previous) = progress.sent.as_ref() {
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
                    progress.sent = Some(latest);
                }
            }
            match progress.confirmed {
                Some(binding) => self.domain.town.bind_standing_town_locked(towns, binding),
                None => self.domain.town.bind_town_locked(towns, sid, instance),
            }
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
        let selections = self.account.selections.lock().unwrap();
        for member in &live {
            let Some(anchor) = member.standing_return else {
                continue;
            };
            let original = anchor.binding();
            let sid = member.session_id;
            let Some(current) = bindings[&sid].standing(original.selection, epoch) else {
                return false;
            };
            if selections.ready(sid).map(|(selection, _)| selection) != Some(original.selection)
                || current.instance_id != original.instance_id
                || current.map_id != original.map_id
                || (current != original && current.accepted_enter_id.get() != member.return_enter_id)
                || standing_scene_id(
                    &snapshots[&sid], member.player_id, current.accepted_enter_id, current.map_id.get(),
                ) != Some(current.scene_id)
            {
                return false;
            }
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
                    enter_id: snapshot.standing_enter_id.unwrap_or(member.return_enter_id),
                }),
                0,
                sid,
            );
        }
        true
    }
}
