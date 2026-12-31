use protocol::types::{CommitStatus, PrologueFinishReason, PrologueState, PrologueStatus};
use sqlx::{Postgres, Transaction};

use super::PlayerSessionDelegate;
use crate::account::SelectionRef;
use crate::player::failed_commit_status;
use crate::repository::character::{self, SummaryRow};
use crate::tables::CharacterClassId;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProloguePresetId(i32);

impl ProloguePresetId {
    pub(crate) fn new(id: i32) -> Option<Self> {
        (id > 0).then_some(Self(id))
    }

    pub(crate) fn get(self) -> i32 {
        self.0
    }
}

/// 由服务端已校验的配置和发布开关决定，不能从创角请求构造。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CreationPolicy {
    Disabled,
    EnabledFor {
        class: CharacterClassId,
        preset_id: ProloguePresetId,
    },
}

impl CreationPolicy {
    fn preset_for(self, created_class: CharacterClassId) -> Option<ProloguePresetId> {
        match self {
            Self::EnabledFor { class, preset_id } if class == created_class => Some(preset_id),
            Self::Disabled | Self::EnabledFor { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrologueMark {
    NotApplicable,
    Pending { preset_id: ProloguePresetId },
    Finished(PrologueTerminal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrologueTerminal {
    Completed,
    Skipped,
}

impl PrologueTerminal {
    pub(crate) fn from_wire(reason: i32) -> Option<Self> {
        match PrologueFinishReason::try_from(reason).ok()? {
            PrologueFinishReason::Completed => Some(Self::Completed),
            PrologueFinishReason::Skipped => Some(Self::Skipped),
            PrologueFinishReason::Unspecified => None,
        }
    }

    pub(crate) fn wire(self) -> i32 {
        match self {
            Self::Completed => PrologueFinishReason::Completed.into(),
            Self::Skipped => PrologueFinishReason::Skipped.into(),
        }
    }

    fn stored_state(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Skipped => "skipped",
        }
    }
}

impl PrologueMark {
    pub(crate) fn from_wire(value: &PrologueState) -> Option<Self> {
        match (
            PrologueStatus::try_from(value.status).ok()?,
            value.preset_id,
            value.finish_reason,
        ) {
            (PrologueStatus::NotApplicable, None, None) => Some(Self::NotApplicable),
            (PrologueStatus::Pending, Some(id), None) => {
                Some(Self::Pending {
                    preset_id: ProloguePresetId::new(id)?,
                })
            }
            (PrologueStatus::Finished, None, Some(reason)) => {
                Some(Self::Finished(PrologueTerminal::from_wire(reason)?))
            }
            _ => None,
        }
    }

    fn from_stored_row(state: Option<&str>, preset_id: Option<i32>) -> Result<Self, sqlx::Error> {
        if state.is_none() && preset_id.is_none() {
            return Ok(Self::NotApplicable);
        }
        let preset_id = preset_id.and_then(ProloguePresetId::new).ok_or_else(|| {
            sqlx::Error::Protocol("invalid stored prologue preset id".into())
        })?;
        match state {
            Some("pending") => Ok(Self::Pending { preset_id }),
            Some("completed") => Ok(Self::Finished(PrologueTerminal::Completed)),
            Some("skipped") => Ok(Self::Finished(PrologueTerminal::Skipped)),
            _ => Err(sqlx::Error::Protocol("invalid stored prologue state".into())),
        }
    }
}

impl From<PrologueMark> for PrologueState {
    fn from(mark: PrologueMark) -> Self {
        let (status, preset_id, finish_reason) = match mark {
            PrologueMark::NotApplicable => (PrologueStatus::NotApplicable, None, None),
            PrologueMark::Pending { preset_id } => {
                (PrologueStatus::Pending, Some(preset_id.get()), None)
            }
            PrologueMark::Finished(terminal) => (PrologueStatus::Finished, None, Some(terminal.wire())),
        };
        Self {
            status: status.into(),
            preset_id,
            finish_reason,
        }
    }
}

pub(super) async fn insert_pending_for_creation(
    tx: &mut Transaction<'_, Postgres>,
    created: &SummaryRow,
    policy: CreationPolicy,
) -> Result<(), sqlx::Error> {
    if let Some(preset_id) = policy.preset_for(CharacterClassId(created.class_id)) {
        sqlx::query(
            "INSERT INTO character_prologue (character_id, preset_id, state) VALUES ($1, $2, 'pending')",
        )
        .bind(created.id)
        .bind(preset_id.get())
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// 快照装载应在同一事务取得所属角色父行锁后调用。不属于该账号时返回 RowNotFound，
/// 仅所属角色缺少序章行才表示 NotApplicable。读取从不补写或重新选预设；开始体验时
/// 必须解析此 ID 对应的配置，缺失则拒绝本局。
pub(crate) async fn load_mark(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
    character_id: i64,
) -> Result<PrologueMark, sqlx::Error> {
    let (state, preset_id) = sqlx::query_as::<_, (Option<String>, Option<i32>)>(
        "SELECT p.state, p.preset_id FROM characters AS c LEFT JOIN character_prologue AS p \
         ON p.character_id = c.id WHERE c.player_id = $1 AND c.id = $2",
    )
    .bind(player_id)
    .bind(character_id)
    .fetch_one(&mut **tx)
    .await?;
    PrologueMark::from_stored_row(state.as_deref(), preset_id)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PrologueReceipt {
    pub(crate) player_id: i64,
    pub(crate) character_id: i64,
    pub(crate) terminal: PrologueTerminal,
    pub(crate) commit_status: CommitStatus,
}

#[derive(Debug)]
pub(crate) enum PrologueFinishError {
    InactiveSession,
    CharacterNotOwned,
    NotApplicable,
    SelectionChanged,
    TransitionBusy,
    ActiveBattle,
    Storage(sqlx::Error),
    CommitFailed {
        status: CommitStatus,
        error: sqlx::Error,
    },
}

impl From<sqlx::Error> for PrologueFinishError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error)
    }
}

impl PlayerSessionDelegate {
    /// 内部持久化入口。调用方负责资格校验，传入请求受理时捕获的选角身份；没有身份只能核对
    /// 已提交的事实。角色是幂等键，首次终态获胜。回执只描述原角色，绝不能直接当作当前快照；
    /// 将来发布投影时仍须在原选角身份和原快照版本下比较并提交。
    pub(crate) async fn finish_prologue_tx(
        &self,
        character_id: i64,
        original: Option<SelectionRef>,
        requested: PrologueTerminal,
    ) -> Result<PrologueReceipt, PrologueFinishError> {
        let player_id = self
            .account_id()
            .ok_or(PrologueFinishError::InactiveSession)?;
        let live = || self.account_id() == Some(player_id) && self.live_on_this_session(player_id);
        if !live() {
            return Err(PrologueFinishError::InactiveSession);
        }
        if character_id <= 0
            || original
                .is_some_and(|key| key.player_id != player_id || key.character_id != character_id)
        {
            return Err(PrologueFinishError::CharacterNotOwned);
        }
        let mut tx = self
            .shared
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        if !character::lock_character(&mut tx, player_id, character_id).await? {
            return Err(PrologueFinishError::CharacterNotOwned);
        }
        let mark = load_mark(&mut tx, player_id, character_id).await?;
        if !live() {
            return Err(PrologueFinishError::InactiveSession);
        }
        let _transition = self
            .shared
            .account
            .try_begin_transition(&[self.session_id])
            .ok_or(PrologueFinishError::TransitionBusy)?;
        if !live() {
            return Err(PrologueFinishError::InactiveSession);
        }
        if self.prologue_battle_active(player_id) {
            return Err(PrologueFinishError::ActiveBattle);
        }
        let receipt = |terminal, commit_status| PrologueReceipt {
            player_id,
            character_id,
            terminal,
            commit_status,
        };
        match mark {
            PrologueMark::NotApplicable => return Err(PrologueFinishError::NotApplicable),
            PrologueMark::Finished(terminal) => {
                // 该事实已经持久化，不再执行写入或尝试发布到当前选角。
                return Ok(receipt(terminal, CommitStatus::Confirmed));
            }
            PrologueMark::Pending { .. } => {}
        }

        let original = original.ok_or(PrologueFinishError::SelectionChanged)?;
        let current = || self.ready_selection().is_some_and(|(key, _)| key == original);
        if !current() {
            return Err(PrologueFinishError::SelectionChanged);
        }
        sqlx::query_scalar::<_, i64>(
            "UPDATE character_prologue AS p SET state = $3 FROM characters AS c \
             WHERE c.id = p.character_id AND c.player_id = $1 AND c.id = $2 \
               AND p.state = 'pending' RETURNING p.character_id",
        )
        .bind(player_id)
        .bind(character_id)
        .bind(requested.stored_state())
        .fetch_one(&mut *tx)
        .await?;
        if !current() {
            return Err(PrologueFinishError::SelectionChanged);
        }
        if self.prologue_battle_active(player_id) {
            return Err(PrologueFinishError::ActiveBattle);
        }
        tx.commit()
            .await
            .map_err(|error| PrologueFinishError::CommitFailed {
                status: failed_commit_status(&error),
                error,
            })?;
        let status = if current() {
            CommitStatus::Confirmed
        } else {
            CommitStatus::CommittedNeedsReload
        };
        Ok(receipt(requested, status))
    }

    pub(in crate::player::character) fn prologue_battle_active(&self, player_id: i64) -> bool {
        let battle = &self.shared.domain.battle;
        battle.session_in_battle(self.session_id)
            || battle.active_battle_for_player(player_id).is_some()
    }
}
