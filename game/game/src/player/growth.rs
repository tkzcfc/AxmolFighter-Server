use std::collections::HashSet;
use std::sync::Arc;

use super::{PlayerSessionDelegate, mainline::CharacterId};
use crate::account::{SelectedCharacter, SelectionRef, Selections};
use crate::repository::skills::confirmed_authorization;
use crate::tables::{CharacterClassId, ProfessionId, TransferQualification};

#[cfg(test)]
pub(super) mod fixtures {
    use super::*;
    use crate::player::{MainlineAuthority, MainlineOriginal, OperationId, StoredReceipt};
    use crate::player::mainline::{MainlineState, PersonalClear, RuleVersion};
    use crate::player::phase_one_projection::Publication;
    use protocol::types::CharacterSnapshot;
    use std::sync::{Mutex, atomic::{AtomicUsize, Ordering}};
    use tokio::sync::oneshot;

    #[derive(Default)]
    pub(crate) struct IndependentRead {
        pub snapshots: Vec<CharacterSnapshot>,
        pub reads: AtomicUsize,
        pub suspend: Mutex<Option<oneshot::Receiver<()>>>,
    }

    #[async_trait::async_trait]
    impl MainlineAuthority for IndependentRead {
        async fn verified_snapshot(&self, player: i64, character: CharacterId, recovering: Option<MainlineOriginal>)
            -> anyhow::Result<Option<CharacterSnapshot>>
        {
            assert!(recovering.is_none());
            self.reads.fetch_add(1, Ordering::SeqCst);
            let suspend = self.suspend.lock().unwrap().take();
            if let Some(resume) = suspend { resume.await.unwrap(); }
            Ok(self.snapshots.iter().find(|snapshot| snapshot.player_id == player
                && snapshot.character.as_ref().is_some_and(|c| c.character_id == character.0)).cloned())
        }

        async fn visible(&self, _: &sqlx::PgPool, _: SelectionRef, _: OperationId, _: RuleVersion)
            -> anyhow::Result<Option<StoredReceipt>> { panic!("SQL visibility is not readback") }

        async fn durable_original(&self, _: i64, _: CharacterId, _: OperationId, _: RuleVersion)
            -> anyhow::Result<Option<MainlineOriginal>> { panic!("unexpected receipt lookup") }

        async fn verify_view(&self, _: &mut sqlx::PgConnection, _: SelectionRef, _: &MainlineState,
            _: std::num::NonZeroU32, _: &HashSet<PersonalClear>) -> anyhow::Result<()>
        { panic!("unexpected SQL view") }

        fn history(&self) -> Option<&dyn Publication> { None }
        fn writes(&self) -> Option<&dyn Publication> { None }

        async fn authorize_commit(&self, _: &mut sqlx::PgConnection, _: MainlineOriginal) -> anyhow::Result<()> {
            panic!("unexpected mainline write")
        }
    }
}

/// A generation alone cannot distinguish two confirmed edits of the same selection.
#[derive(Clone)]
pub(crate) struct SelectionPin {
    pub owner: SelectionRef,
    pub selected: Arc<SelectedCharacter>,
}

impl SelectionPin {
    pub(crate) fn matches(&self, records: &Selections) -> bool {
        records.ready(self.owner.session_id).is_some_and(|(owner, value)| {
            owner == self.owner && Arc::ptr_eq(value, &self.selected)
        })
    }
}

impl PlayerSessionDelegate {
    pub(crate) fn is_growth_only(&self, prior: &SelectedCharacter, next: &SelectedCharacter) -> bool {
        let old = &prior.character;
        let new = &next.character;
        // XP measures progress within the current level, not lifetime progress.
        if old.character_id <= 0 || new.character_id != old.character_id
            || old.level <= 0 || old.exp < 0 || new.exp < 0
            || (new.level, new.exp) < (old.level, old.exp)
        {
            return false;
        }
        if prior == next { return true; }
        let mut allowed = prior.clone();
        allowed.character.level = new.level;
        allowed.character.exp = new.exp;
        if next.profession_skill_authorization != prior.profession_skill_authorization {
            // The same certified branch completion must explain both projections.
            if new.level == old.level || next.profession_skill_authorization.confirmed_rule_ids.is_empty() {
                return false;
            }
            let tables = &self.shared.tables;
            let profession = ProfessionId(old.profession_id);
            let Some(key) = tables.profession_skill_completion_key(profession) else { return false };
            let completions = HashSet::from([key.clone()]);
            let qualification = TransferQualification {
                base_class: CharacterClassId(old.class_id), current_profession: profession,
                level: old.level, confirmed_completions: &completions,
            };
            if confirmed_authorization(tables, &qualification) != prior.profession_skill_authorization {
                return false;
            }
            allowed.profession_skill_authorization = confirmed_authorization(
                tables, &TransferQualification { level: new.level, ..qualification },
            );
        }
        next == &allowed
    }

    pub(crate) fn pins_live(&self, pins: &[SelectionPin]) -> bool {
        let account = &self.shared.account;
        let sessions = account.account_sessions.lock().unwrap();
        let Some(caller) = self.account_id() else { return false };
        let records = account.selections.lock().unwrap();
        self.identity.is_active() && sessions.get(&caller) == Some(&self.session_id)
            && pins.iter().all(|pin| sessions.get(&pin.owner.player_id) == Some(&pin.owner.session_id)
                && pin.matches(&records))
    }

    /// Read before acquiring SQL row locks. Other seats use the same immutable
    /// host as the caller, never a receipt or another session's local override.
    pub(crate) async fn refresh_growth<T>(
        &self, pin: &mut SelectionPin, prepare: impl FnOnce(&SelectedCharacter) -> Option<T>,
    ) -> Option<T> {
        let owner = pin.owner;
        if !self.pins_live(std::slice::from_ref(pin)) { return None; }
        let Some(authority) = self.shared.mainline_authority() else {
            // Legacy ordinary operations keep their current selection; no grant.
            return prepare(&pin.selected);
        };
        if !self.mainline_dispatch.matches_host(&self.shared) { return None; }
        let snapshot = authority.verified_snapshot(owner.player_id, CharacterId(owner.character_id), None)
            .await.ok()??;
        if snapshot.player_id != owner.player_id { return None; }
        let next = SelectedCharacter::from_snapshot(snapshot.clone())?;
        if next.character.character_id != owner.character_id
            || next.clone().into_snapshot(owner.player_id) != snapshot
            || !self.is_growth_only(&pin.selected, &next)
        {
            return None;
        }
        let prepared = prepare(&next)?;
        let sessions = self.shared.account.account_sessions.lock().unwrap();
        if !self.identity.is_active() || sessions.get(&self.account_id()?) != Some(&self.session_id)
            || sessions.get(&owner.player_id) != Some(&owner.session_id)
        {
            return None;
        }
        let mut records = self.shared.account.selections.lock().unwrap();
        if !pin.matches(&records) { return None; }
        if next != *pin.selected {
            if !records.confirm(owner, &pin.selected, |value| {
                value.character.level = next.character.level;
                value.character.exp = next.character.exp;
                value.profession_skill_authorization = next.profession_skill_authorization;
            }) { return None; }
            pin.selected = Arc::clone(records.ready(owner.session_id)?.1);
        }
        Some(prepared)
    }
}
