use std::collections::{HashMap, HashSet};
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::account::SelectionRef;

#[derive(Default)]
pub(crate) struct TownServiceLifecycle {
    pub(crate) epoch: u128,
    pub(crate) instances: HashMap<u32, bool>,
}

impl TownServiceLifecycle {
    pub(crate) fn record_town_instance(&mut self, instance: u32, online: bool) {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("service lifecycle epoch exhausted");
        self.instances.insert(instance, online);
    }

    pub(crate) fn disconnect_town_gateway(&mut self) {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("service lifecycle epoch exhausted");
        self.instances.clear();
    }

    fn standing_spawn_instance(&self, original: Option<TownSessionState>) -> Option<u32> {
        let concrete = |instance| i32::try_from(instance).is_ok();
        if let Some(state) = original {
            return (concrete(state.instance_id)
                && self.instances.get(&state.instance_id) != Some(&false))
            .then_some(state.instance_id);
        }
        let mut online = self
            .instances
            .iter()
            .filter_map(|(&id, &online)| online.then_some(id));
        let instance = online.next()?;
        (online.next().is_none() && concrete(instance)).then_some(instance)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StandingTownBinding {
    pub(crate) selection: SelectionRef,
    pub(crate) instance_id: u32,
    pub(crate) epoch: u128,
    pub(crate) scene_id: NonZeroU64,
    pub(crate) accepted_enter_id: NonZeroU64,
    pub(crate) map_id: NonZeroU32,
}

/// Retain this only for the original departure/return operation. Town must
/// independently locate the departed anchor; this is not proof of departure.
pub(crate) enum StandingTownEntry {
    MapSpawn {
        instance_id: u32,
        map_id: NonZeroU32,
        epoch: u128,
    },
    Return(StandingTownReturnAnchor),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StandingTownReturnAnchor(StandingTownBinding);

impl StandingTownReturnAnchor {
    pub(crate) fn binding(&self) -> StandingTownBinding {
        self.0
    }
}

/// Correlation only: neither NPC evidence nor a departure anchor. A retry needs
/// fresh evidence of acceptance or of a confirmed rejection that consumed the ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingSoloSpawn {
    pub(crate) selection: SelectionRef,
    pub(crate) party_id: u64,
    pub(crate) revision: u64,
    pub(crate) instance_id: u32,
    pub(crate) epoch: u128,
    pub(crate) scene_id: NonZeroU64,
    pub(crate) map_id: NonZeroU32,
    pub(crate) attempt: NonZeroU64,
    // Set only by a matching negative 61017. Never retain the prior position.
    pub(crate) accepted_before_rejection: Option<NonZeroU64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TownSessionState {
    pub(crate) instance_id: u32,
    generation: u64,
    standing: Option<StandingTownBinding>,
    pending: Option<PendingSoloSpawn>,
}

impl TownSessionState {
    pub(crate) fn pending_spawn(self) -> Option<PendingSoloSpawn> {
        self.pending
    }

    pub(crate) fn has_standing(self) -> bool {
        self.standing.is_some()
    }

    pub(crate) fn standing(
        self,
        selection: SelectionRef,
        epoch: u128,
    ) -> Option<StandingTownBinding> {
        self.standing
            .filter(|binding| binding.selection == selection && binding.epoch == epoch)
    }

    pub(crate) fn standing_return_anchor(
        self,
        selection: SelectionRef,
        epoch: u128,
    ) -> Option<StandingTownReturnAnchor> {
        self.standing(selection, epoch)
            .map(StandingTownReturnAnchor)
    }
}

#[derive(Default)]
pub(crate) struct TownState {
    pub(crate) town_sessions: Mutex<HashMap<u32, TownSessionState>>,
    pub(crate) town_instance_sessions: Mutex<HashMap<u32, HashSet<u32>>>,
    pub(crate) town_service_lifecycle: Mutex<TownServiceLifecycle>,
    town_binding_counter: AtomicU64,
}

impl TownState {
    pub(crate) fn standing_map_spawn(
        &self,
        sid: u32,
        map_id: NonZeroU32,
    ) -> Option<StandingTownEntry> {
        let lifecycle = self.town_service_lifecycle.lock().unwrap();
        let towns = self.town_sessions.lock().unwrap();
        Some(StandingTownEntry::MapSpawn {
            instance_id: lifecycle.standing_spawn_instance(towns.get(&sid).copied())?,
            map_id,
            epoch: lifecycle.epoch,
        })
    }

    #[cfg(test)]
    pub(crate) fn bind_town_session(&self, session_id: u32, town_instance_id: u32) {
        let _lifecycle = self.town_service_lifecycle.lock().unwrap();
        let mut towns = self.town_sessions.lock().unwrap();
        self.bind_town_locked(&mut towns, session_id, town_instance_id);
    }

    pub(crate) fn bind_town_locked(
        &self,
        towns: &mut HashMap<u32, TownSessionState>,
        session_id: u32,
        town_instance_id: u32,
    ) {
        self.replace_town_locked(towns, session_id, town_instance_id, None, None);
    }

    pub(crate) fn begin_solo_spawn_locked(
        &self,
        towns: &mut HashMap<u32, TownSessionState>,
        pending: PendingSoloSpawn,
    ) {
        self.replace_town_locked(
            towns, pending.selection.session_id, pending.instance_id, None, Some(pending),
        );
    }

    pub(crate) fn bind_standing_town_locked(
        &self,
        towns: &mut HashMap<u32, TownSessionState>,
        binding: StandingTownBinding,
    ) {
        self.replace_town_locked(
            towns,
            binding.selection.session_id,
            binding.instance_id,
            Some(binding),
            None,
        );
    }

    fn replace_town_locked(
        &self,
        towns: &mut HashMap<u32, TownSessionState>,
        session_id: u32,
        town_instance_id: u32,
        standing: Option<StandingTownBinding>,
        pending: Option<PendingSoloSpawn>,
    ) {
        let mut by_instance = self.town_instance_sessions.lock().unwrap();
        if let Some(old) = towns.get(&session_id) {
            Self::remove_town_instance_session(&mut by_instance, session_id, old.instance_id);
        }
        let generation = self
            .town_binding_counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("Town binding generation exhausted");
        towns.insert(
            session_id,
            TownSessionState {
                instance_id: town_instance_id,
                generation,
                standing,
                pending,
            },
        );
        by_instance
            .entry(town_instance_id)
            .or_default()
            .insert(session_id);
    }

    pub(crate) fn clear_town_session(&self, session_id: u32) {
        let mut towns = self.town_sessions.lock().unwrap();
        self.clear_town_session_locked(&mut towns, session_id);
    }

    pub(crate) fn clear_town_session_locked(
        &self,
        towns: &mut HashMap<u32, TownSessionState>,
        session_id: u32,
    ) {
        if let Some(state) = towns.remove(&session_id) {
            let mut by_instance = self.town_instance_sessions.lock().unwrap();
            Self::remove_town_instance_session(&mut by_instance, session_id, state.instance_id);
        }
    }

    fn remove_town_instance_session(
        by_instance: &mut HashMap<u32, HashSet<u32>>,
        session_id: u32,
        instance_id: u32,
    ) {
        if let Some(sessions) = by_instance.get_mut(&instance_id) {
            sessions.remove(&session_id);
            if sessions.is_empty() {
                by_instance.remove(&instance_id);
            }
        }
    }

    pub(crate) fn town_instance_for_session(&self, session_id: u32) -> Option<u32> {
        self.town_sessions
            .lock()
            .unwrap()
            .get(&session_id)
            .map(|state| state.instance_id)
    }

    pub(crate) fn session_in_town(&self, session_id: u32) -> bool {
        self.town_sessions.lock().unwrap().contains_key(&session_id)
    }

    pub(crate) fn town_service_epoch(&self) -> u128 {
        self.town_service_lifecycle.lock().unwrap().epoch
    }
}
