use std::collections::HashMap;
use std::sync::Arc;

use protocol::types::{CharacterInfo, CharacterSnapshot, InventoryInfo, ProfessionSkillAuthorization};

use super::AccountRuntime;
use crate::player::character::prologue::PrologueMark;
use crate::repository::skills::valid_authorization_shape;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelectionRevision(u64);

/// 只在一次选角期间有效。确认某一域或重读不会签发新的选角身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectionRef {
    pub(crate) player_id: i64,
    pub(crate) session_id: u32,
    pub(crate) character_id: i64,
    revision: SelectionRevision,
}

/// 背包和角色事实共用一次发布。读者可跨 await 持有旧值，提交必须复核原身份和版本。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SelectedCharacter {
    pub(crate) character: CharacterInfo,
    pub(crate) inventory: InventoryInfo,
    pub(crate) prologue: PrologueMark,
    pub(crate) profession_skill_authorization: ProfessionSkillAuthorization,
}

impl SelectedCharacter {
    pub(crate) fn from_snapshot(snapshot: CharacterSnapshot) -> Option<Self> {
        let character = snapshot.character?;
        let authorization = snapshot.profession_skill_authorization?;
        if snapshot.player_id <= 0
            || character.character_id <= 0
            || character.current_weapon_id.is_none()
            || character.active_pet_id.is_none()
            || !valid_authorization_shape(&authorization)
        {
            return None;
        }
        Some(Self {
            character,
            inventory: snapshot.inventory?,
            prologue: snapshot.prologue.as_ref().and_then(PrologueMark::from_wire)?,
            profession_skill_authorization: authorization,
        })
    }

    pub(crate) fn into_snapshot(self, player_id: i64) -> CharacterSnapshot {
        CharacterSnapshot {
            player_id,
            character: Some(self.character),
            inventory: Some(self.inventory),
            prologue: Some(self.prologue.into()),
            profession_skill_authorization: Some(self.profession_skill_authorization),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(character: CharacterInfo) -> Self {
        Self {
            character,
            inventory: InventoryInfo::default(),
            prologue: PrologueMark::NotApplicable,
            profession_skill_authorization: ProfessionSkillAuthorization::default(),
        }
    }
}

enum SelectionState {
    Ready(Arc<SelectedCharacter>),
    NeedsReload,
}

struct Record {
    identity: SelectionRef,
    state: SelectionState,
}

/// 所有复合提交最后获取此锁，不从锁内回调会话、队籍、城镇或战斗索引。
#[derive(Default)]
pub(crate) struct Selections {
    last_revision: u64,
    by_session: HashMap<u32, Record>,
}

impl Selections {
    fn replace(&mut self, session_id: u32, player_id: i64, next: SelectedCharacter) -> bool {
        let Some(revision) = self.last_revision.checked_add(1) else {
            return false;
        };
        self.last_revision = revision;
        let identity = SelectionRef {
            session_id,
            player_id,
            character_id: next.character.character_id,
            revision: SelectionRevision(revision),
        };
        self.by_session.insert(
            session_id,
            Record {
                identity,
                state: SelectionState::Ready(Arc::new(next)),
            },
        );
        true
    }

    pub(crate) fn identity(&self, session_id: u32) -> Option<SelectionRef> {
        self.by_session
            .get(&session_id)
            .map(|record| record.identity)
    }

    pub(crate) fn ready(&self, session_id: u32) -> Option<(SelectionRef, &Arc<SelectedCharacter>)> {
        let record = self.by_session.get(&session_id)?;
        match &record.state {
            SelectionState::Ready(value) => Some((record.identity, value)),
            SelectionState::NeedsReload => None,
        }
    }

    fn matching(&mut self, expected: SelectionRef) -> Option<&mut Record> {
        self.by_session
            .get_mut(&expected.session_id)
            .filter(|record| record.identity == expected)
    }

    pub(crate) fn confirm(
        &mut self,
        expected: SelectionRef,
        original: &Arc<SelectedCharacter>,
        update: impl FnOnce(&mut SelectedCharacter),
    ) -> bool {
        let Some(record) = self.matching(expected) else {
            return false;
        };
        let SelectionState::Ready(current) = &record.state else {
            return false;
        };
        if !Arc::ptr_eq(current, original) {
            return false;
        }
        let mut next = (**current).clone();
        update(&mut next);
        if next.character.character_id != expected.character_id {
            return false;
        }
        record.state = SelectionState::Ready(Arc::new(next));
        true
    }

    pub(crate) fn require_reload(&mut self, expected: SelectionRef) -> bool {
        let Some(record) = self.matching(expected) else {
            return false;
        };
        if !matches!(record.state, SelectionState::Ready(_)) {
            return false;
        }
        record.state = SelectionState::NeedsReload;
        true
    }

    pub(crate) fn restore(&mut self, expected: SelectionRef, snapshot: CharacterSnapshot) -> bool {
        let Some(record) = self.matching(expected) else {
            return false;
        };
        if !matches!(record.state, SelectionState::NeedsReload)
            || snapshot.player_id != expected.player_id
        {
            return false;
        }
        let Some(next) = SelectedCharacter::from_snapshot(snapshot) else {
            return false;
        };
        if next.character.character_id != expected.character_id {
            return false;
        }
        record.state = SelectionState::Ready(Arc::new(next));
        true
    }
}

impl AccountRuntime {
    /// 调用方已核实登录、队籍和场次并保持这些锁至本次同步提交结束。
    pub(crate) fn commit_selection_locked(
        &self,
        session_id: u32,
        expected: Option<SelectionRef>,
        next: CharacterSnapshot,
    ) -> bool {
        let player_id = next.player_id;
        let Some(next) = SelectedCharacter::from_snapshot(next) else {
            return false;
        };
        let mut selections = self.selections.lock().unwrap();
        match (expected, selections.by_session.get(&session_id)) {
            (None, None) => {}
            (Some(previous), Some(record))
                if record.identity == previous
                    && previous.player_id == player_id
                    && matches!(record.state, SelectionState::Ready(_)) => {}
            _ => return false,
        }
        selections.replace(session_id, player_id, next)
    }

    pub(crate) fn selection_ref_for_session(&self, session_id: u32) -> Option<SelectionRef> {
        self.selections.lock().unwrap().identity(session_id)
    }

    pub(crate) fn ready_selection_ref_for_session(&self, session_id: u32) -> Option<SelectionRef> {
        self.selections
            .lock()
            .unwrap()
            .ready(session_id)
            .map(|(identity, _)| identity)
    }

    pub(crate) fn character_for_session(&self, session_id: u32) -> Option<Arc<SelectedCharacter>> {
        self.selections
            .lock()
            .unwrap()
            .ready(session_id)
            .map(|(_, value)| Arc::clone(value))
    }

    pub(crate) fn clear_selection(&self, session_id: u32) {
        self.selections
            .lock()
            .unwrap()
            .by_session
            .remove(&session_id);
    }

    pub(crate) fn clear_selections(&self) {
        // 网关断线会释放会话号，旧请求仍可能持有相同的玩家和角色编号。
        self.selections.lock().unwrap().by_session.clear();
    }

    #[cfg(test)]
    pub(crate) fn seed_selection_for_test(
        &self,
        player_id: i64,
        session_id: u32,
        next: SelectedCharacter,
    ) {
        assert!(
            self.selections
                .lock()
                .unwrap()
                .replace(session_id, player_id, next)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> CharacterSnapshot {
        CharacterSnapshot {
            player_id: 9,
            character: Some(CharacterInfo {
                character_id: 11,
                current_weapon_id: Some(0),
                active_pet_id: Some(0),
                ..Default::default()
            }),
            inventory: Some(InventoryInfo::default()),
            prologue: Some(PrologueMark::NotApplicable.into()),
            profession_skill_authorization: Some(ProfessionSkillAuthorization::default()),
        }
    }

    #[test]
    fn selection_requires_an_explicit_canonical_skill_authorization() {
        let mut loaded = snapshot();
        loaded.profession_skill_authorization = None;
        assert!(SelectedCharacter::from_snapshot(loaded.clone()).is_none());
        for ids in [vec![0], vec![2, 2], vec![2, 1]] {
            loaded.profession_skill_authorization = Some(ProfessionSkillAuthorization {
                confirmed_rule_ids: ids,
            });
            assert!(SelectedCharacter::from_snapshot(loaded.clone()).is_none());
        }
        loaded.profession_skill_authorization = Some(ProfessionSkillAuthorization::default());
        assert!(SelectedCharacter::from_snapshot(loaded).is_some());
    }

    #[test]
    fn selection_rejects_missing_or_malformed_prologue_and_keeps_frozen_preset() {
        use crate::player::character::prologue::ProloguePresetId;
        use protocol::types::{PrologueState, PrologueStatus};

        let mut loaded = snapshot();
        loaded.prologue = None;
        assert!(SelectedCharacter::from_snapshot(loaded.clone()).is_none());
        for state in [
            PrologueState::default(),
            PrologueState { status: 99, preset_id: None, finish_reason: None },
            PrologueState { status: PrologueStatus::NotApplicable.into(), preset_id: Some(73), finish_reason: None },
            PrologueState { status: PrologueStatus::Pending.into(), preset_id: Some(0), finish_reason: None },
            PrologueState { status: PrologueStatus::Finished.into(), preset_id: None, finish_reason: Some(0) },
        ] {
            loaded.prologue = Some(state);
            assert!(SelectedCharacter::from_snapshot(loaded.clone()).is_none());
        }
        let mark = PrologueMark::Pending { preset_id: ProloguePresetId::new(73).unwrap() };
        loaded.prologue = Some(mark.into());
        let mut selected = SelectedCharacter::from_snapshot(loaded).unwrap();
        selected.character.profession_id = 12;
        assert_eq!(selected.into_snapshot(9).prologue, Some(mark.into()));
    }

    #[test]
    fn stale_reselection_and_gateway_reuse_cannot_restore_old_ownership() {
        let account = AccountRuntime::new();
        assert!(account.commit_selection_locked(3, None, snapshot()));
        let original = account.ready_selection_ref_for_session(3).unwrap();
        let old = account.character_for_session(3).unwrap();
        assert!(!account.commit_selection_locked(3, None, snapshot()));
        let mut invalid = snapshot();
        invalid.character.as_mut().unwrap().active_pet_id = None;
        assert!(!account.commit_selection_locked(3, Some(original), invalid));
        assert!(Arc::ptr_eq(
            &account.character_for_session(3).unwrap(),
            &old
        ));
        assert!(account.commit_selection_locked(3, Some(original), snapshot()));
        assert_ne!(account.ready_selection_ref_for_session(3), Some(original));
        account.clear_selections();
        assert!(account.commit_selection_locked(3, None, snapshot()));
        let mut records = account.selections.lock().unwrap();
        assert!(!records.require_reload(original));
        assert!(!records.confirm(original, &old, |_| panic!("stale confirmation")));
        assert!(!records.restore(original, snapshot()));
        assert_ne!(records.ready(3).unwrap().0, original);
    }

    #[test]
    fn pending_record_has_only_identity_until_matching_write_reconciliation() {
        let account = AccountRuntime::new();
        assert!(account.commit_selection_locked(3, None, snapshot()));
        let identity = account.ready_selection_ref_for_session(3).unwrap();
        let old = account.character_for_session(3).unwrap();
        assert!(account.selections.lock().unwrap().require_reload(identity));
        assert_eq!(account.selection_ref_for_session(3), Some(identity));
        assert!(account.ready_selection_ref_for_session(3).is_none());
        assert!(account.character_for_session(3).is_none());
        assert!(!account.commit_selection_locked(3, None, snapshot()));
        assert!(!account.commit_selection_locked(3, Some(identity), snapshot()));
        let mut records = account.selections.lock().unwrap();
        assert!(!records.confirm(identity, &old, |_| panic!("pending confirmation")));
        let mut invalid = snapshot();
        invalid.player_id = 10;
        assert!(!records.restore(identity, invalid));
        let mut invalid = snapshot();
        invalid.character.as_mut().unwrap().character_id = 12;
        assert!(!records.restore(identity, invalid));
        let mut invalid = snapshot();
        invalid.inventory = None;
        assert!(!records.restore(identity, invalid));
        assert!(records.ready(3).is_none());
        assert!(records.restore(identity, snapshot()));
        assert!(!records.restore(identity, snapshot()));
        let (restored, current) = records.ready(3).unwrap();
        assert_eq!(restored, identity);
        assert!(!Arc::ptr_eq(current, &old));
    }
}
