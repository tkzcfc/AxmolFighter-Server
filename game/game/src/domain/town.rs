use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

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
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TownSessionState {
    pub(crate) instance_id: u32,
    generation: u64,
}

#[derive(Default)]
pub(crate) struct TownState {
    pub(crate) town_sessions: Mutex<HashMap<u32, TownSessionState>>,
    pub(crate) town_instance_sessions: Mutex<HashMap<u32, HashSet<u32>>>,
    pub(crate) town_service_lifecycle: Mutex<TownServiceLifecycle>,
    town_binding_counter: AtomicU64,
}

impl TownState {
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
