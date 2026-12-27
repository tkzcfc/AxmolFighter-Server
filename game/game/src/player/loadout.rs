use std::sync::Arc;

use protocol::game::{SelectCharacterResp, SkillSlotsSyncReq, SkillSlotsSyncResp};
use protocol::types::{
    CharacterInfo, CharacterSnapshot, CommitStatus, SelectionResult, SkillSlotInfo,
};
use sqlx::{Postgres, Transaction};
use tracing::warn;

use super::{PlayerSessionDelegate, character::response_fits, failed_commit_status};
use crate::account::{SelectedCharacter, SelectionRef};
use crate::game_shared::GameShared;
use crate::repository::skills::{self, Loadout, WeaponId};
use crate::tables::{ProfessionChange, ProfessionId};

#[cfg(test)]
pub(super) mod tests;

pub(super) enum Edit {
    Slots(Vec<SkillSlotInfo>),
    Profession(ProfessionId),
    Weapon(Option<WeaponId>),
}

#[derive(Debug)]
pub(super) struct Failure {
    pub code: i32,
    pub message: &'static str,
    pub character_id: i64,
    pub status: CommitStatus,
}

impl From<(i32, &'static str)> for Failure {
    fn from((code, message): (i32, &'static str)) -> Self {
        Self {
            code,
            message,
            character_id: 0,
            status: CommitStatus::Rejected,
        }
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        warn!("loadout transaction failed before commit: {error}");
        (-1, "internal server error").into()
    }
}

fn apply_loadout(character: &mut CharacterInfo, confirmed: &Loadout) {
    character.profession_id = confirmed.profession.0;
    character.current_weapon_id = Some(confirmed.weapon.0);
    character.skill_slots.clone_from(&confirmed.slots);
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_skill_slots_sync(
        &self,
        req: SkillSlotsSyncReq,
    ) -> SkillSlotsSyncResp {
        match self
            .write_loadout(
                req.character_id,
                ProfessionId(req.profession_id),
                Edit::Slots(req.slots),
            )
            .await
        {
            Ok(value) => SkillSlotsSyncResp {
                commit_status: CommitStatus::Confirmed.into(),
                character_id: req.character_id,
                profession_id: value.profession.0,
                slots: value.slots,
                ..Default::default()
            },
            Err(error) => SkillSlotsSyncResp {
                code: error.code,
                message: error.message.into(),
                character_id: error.character_id,
                commit_status: error.status.into(),
                ..Default::default()
            },
        }
    }

    /// 三类命令共享账号许可、场景互斥和事务，直到确认或核对结束才允许其他成员带队开局。
    pub(super) async fn write_loadout(
        &self,
        character_id: i64,
        expected: ProfessionId,
        mut edit: Edit,
    ) -> Result<Loadout, Failure> {
        let (owner, selected) = self.write_selection(character_id)?;
        let _transition = self
            .shared
            .account
            .try_begin_transition(&[self.session_id])
            .ok_or((409, "scene transition in progress"))?;
        let battle = &self.shared.domain.battle;
        if battle.session_in_battle(self.session_id)
            || battle.active_battle_for_player(owner.player_id).is_some()
        {
            return Err((405, "player is in battle").into());
        }
        let character = &selected.character;
        if character.profession_id != expected.0 {
            return Err((8, "profession changed; reload character").into());
        }
        if character.current_weapon_id.is_none() {
            return Err((409, "missing current weapon; reload character").into());
        }
        let tables = &self.shared.tables;
        match &mut edit {
            Edit::Slots(slots) => {
                skills::validate_slots(tables, slots).map_err(|err| (err.code(), err.message()))?;
                slots.sort_unstable_by_key(|entry| entry.slot);
            }
            Edit::Weapon(None) => return Err((3, "missing current weapon").into()),
            Edit::Weapon(Some(weapon)) => tables
                .validate_weapon_selection(expected.0, weapon.0)
                .map_err(|_| (3, "invalid weapon selection"))?,
            Edit::Profession(_) => {}
        }
        let original_party = self
            .shared
            .domain
            .party
            .party_for_player(owner.player_id)
            .map(|party| party.party_id);
        let mut tx = self
            .shared
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let confirmed = match self.prepare_loadout(&mut tx, owner, &selected, edit).await {
            Ok(value) => value,
            Err(error) => {
                if let Err(rollback) = tx.rollback().await {
                    warn!("loadout rollback failed before commit: {rollback}");
                }
                return Err(error);
            }
        };
        self.finish_loadout(
            owner,
            &selected,
            original_party,
            confirmed,
            tx.commit().await,
        )
        .await
    }

    async fn prepare_loadout(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        owner: SelectionRef,
        selected: &SelectedCharacter,
        edit: Edit,
    ) -> Result<Loadout, Failure> {
        let current = skills::lock_loadout(tx, owner)
            .await?
            .ok_or((2, "character not found or not owned by this account"))?;
        let tables = &self.shared.tables;
        let original = &selected.character;
        if current.class.0 != original.class_id
            || current.profession.0 != original.profession_id
            || tables
                .validate_profession(current.class, current.profession)
                .is_err()
        {
            return Err((8, "invalid or changed profession").into());
        }
        if original.current_weapon_id != Some(current.weapon.0)
            || tables
                .validate_weapon_selection(current.profession.0, current.weapon.0)
                .is_err()
        {
            let code = if matches!(edit, Edit::Profession(_)) {
                9
            } else {
                409
            };
            return Err((code, "invalid or changed current weapon; reload character").into());
        }
        // 父行可能仍与请求相符，但旧存档的槽位可能残缺，不能借转职或手动保存覆盖。
        if skills::validate_slots(tables, &current.slots).is_err()
            || current.slots != original.skill_slots
        {
            return Err((409, "invalid or changed skill slots; reload character").into());
        }
        let mut target = current.clone();
        match edit {
            Edit::Slots(slots) => target.slots = slots,
            Edit::Weapon(weapon) => target.weapon = weapon.ok_or((3, "missing current weapon"))?,
            Edit::Profession(profession) => {
                let action = tables
                    .profession_change(current.class, current.profession, profession)
                    .map_err(|err| (err.code(), err.message()))?;
                if let ProfessionChange::Replace(slots) = action {
                    tables
                        .validate_weapon_selection(profession.0, current.weapon.0)
                        .map_err(|_| (9, "invalid current weapon for target profession"))?;
                    skills::validate_slots(tables, &slots)
                        .map_err(|err| (err.code(), err.message()))?;
                    target.profession = profession;
                    target.slots = slots;
                }
            }
        }
        // 业务回执只有固定上限的槽位和标量，重新选角还需装入背包和队伍。
        let mut character = original.clone();
        apply_loadout(&mut character, &target);
        let party = GameShared::prepare_selection_party(
            &self.shared.domain.party.party_for_player(owner.player_id),
            owner.player_id,
            owner.character_id,
            character.profession_id,
        )
        .map_err(|_| (409, "party changed during loadout update"))?;
        let preview = SelectCharacterResp {
            result: SelectionResult::Enter.into(),
            snapshot: Some(CharacterSnapshot {
                player_id: owner.player_id,
                character: Some(character),
                inventory: Some(selected.inventory.clone()),
            }),
            party,
            ..Default::default()
        };
        if !response_fits(&preview) {
            return Err((413, "character snapshot exceeds frame size").into());
        }
        Ok(skills::store_loadout(tx, owner, current, target).await?)
    }

    /// 锁内已回读整组。提交应答丢失或选角版本变化时，不得只拿请求里的字段补缓存。
    pub(super) async fn finish_loadout(
        &self,
        owner: SelectionRef,
        selected: &Arc<SelectedCharacter>,
        original_party: Option<u64>,
        confirmed: Loadout,
        commit: Result<(), sqlx::Error>,
    ) -> Result<Loadout, Failure> {
        let (status, message) = match commit {
            Err(error) => {
                warn!("loadout commit failed: {error}");
                if failed_commit_status(&error) == CommitStatus::Rejected {
                    return Err((-1, "loadout transaction rolled back").into());
                }
                (CommitStatus::Unknown, "loadout commit outcome unknown")
            }
            Ok(()) => {
                if self.confirm_loadout(owner, selected, original_party, &confirmed) {
                    return Ok(confirmed);
                }
                (
                    CommitStatus::CommittedNeedsReload,
                    "loadout committed; reload character",
                )
            }
        };
        if self.reconcile_selection(owner).await
            && !self.project_party_profession(owner, original_party)
        {
            self.with_live_selection(owner, |records| records.require_reload(owner));
        }
        Err(Failure {
            code: 409,
            character_id: owner.character_id,
            status,
            message,
        })
    }

    pub(super) fn confirm_loadout(
        &self,
        owner: SelectionRef,
        original: &Arc<SelectedCharacter>,
        original_party: Option<u64>,
        confirmed: &Loadout,
    ) -> bool {
        if !self.confirm_selection(owner, original, |next| {
            apply_loadout(&mut next.character, confirmed)
        }) {
            return false;
        }
        let changed_profession = original.character.profession_id != confirmed.profession.0;
        if changed_profession && !self.project_party_profession(owner, original_party) {
            return false;
        }
        if changed_profession || original.character.current_weapon_id != Some(confirmed.weapon.0) {
            self.notify_town_appearance(owner);
        }
        true
    }
}
