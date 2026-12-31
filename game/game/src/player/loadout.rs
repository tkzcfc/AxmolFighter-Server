use std::sync::Arc;

use protocol::game::{SkillSlotsSyncReq, SkillSlotsSyncResp};
use protocol::types::{CharacterInfo, CommitStatus, SkillSlotInfo};
use sqlx::{Postgres, Transaction};
use tracing::warn;

use super::{CommitMessages, PlayerSessionDelegate, SelectionPin};
use crate::account::{SelectedCharacter, SelectionRef};
use crate::repository::skills::{self, Loadout, WeaponId};
use crate::tables::{GameTables, ProfessionChange, ProfessionId};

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

fn apply_loadout(tables: &GameTables, selected: &mut SelectedCharacter, confirmed: &Loadout) {
    selected.character.profession_id = confirmed.profession.0;
    selected.character.current_weapon_id = Some(confirmed.weapon.0);
    selected.character.skill_slots.clone_from(&confirmed.slots);
    selected.profession_skill_authorization =
        skills::confirmed_authorization(tables, &confirmed.qualification());
}

// 即使请求只改一个字段，也要确认旧装配整组仍合法。零行和残缺技能栏都不能借写入补档。
fn matches_selection(tables: &GameTables, saved: &Loadout, selected: &CharacterInfo) -> bool {
    saved.class.0 == selected.class_id
        && saved.profession.0 == selected.profession_id
        && Some(saved.weapon.0) == selected.current_weapon_id
        && saved.slots == selected.skill_slots
        && tables
            .validate_profession(saved.class, saved.profession)
            .is_ok()
        && tables
            .validate_weapon_selection(saved.profession.0, saved.weapon.0)
            .is_ok()
        && skills::validate_slots(tables, &saved.slots).is_ok()
}

fn prepare_target(tables: &GameTables, current: &Loadout, edit: Edit) -> Result<Loadout, Failure> {
    let mut target = current.clone();
    let (denied_code, denied_message) = match edit {
        Edit::Slots(slots) => {
            target.slots = slots;
            (5, "invalid or unauthorized skill leaf")
        }
        Edit::Weapon(weapon) => {
            target.weapon = weapon.ok_or((3, "missing current weapon"))?;
            (3, "invalid or unauthorized weapon")
        }
        Edit::Profession(profession) => {
            let action = tables
                .profession_change(current.class, current.profession, profession)
                .map_err(|err| (err.code(), err.message()))?;
            if matches!(
                tables.check_profession_skill_branch(&current.qualification(), profession),
                Some(Err(_))
            ) {
                return Err((10, "target profession requirements are not met").into());
            }
            if let ProfessionChange::Replace(slots) = action {
                target.profession = profession;
                target.slots = slots;
                tables.validate_authorized_weapon(&target.qualification(), target.weapon.0)
                    .map_err(|_| (9, "invalid current weapon for target profession"))?;
                skills::validate_slots(tables, &target.slots)
                    .map_err(|err| (err.code(), err.message()))?;
            }
            (6, "invalid authorized loadout for target profession")
        }
    };
    tables.validate_authorized_character_loadout(&target.qualification(), &target.slots, target.weapon.0)
        .map_err(|_| (denied_code, denied_message))?;
    Ok(target)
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
        if character.current_weapon_id.is_none() {
            return Err(self.reject_stale_loadout(owner, &selected));
        }
        // No transaction or row lock while waiting on the independent service.
        let mut pin = SelectionPin { owner, selected };
        self.refresh_growth(&mut pin, |_| Some(())).await
            .ok_or((409, "character growth could not be verified"))?;
        let selected = pin.selected;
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

    /// 原档失效时没有写入，也不能继续凭旧装配入战。只封闭原选角，重登选角后重新发布快照。
    fn reject_stale_loadout(&self, owner: SelectionRef, selected: &Arc<SelectedCharacter>) -> Failure {
        if !self.with_live_selection(owner, |records| {
            records.ready(owner.session_id).is_some_and(|(id, live)| id == owner && Arc::ptr_eq(live, selected))
                && records.require_reload(owner)
        }) {
            return (409, "selection changed during loadout edit").into();
        }
        (
            412,
            "loadout is no longer valid; sign in again and select a character",
        )
            .into()
    }

    async fn prepare_loadout(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        owner: SelectionRef,
        selected: &Arc<SelectedCharacter>,
        edit: Edit,
    ) -> Result<Loadout, Failure> {
        let saved = skills::lock_loadout(tx, owner).await?;
        let (current, target) = self.check_locked_loadout(owner, selected, saved, edit)?;
        Ok(skills::store_loadout(tx, owner, current, target).await?)
    }

    fn check_locked_loadout(
        &self, owner: SelectionRef, selected: &Arc<SelectedCharacter>, saved: Option<Loadout>, edit: Edit,
    ) -> Result<(Loadout, Loadout), Failure> {
        let tables = &self.shared.tables;
        let original = &selected.character;
        if !self.with_live_selection(owner, |records| {
            records.ready(owner.session_id).is_some_and(|(id, live)| id == owner && Arc::ptr_eq(live, selected))
        }) {
            return Err((409, "selection changed during loadout edit").into());
        }
        let current = saved.filter(|saved| matches_selection(tables, saved, original))
            .ok_or_else(|| self.reject_stale_loadout(owner, selected))?;
        // A settlement can win between independent readback and the row lock.
        // Roll back before any retry; the SQL level is not publication evidence.
        if current.level != original.level && self.shared.mainline_authority().is_some() {
            return Err((409, "character growth changed; retry loadout edit").into());
        }
        let publishes_authorization = matches!(&edit, Edit::Profession(_));
        // Preserve the target gate's explicit rejection even if its installed
        // loadout also needs reconciliation (e.g. an idempotent retry).
        let target = match prepare_target(tables, &current, edit) {
            Err(error) if error.code == 10 => return Err(error),
            result => result,
        };
        if tables
            .validate_authorized_character_loadout(
                &current.qualification(),
                &current.slots,
                current.weapon.0,
            )
            .is_err()
        {
            return Err(self.reject_stale_loadout(owner, selected));
        }
        let target = target?;
        // 授权和等级必须在同一个确认快照内；装配写入不能替养成域补发等级。
        // 仅转职回包携带授权。保存其他装配时不能只在服务端缓存确认新授权。
        if target.level != original.level
            || (!publishes_authorization
                && skills::confirmed_authorization(tables, &target.qualification())
                    != selected.profession_skill_authorization)
        {
            return Err(self.reject_stale_loadout(owner, selected));
        }
        self.validate_selection_after_write(owner, selected, |next| {
            apply_loadout(tables, next, &target);
        })?;
        Ok((current, target))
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
        self.finish_character_write(
            owner,
            commit,
            CommitMessages {
                operation: "loadout",
                rolled_back: "loadout transaction rolled back",
                unknown: "loadout commit outcome unknown",
                needs_reload: "loadout committed; reload character",
            },
            || self.confirm_loadout(owner, selected, original_party, &confirmed),
            || {
                self.notify_town_appearance(owner);
                if !self.project_party_profession(owner, original_party) {
                    self.with_live_selection(owner, |records| records.require_reload(owner));
                }
            },
        )
        .await
        .map_err(|error| Failure {
            code: error.code,
            character_id: error.character_id(owner.character_id),
            status: error.status,
            message: error.message,
        })?;
        Ok(confirmed)
    }

    pub(super) fn confirm_loadout(
        &self,
        owner: SelectionRef,
        original: &Arc<SelectedCharacter>,
        original_party: Option<u64>,
        confirmed: &Loadout,
    ) -> bool {
        if !self.confirm_selection(owner, original, |next| {
            apply_loadout(&self.shared.tables, next, confirmed)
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
