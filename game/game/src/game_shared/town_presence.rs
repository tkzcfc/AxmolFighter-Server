use super::GameShared;
use super::town_snapshot::{is_absent, standing_scene_id, unique_entry};
use crate::account::SelectionRef;
use crate::domain::party::PartySnapshot;
use crate::domain::town::{
    PendingSoloSpawn, StandingTownBinding, StandingTownEntry, StandingTownReturnAnchor, TownSessionState,
};
use crate::mapping::appearance_from_character;
use crate::player::mainline::{
    CharacterId, InteractionRange, NpcEligibility, NpcPlacement, TownPresence,
};
use backend_framework::connection_identity::ConnectionIdentity;
use backend_framework::rpc::RpcError;
use backend_framework::server_source::ServerSource;
use backend_framework::service_id::SERVICE_ID_TOWN;
use protocol::gateway_internal::BindServiceResp;
use protocol::message_map::MessageType;
use protocol::town_internal::{
    TownEnterSceneResp, TownEnterStandingSceneReq, TownEnterStandingSceneResp, TownNpcPresenceReq,
    TownNpcPresenceResp, TownNpcPresenceResult, TownScenePlayersReq, TownScenePlayersResp,
    TownStandingMapSpawn, town_enter_standing_scene_req::Anchor,
};
use protocol::types::SceneEnterType;
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::num::NonZeroU64;
use std::task::Poll;
use std::time::Duration;

#[derive(Clone, Copy)]
struct TownContext {
    epoch: u128,
    original: Option<TownSessionState>,
}

impl TownContext {
    fn matches(self, epoch: u128, current: Option<TownSessionState>) -> bool {
        self.epoch == epoch && self.original == current
    }
}

pub(crate) struct ConfirmedStandingTownEntry {
    connection: ConnectionIdentity,
    party: Option<PartySnapshot>,
    context: TownContext,
    binding: StandingTownBinding,
    entry: TownEnterSceneResp,
}

#[derive(Clone, Copy)]
enum PartyCheck<'a> {
    Unrestricted,
    Exact(Option<&'a PartySnapshot>),
}

impl ConfirmedStandingTownEntry {
    #[cfg(test)]
    /// Contains Town's actual own movement baseline, not a local spawn guess.
    pub(crate) fn entry(&self) -> &TownEnterSceneResp {
        &self.entry
    }
}

pub(crate) struct TownNpcCheck {
    binding: TownNpcBinding,
    placement: NpcPlacement,
    verdict: NpcVerdict,
}

pub(crate) struct TownNpcBinding {
    connection: ConnectionIdentity,
    context: TownContext,
    binding: StandingTownBinding,
}

impl TownNpcBinding {
    pub(crate) fn is_current(&self, shared: &GameShared) -> bool {
        shared.npc_binding_is_current(&self.connection, self.context, self.binding)
    }
}

impl TownNpcCheck {
    pub(crate) fn is_eligible(&self) -> bool {
        self.verdict == NpcVerdict::Eligible
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NpcVerdict {
    Eligible,
    OutOfRange,
}

fn concrete_town_target(instance_id: u32) -> Result<ServerSource, RpcError> {
    let instance_id =
        i32::try_from(instance_id).map_err(|_| RpcError::Send("invalid Town instance".into()))?;
    Ok(ServerSource::new(SERVICE_ID_TOWN, instance_id))
}

pub(super) fn standing_entry_reply(
    resp: TownEnterStandingSceneResp,
    instance_id: u32,
    req: &TownEnterStandingSceneReq,
) -> Result<(NonZeroU64, TownEnterSceneResp), RpcError> {
    let invalid = || RpcError::Send("invalid Town standing entry response".into());
    let entry = resp.entry.ok_or_else(invalid)?;
    if entry.enter_id != req.enter_id || entry.town_instance_id != instance_id {
        return Err(invalid());
    }
    if entry.code != 0 {
        return Err(RpcError::Send(entry.message));
    }
    let scene_id = resp
        .scene_id
        .and_then(NonZeroU64::new)
        .ok_or_else(invalid)?;
    let scene = entry.scene.as_ref().ok_or_else(invalid)?;
    if scene.r#type != SceneEnterType::Map as i32
        || scene.map_id != req.map_id
        || scene.owner_uid != 0
    {
        return Err(invalid());
    }
    let mut own = entry
        .players
        .iter()
        .filter(|p| p.player_id == req.player_id);
    let player = own.next().ok_or_else(invalid)?;
    let appearance = req.appearance.as_ref().ok_or_else(invalid)?;
    if own.next().is_some()
        || player.motion_seq == 0
        || player.appearance.as_ref() != Some(appearance)
        || !player
            .movement
            .as_ref()
            .is_some_and(|m| m.pos.is_some() && m.vel.is_some())
    {
        return Err(invalid());
    }
    Ok((scene_id, entry))
}

fn npc_request(
    binding: StandingTownBinding,
    placement: NpcPlacement,
    range: InteractionRange,
) -> Option<TownNpcPresenceReq> {
    if binding.map_id != placement.town_id {
        return None;
    }
    Some(TownNpcPresenceReq {
        session_id: binding.selection.session_id,
        player_id: binding.selection.player_id,
        accepted_enter_id: binding.accepted_enter_id.get(),
        map_id: binding.map_id.get(),
        slot: i32::try_from(placement.slot.get()).ok()?,
        npc_id: i32::try_from(placement.npc_id.0.get()).ok()?,
        half_x_px: range.max_delta_x.get(),
        half_z_px: range.max_delta_z.get(),
    })
}

fn npc_verdict(resp: &TownNpcPresenceResp, binding: StandingTownBinding) -> Option<NpcVerdict> {
    if resp.scene_id != Some(binding.scene_id.get())
        || resp.accepted_enter_id != binding.accepted_enter_id.get()
    {
        return None;
    }
    match TownNpcPresenceResult::try_from(resp.result).ok()? {
        TownNpcPresenceResult::Eligible => Some(NpcVerdict::Eligible),
        // An out-of-range decision is usable only with the scene checked above.
        TownNpcPresenceResult::OutOfRange => Some(NpcVerdict::OutOfRange),
        _ => None,
    }
}

fn scene_query(
    session_id: u32,
    player_id: i64,
    instance: u32,
    subscribed_only: bool,
) -> (ServerSource, MessageType) {
    (
        ServerSource::new(SERVICE_ID_TOWN, instance as i32),
        MessageType::TownInternalTownScenePlayersReq(TownScenePlayersReq {
            session_id,
            player_id,
            subscribed_only,
        }),
    )
}

impl GameShared {
    /// 61013 的站位凭据只属于查询人。仅在一人队的本人快照上冻结，不能借用队长凭据。
    pub(crate) fn freeze_solo_standing_return(
        &self,
        connection: &ConnectionIdentity,
        selection: SelectionRef,
        instance: u32,
        snapshot: &TownScenePlayersResp,
    ) -> Result<Option<StandingTownReturnAnchor>, ()> {
        concrete_town_target(instance).map_err(|_| ())?;
        self.with_town_context(connection, selection, instance, |epoch, towns, _| {
            let state = *towns.get(&selection.session_id)?;
            if state.instance_id != instance || state.pending_spawn().is_some() {
                return None;
            }
            if !state.has_standing() {
                return snapshot.standing_enter_id.is_none().then_some(None);
            }
            let anchor = state.standing_return_anchor(selection, epoch)?;
            let binding = anchor.binding();
            let scene_id = standing_scene_id(
                snapshot,
                selection.player_id,
                binding.accepted_enter_id,
                binding.map_id.get(),
            )?;
            (binding.instance_id == instance && binding.scene_id == scene_id).then_some(Some(anchor))
        })
        .ok_or(())
    }

    // Keep the original live account/selection and Town lifecycle stable for a
    // synchronous check, first RPC poll, or conditional commit. Do not await here.
    fn with_town_context<T>(
        &self,
        connection: &ConnectionIdentity,
        selection: SelectionRef,
        instance_id: u32,
        apply: impl FnOnce(
            u128,
            &mut HashMap<u32, TownSessionState>,
            &crate::account::SelectedCharacter,
        ) -> Option<T>,
    ) -> Option<T> {
        self.with_checked_town_context(connection, selection, instance_id, PartyCheck::Unrestricted, apply)
    }

    fn with_checked_town_context<T>(
        &self,
        connection: &ConnectionIdentity,
        selection: SelectionRef,
        instance_id: u32,
        party: PartyCheck<'_>,
        apply: impl FnOnce(
            u128,
            &mut HashMap<u32, TownSessionState>,
            &crate::account::SelectedCharacter,
        ) -> Option<T>,
    ) -> Option<T> {
        let town = &self.domain.town;
        let lifecycle = town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut towns = town.town_sessions.lock().unwrap();
        // Lock in the same order as party publication. Hold the roster through
        // the first RPC poll or local binding commit, never across an await.
        let _authority = match party {
            PartyCheck::Unrestricted => None,
            PartyCheck::Exact(expected) => {
                let authority = self.domain.party.party_authority.lock().unwrap();
                if authority.party_for(selection.player_id).as_ref() != expected {
                    return None;
                }
                Some(authority)
            }
        };
        let selections = self.account.selections.lock().unwrap();
        let sid = selection.session_id;
        if lifecycle.instances.get(&instance_id) == Some(&false)
            || sid == 0
            || selection.player_id <= 0
            || selection.character_id <= 0
            || connection.session_id() != sid
            || !connection.is_active()
            || sessions.get(&selection.player_id) != Some(&sid)
        {
            return None;
        }
        let (live, selected) = selections.ready(sid)?;
        if live != selection || selected.character.character_id != selection.character_id {
            return None;
        }
        apply(lifecycle.epoch, &mut towns, selected)
    }

    async fn guarded_town_rpc<T>(
        &self,
        connection: &ConnectionIdentity,
        selection: SelectionRef,
        instance_id: u32,
        context: TownContext,
        party: PartyCheck<'_>,
        request: impl Future<Output = Result<T, RpcError>>,
    ) -> Result<T, RpcError> {
        tokio::pin!(request);
        let mut sent = false;
        poll_fn(|cx| {
            if sent {
                return request.as_mut().poll(cx);
            }
            self.with_checked_town_context(connection, selection, instance_id, party, |epoch, towns, _| {
                context
                    .matches(epoch, towns.get(&selection.session_id).copied())
                    .then(|| {
                        sent = true;
                        request.as_mut().poll(cx)
                    })
            })
            .unwrap_or_else(|| Poll::Ready(Err(RpcError::Send("Town context changed".into()))))
        })
        .await
    }

    /// The owner has serialized this transition. A remote entry may commit even
    /// without an ACK, so an earlier standing proof cannot survive the attempt.
    fn invalidate_previous_standing(
        &self,
        towns: &mut HashMap<u32, TownSessionState>,
        sid: u32,
        instance: u32,
    ) {
        if towns.get(&sid).is_some_and(|state| state.has_standing()) {
            self.domain.town.bind_town_locked(towns, sid, instance);
        }
    }

    /// Freeze before the original leave, while holding that operation's scene
    /// transition guard. An ordinary Town binding cannot produce this anchor.
    pub(crate) fn capture_standing_town_return_anchor(
        &self,
        connection: &ConnectionIdentity,
        selection: SelectionRef,
    ) -> Option<StandingTownReturnAnchor> {
        let instance = self
            .domain
            .town
            .town_instance_for_session(selection.session_id)?;
        self.with_town_context(connection, selection, instance, |epoch, towns, _| {
            let state = *towns.get(&selection.session_id)?;
            if state.instance_id != instance {
                return None;
            }
            state.standing_return_anchor(selection, epoch)
        })
    }

    /// Internal only. The transition owner selects the anchor and holds its
    /// scene transition guard through RPC, Gateway bind ACK and local commit.
    /// Party recovery separately reconciles lost ACKs via 61013 using its frozen
    /// departure. Never substitute an ordinary entry for a standing operation.
    pub(crate) async fn enter_standing_town(
        &self,
        connection: &ConnectionIdentity,
        selection: SelectionRef,
        enter_id: NonZeroU64,
        intent: StandingTownEntry,
        solo: Option<(PartySnapshot, TownSessionState, TownScenePlayersResp)>,
    ) -> Result<ConfirmedStandingTownEntry, RpcError> {
        let (instance, map_id, expected_epoch, departed) = match intent {
            StandingTownEntry::MapSpawn {
                instance_id,
                map_id,
                epoch,
            } => (instance_id, map_id, epoch, None),
            StandingTownEntry::Return(anchor) => {
                let departed = anchor.binding();
                if departed.selection != selection || departed.accepted_enter_id >= enter_id {
                    return Err(RpcError::Send("invalid Town return anchor".into()));
                }
                (
                    departed.instance_id,
                    departed.map_id,
                    departed.epoch,
                    Some(departed),
                )
            }
        };
        i32::try_from(map_id.get()).map_err(|_| RpcError::Send("invalid Town map ID".into()))?;
        let target = concrete_town_target(instance)?;
        let sid = selection.session_id;
        let (party, expected_state, expected_scene, prior_accepted) = match solo {
            Some((party, state, snapshot)) => {
                let ids = unique_entry(&snapshot, selection.player_id)
                    .ok_or_else(|| RpcError::Send("invalid Town entry evidence".into()))?;
                let (accepted, scene_id) = match state.pending_spawn() {
                    Some(pending) if pending.selection == selection
                        && pending.party_id == party.party_id && pending.revision == party.revision
                        && pending.epoch == expected_epoch && pending.instance_id == instance
                        && pending.map_id == map_id => {
                            let accepted = match pending.accepted_before_rejection {
                                None => pending.attempt,
                                Some(previous) if ids.latest == pending.attempt.get()
                                    && previous < pending.attempt => previous,
                                Some(_) => return Err(RpcError::Send("unconfirmed Town rejection".into())),
                            };
                            (accepted, pending.scene_id)
                        }
                    Some(_) => return Err(RpcError::Send("pending Town spawn changed".into())),
                    None => {
                        let previous = state.standing(selection, expected_epoch)
                            .filter(|b| b.instance_id == instance && b.map_id == map_id)
                            .ok_or_else(|| RpcError::Send("Town standing binding changed".into()))?;
                        (previous.accepted_enter_id, previous.scene_id)
                    }
                };
                if departed.is_some() || party.in_dungeon() || party.dungeon_started
                    || party.leader_player_id != selection.player_id
                    || party.members.len() != 1
                    || !party.members[0].online
                    || party.members[0].player_id != selection.player_id
                    || party.members[0].character_id != selection.character_id
                    || state.instance_id != instance
                    || standing_scene_id(&snapshot, selection.player_id, accepted, map_id.get()) != Some(scene_id)
                    || ids.latest >= enter_id.get()
                {
                    return Err(RpcError::Send("invalid solo Town re-entry".into()));
                }
                (Some(party), Some(state), Some(scene_id), Some(accepted))
            }
            None => (None, None, None, None),
        };
        let check = PartyCheck::Exact(party.as_ref());
        let (context, appearance) = self
            .with_checked_town_context(connection, selection, instance, check, |epoch, towns, selected| {
                let original = towns.get(&sid).copied();
                if epoch != expected_epoch
                    || (expected_state.is_some() && original != expected_state)
                    || (expected_state.is_none() && original.and_then(TownSessionState::pending_spawn).is_some())
                    || original.is_some_and(|state| state.instance_id != instance)
                    || (departed.is_some() && original.is_some())
                    || original
                        .and_then(|state| state.standing(selection, epoch))
                        .is_some_and(|binding| binding.accepted_enter_id >= enter_id)
                {
                    return None;
                }
                let appearance = appearance_from_character(&self.tables, selected);
                if appearance.is_ok() {
                    if let (Some(party), Some(scene_id)) = (&party, expected_scene) {
                        // Rotate generation even between pending attempts. Late callbacks
                        // cannot commit against a newer retry, even on the same route.
                        self.domain.town.begin_solo_spawn_locked(towns, PendingSoloSpawn {
                            selection, party_id: party.party_id, revision: party.revision,
                            instance_id: instance, epoch, scene_id, map_id, attempt: enter_id,
                            accepted_before_rejection: None,
                        });
                    } else {
                        self.invalidate_previous_standing(towns, sid, instance);
                    }
                }
                Some((
                    TownContext {
                        epoch,
                        original: towns.get(&sid).copied(),
                    },
                    appearance,
                ))
            })
            .ok_or_else(|| RpcError::Send("Town entry context changed".into()))?;
        let appearance = appearance.map_err(|(_, message)| RpcError::Send(message.into()))?;
        let req = TownEnterStandingSceneReq {
            session_id: sid,
            player_id: selection.player_id,
            enter_id: enter_id.get(),
            map_id: map_id.get(),
            appearance: Some(appearance),
            anchor: Some(match departed {
                Some(anchor) => Anchor::DepartedEnterId(anchor.accepted_enter_id.get()),
                None => Anchor::MapSpawn(TownStandingMapSpawn {}),
            }),
        };
        // A concrete target makes the transport reject replies from every other instance.
        let reply = self
            .guarded_town_rpc(
                connection,
                selection,
                instance,
                context,
                check,
                self.request_server(
                    target,
                    MessageType::TownInternalTownEnterStandingSceneReq(req.clone()),
                ),
            )
            .await?;
        let MessageType::TownInternalTownEnterStandingSceneResp(reply) = reply else {
            return Err(RpcError::Send(
                "unexpected Town standing entry response".into(),
            ));
        };
        // Town may consume the ID before rejecting map spawn or motion setup.
        // A denial alone says nothing about which entry is still present. Retain
        // only the correlation ID; the next request must independently prove it.
        if let Some(previous) = prior_accepted
            && reply.scene_id.is_none()
            && reply.entry.as_ref().is_some_and(|entry| {
                matches!(entry.code, 400 | 409)
                    && entry.town_instance_id == instance
                    && entry.enter_id == enter_id.get()
                    && entry.scene.is_none()
                    && entry.players.is_empty()
            })
        {
            self.with_checked_town_context(connection, selection, instance, check, |epoch, towns, _| {
                let state = *towns.get(&sid)?;
                let mut pending = state.pending_spawn()?;
                if !context.matches(epoch, Some(state)) || pending.attempt != enter_id {
                    return None;
                }
                pending.accepted_before_rejection = Some(previous);
                self.domain.town.begin_solo_spawn_locked(towns, pending);
                Some(())
            }).ok_or_else(|| RpcError::Send("Town rejection context changed".into()))?;
            return Err(RpcError::Send("Town standing spawn rejected".into()));
        }
        let (scene_id, entry) = standing_entry_reply(reply, instance, &req)?;
        if expected_scene.is_some_and(|expected| expected != scene_id) {
            return Err(RpcError::Send("Town re-entry scene changed".into()));
        }
        let confirmed = ConfirmedStandingTownEntry {
            connection: connection.clone(),
            party,
            context,
            binding: StandingTownBinding {
                selection,
                instance_id: instance,
                epoch: context.epoch,
                scene_id,
                accepted_enter_id: enter_id,
                map_id,
            },
            entry,
        };
        self.standing_town_entry_is_current(&confirmed)
            .then_some(confirmed)
            .ok_or_else(|| RpcError::Send("Town entry context changed".into()))
    }

    /// Check exact current authority, including the original route generation.
    pub(crate) fn standing_town_entry_is_current(
        &self,
        confirmed: &ConfirmedStandingTownEntry,
    ) -> bool {
        let binding = confirmed.binding;
        self.with_checked_town_context(
            &confirmed.connection,
            binding.selection,
            binding.instance_id,
            PartyCheck::Exact(confirmed.party.as_ref()),
            |epoch, towns, _| {
                confirmed
                    .context
                    .matches(epoch, towns.get(&binding.selection.session_id).copied())
                    .then_some(())
            },
        )
        .is_some()
    }

    /// Enqueue the exact Gateway bind under the same authority check. The caller
    /// still holds the transition guard and commits locally only after the ACK.
    pub(crate) async fn bind_standing_town_gateway(
        &self,
        confirmed: &ConfirmedStandingTownEntry,
    ) -> Result<BindServiceResp, RpcError> {
        let binding = confirmed.binding;
        let sid = binding.selection.session_id;
        let request = self.request_gateway(MessageType::GatewayInternalBindServiceReq(
            protocol::gateway_internal::BindServiceReq {
                session_id: sid,
                service_id: SERVICE_ID_TOWN,
                target_instance_id: concrete_town_target(binding.instance_id)?.instance_id,
            },
        ));
        let result = self
            .guarded_town_rpc(
                &confirmed.connection,
                binding.selection,
                binding.instance_id,
                confirmed.context,
                PartyCheck::Exact(confirmed.party.as_ref()),
                request,
            )
            .await?;
        match result {
            MessageType::GatewayInternalBindServiceResp(ack) => Ok(ack),
            _ => Err(RpcError::Send(
                "unexpected Town Gateway bind response".into(),
            )),
        }
    }

    pub(crate) fn commit_standing_town_entry(
        &self,
        confirmed: ConfirmedStandingTownEntry,
        gateway_ack: &BindServiceResp,
    ) -> Option<TownEnterSceneResp> {
        let binding = confirmed.binding;
        let sid = binding.selection.session_id;
        if gateway_ack.code != 0
            || gateway_ack.session_id != sid
            || gateway_ack.service_id != SERVICE_ID_TOWN
            || gateway_ack.instance_id != binding.instance_id
        {
            return None;
        }
        self.with_checked_town_context(
            &confirmed.connection,
            binding.selection,
            binding.instance_id,
            PartyCheck::Exact(confirmed.party.as_ref()),
            |epoch, towns, _| {
                if !confirmed.context.matches(epoch, towns.get(&sid).copied()) {
                    return None;
                }
                self.domain.town.bind_standing_town_locked(towns, binding);
                Some(())
            },
        )?;
        Some(confirmed.entry)
    }

    /// One fresh check per NPC confirmation, before opening the write transaction.
    /// The caller holds its scene transition guard through proof consumption.
    /// `placement` is the current rule's exact placement, not client input.
    /// `Ok(None)` is unknown, never a definitive negative.
    pub(crate) async fn query_town_npc_contact(
        &self,
        connection: &ConnectionIdentity,
        selection: SelectionRef,
        placement: NpcPlacement,
        accepted_enter_id: NonZeroU64,
    ) -> Result<Option<TownNpcCheck>, RpcError> {
        let sid = selection.session_id;
        let Some(instance) = self.domain.town.town_instance_for_session(sid) else {
            return Ok(None);
        };
        let Some((context, binding)) =
            self.with_town_context(connection, selection, instance, |epoch, towns, _| {
                let state = *towns.get(&sid)?;
                if state.instance_id != instance {
                    return None;
                }
                Some((
                    TownContext {
                        epoch,
                        original: Some(state),
                    },
                    state.standing(selection, epoch)?,
                ))
            })
        else {
            return Ok(None);
        };
        if accepted_enter_id != binding.accepted_enter_id {
            return Ok(None);
        }
        let Some(request) = npc_request(binding, placement, self.tables.mainline().interaction())
        else {
            return Ok(None);
        };
        let reply = self
            .guarded_town_rpc(
                connection,
                selection,
                instance,
                context,
                PartyCheck::Unrestricted,
                self.request_server(
                    concrete_town_target(instance)?,
                    MessageType::TownInternalTownNpcPresenceReq(request),
                ),
            )
            .await?;
        let MessageType::TownInternalTownNpcPresenceResp(reply) = reply else {
            return Err(RpcError::Send(
                "unexpected Town NPC presence response".into(),
            ));
        };
        let Some(verdict) = npc_verdict(&reply, binding) else {
            return Ok(None);
        };
        if !self.npc_binding_is_current(connection, context, binding) {
            return Ok(None);
        }
        Ok(Some(TownNpcCheck {
            binding: TownNpcBinding { connection: connection.clone(), context, binding },
            placement,
            verdict,
        }))
    }

    fn npc_binding_is_current(
        &self,
        connection: &ConnectionIdentity,
        context: TownContext,
        binding: StandingTownBinding,
    ) -> bool {
        self.with_town_context(
            connection,
            binding.selection,
            binding.instance_id,
            |epoch, towns, _| {
                let state = *towns.get(&binding.selection.session_id)?;
                (context.matches(epoch, Some(state))
                    && state.standing(binding.selection, epoch) == Some(binding))
                    .then_some(())
            },
        ).is_some()
    }

    /// Recheck at rule use after any intervening await (e.g. row locking). The
    /// captured placement is the exact map/slot/NPC that Town independently
    /// matched for this RPC, not an unchecked echo. A check is single-use.
    pub(crate) fn consume_town_npc_contact(
        &self,
        check: TownNpcCheck,
    ) -> Option<(TownPresence, Option<NpcEligibility>, TownNpcBinding)> {
        if !check.binding.is_current(self) {
            return None;
        }
        let binding = check.binding.binding;
        let presence = TownPresence {
            character: CharacterId(binding.selection.character_id),
            town_id: binding.map_id,
            instance_id: binding.instance_id,
            scene_id: binding.scene_id.get(),
            enter_id: binding.accepted_enter_id,
        };
        let eligibility = match check.verdict {
            NpcVerdict::Eligible => Some(NpcEligibility::from_town(check.placement, presence)?),
            NpcVerdict::OutOfRange => None,
        };
        Some((presence, eligibility, check.binding))
    }

    pub(crate) async fn town_scene_players(
        &self,
        session_id: u32,
        player_id: i64,
    ) -> Result<TownScenePlayersResp, RpcError> {
        let town_instance = self
            .domain
            .town
            .town_instance_for_session(session_id)
            .ok_or_else(|| RpcError::Send("player is not in town".to_string()))?;
        let (target, request) = scene_query(session_id, player_id, town_instance, false);
        match self.request_server(target, request).await? {
            MessageType::TownInternalTownScenePlayersResp(resp) if resp.code == 0 => Ok(resp),
            MessageType::TownInternalTownScenePlayersResp(resp) => {
                Err(RpcError::Send(resp.message))
            }
            _ => Err(RpcError::Send(
                "invalid town scene-player response".to_string(),
            )),
        }
    }

    /// 代指定 session 离开城镇场景（用于决斗等需要同时移动双方的流程）。
    pub(crate) async fn leave_town_for_session(&self, session_id: u32) -> bool {
        self.leave_town_session(session_id, true).await
    }

    pub(crate) async fn leave_town_session(&self, session_id: u32, remove_party: bool) -> bool {
        self.leave_town_session_timeout(session_id, remove_party, Duration::from_secs(10))
            .await
    }

    pub(super) async fn leave_town_session_timeout(
        &self,
        session_id: u32,
        remove_party: bool,
        timeout: Duration,
    ) -> bool {
        self.leave_town_checked(session_id, remove_party, timeout, None).await
    }

    async fn leave_town_checked(
        &self,
        session_id: u32,
        remove_party: bool,
        timeout: Duration,
        standing: Option<StandingTownReturnAnchor>,
    ) -> bool {
        use protocol::town_internal::TownLeaveSceneReq;

        let (player_id, original, epoch) = {
            let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
            let sessions = self.account.account_sessions.lock().unwrap();
            let Some(player_id) = sessions
                .iter()
                .find_map(|(pid, sid)| (*sid == session_id).then_some(*pid))
            else {
                return false;
            };
            let original = self
                .domain
                .town
                .town_sessions
                .lock()
                .unwrap()
                .get(&session_id)
                .copied();
            let Some(original) = original else {
                if standing.is_some() {
                    return false;
                }
                if remove_party {
                    self.remove_party_member_with_sessions(player_id, &sessions);
                }
                return true;
            };
            if lifecycle.instances.get(&original.instance_id) == Some(&false) {
                return false;
            }
            if let Some(anchor) = standing {
                let binding = anchor.binding();
                if binding.instance_id != original.instance_id
                    || binding.selection.player_id != player_id
                    || binding.selection.session_id != session_id
                    || original.standing(binding.selection, lifecycle.epoch) != Some(binding)
                    || self.account.ready_selection_ref_for_session(session_id) != Some(binding.selection)
                {
                    return false;
                }
            }
            (player_id, original, lifecycle.epoch)
        };

        let leave_req = MessageType::TownInternalTownLeaveSceneReq(TownLeaveSceneReq {
            session_id,
            player_id,
        });
        let confirmed = matches!(self
            .request_server_timeout(
                ServerSource::new(SERVICE_ID_TOWN, original.instance_id as i32),
                leave_req,
                timeout,
            )
            .await,
            Ok(MessageType::TownInternalTownLeaveSceneResp(resp)) if resp.code == 0);
        if !confirmed
            && !self
                .query_town_presence_timeout(
                    session_id,
                    player_id,
                    original.instance_id,
                    false,
                    timeout,
                )
                .await
                .is_ok_and(|snapshot| is_absent(&snapshot, player_id))
        {
            return false;
        }
        // The evidence and its authority are committed together, before a restart,
        // replacement login or a new binding can invalidate the original leave.
        let lifecycle = self.domain.town.town_service_lifecycle.lock().unwrap();
        let sessions = self.account.account_sessions.lock().unwrap();
        let mut towns = self.domain.town.town_sessions.lock().unwrap();
        if lifecycle.epoch != epoch
            || sessions.get(&player_id) != Some(&session_id)
            || towns.get(&session_id) != Some(&original)
            || standing.is_some_and(|anchor| {
                self.account.ready_selection_ref_for_session(session_id)
                    != Some(anchor.binding().selection)
            })
        {
            return false;
        }
        self.domain
            .town
            .clear_town_session_locked(&mut towns, session_id);
        if remove_party {
            self.remove_party_member_with_sessions(player_id, &sessions);
        }
        true
    }

    pub(crate) async fn query_town_presence(
        &self,
        session_id: u32,
        player_id: i64,
        town_instance_id: u32,
    ) -> Result<TownScenePlayersResp, RpcError> {
        self.query_town_presence_timeout(
            session_id,
            player_id,
            town_instance_id,
            false,
            Duration::from_secs(10),
        )
        .await
    }

    pub(super) async fn query_town_presence_timeout(
        &self,
        session_id: u32,
        player_id: i64,
        town_instance_id: u32,
        subscribed_only: bool,
        timeout: Duration,
    ) -> Result<TownScenePlayersResp, RpcError> {
        let (target, request) =
            scene_query(session_id, player_id, town_instance_id, subscribed_only);
        match self
            .request_server_timeout(target, request, timeout)
            .await?
        {
            MessageType::TownInternalTownScenePlayersResp(snapshot) => Ok(snapshot),
            _ => Err(RpcError::Send("invalid Town presence response".into())),
        }
    }

    pub(crate) async fn leave_town_for_party_dungeon(
        &self,
        session_id: u32,
        standing: Option<StandingTownReturnAnchor>,
    ) -> bool {
        if !self.leave_town_checked(session_id, false, Duration::from_secs(10), standing).await {
            return false;
        }
        match self
            .request_gateway(MessageType::GatewayInternalUnbindServiceReq(
                protocol::gateway_internal::UnbindServiceReq {
                    session_id,
                    service_id: SERVICE_ID_TOWN,
                },
            ))
            .await
        {
            Ok(MessageType::GatewayInternalUnbindServiceResp(resp))
                if resp.code == 0
                    && resp.session_id == session_id
                    && resp.service_id == SERVICE_ID_TOWN =>
            {
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod standing_tests;
