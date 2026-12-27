use std::collections::HashSet;
use std::sync::Arc;

use protocol::game::{FashionWearReq, FashionWearResp, SelectCharacterResp};
use protocol::types::{
    CharacterSnapshot, CommitStatus, FashionInfo, FashionOutfit, SelectionResult, Wardrobe,
};
use sqlx::{Postgres, Transaction};
use tracing::warn;

use crate::account::{SelectedCharacter, SelectionRef};
use crate::mapping::validate_wardrobe;
use crate::player::{PlayerSessionDelegate, character::response_fits, failed_commit_status};
use crate::repository::{
    character::load_fashions,
    fashion::{FirstWear, InstanceId, WearPlan, apply_outfit},
    skills::lock_profession,
};
use crate::tables::{CharacterClassId, GameTables};

#[cfg(test)]
mod pg_tests;
#[cfg(test)]
mod tests;

#[derive(Debug)]
enum Target {
    Owned(InstanceId),
    Config(i32),
}

#[derive(Debug)]
struct Choice {
    position: i32,
    target: Target,
}

fn parse_outfit(outfit: Option<FashionOutfit>) -> Result<Vec<Choice>, &'static str> {
    let mut positions = HashSet::new();
    let mut choices = Vec::new();
    for choice in outfit.ok_or("missing outfit")?.choices {
        if !(0..=10).contains(&choice.position) || !positions.insert(choice.position) {
            return Err("invalid or duplicate fashion position");
        }
        let target = match (choice.instance_id, choice.config_id) {
            (Some(id), None) if id > 0 => Target::Owned(InstanceId(id)),
            (None, Some(id)) if id > 0 => Target::Config(id),
            _ => return Err("expected exactly one positive fashion instance or config id"),
        };
        choices.push(Choice {
            position: choice.position,
            target,
        });
    }
    Ok(choices)
}

/// 只在已锁定角色的完整衣橱中解析。不根据当前穿戴、排序或配置号猜测实例。
fn resolve_outfit(
    tables: &GameTables,
    class: CharacterClassId,
    owned: &[FashionInfo],
    choices: Vec<Choice>,
) -> Result<WearPlan, &'static str> {
    let mut plan = WearPlan::default();
    for Choice { position, target } in choices {
        let item = match target {
            Target::Owned(id) => owned
                .iter()
                .find(|item| item.id == id.0)
                .ok_or("fashion instance is not owned")?,
            Target::Config(config_id) => {
                let mut matching = owned.iter().filter(|item| item.config_id == config_id);
                let Some(item) = matching.next() else {
                    if tables.fashion_position(class, config_id) != Some(position)
                        || !tables.allows_first_wear(class, config_id)
                    {
                        return Err("fashion is not available for first wear at this position");
                    }
                    plan.create.push(FirstWear {
                        config_id,
                        position,
                    });
                    continue;
                };
                if matching.next().is_some() {
                    return Err("ambiguous fashion config; choose an instance");
                }
                item
            }
        };
        if item.position != position {
            return Err("fashion position mismatch");
        }
        plan.wear.insert(InstanceId(item.id));
    }
    Ok(plan)
}

fn rejected(code: i32, message: &str) -> FashionWearResp {
    FashionWearResp {
        code,
        message: message.into(),
        commit_status: CommitStatus::Rejected.into(),
        ..Default::default()
    }
}

fn storage_error(error: sqlx::Error) -> FashionWearResp {
    warn!("fashion wear transaction failed before commit: {error}");
    rejected(-1, "internal server error")
}

/// 完整选角响应比只读快照还多一个选择结果，换装后仍须能重读和正常选角。
fn prepare_confirmation(
    expected: SelectionRef,
    selected: &SelectedCharacter,
    fashions: Vec<FashionInfo>,
) -> Result<FashionWearResp, FashionWearResp> {
    let mut inventory = selected.inventory.clone();
    inventory.fashions.clone_from(&fashions);
    let select = SelectCharacterResp {
        snapshot: Some(CharacterSnapshot {
            player_id: expected.player_id,
            character: Some(selected.character.clone()),
            inventory: Some(inventory),
        }),
        result: SelectionResult::Enter.into(),
        ..Default::default()
    };
    let response = FashionWearResp {
        character_id: expected.character_id,
        wardrobe: Some(Wardrobe { fashions }),
        commit_status: CommitStatus::Confirmed.into(),
        ..Default::default()
    };
    if !response_fits(&response) || !response_fits(&select) {
        return Err(rejected(413, "wardrobe exceeds the packet size limit"));
    }
    Ok(response)
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_fashion_wear(&self, req: FashionWearReq) -> FashionWearResp {
        let Some(player_id) = self
            .account_id()
            .filter(|&id| self.live_on_this_session(id))
        else {
            return rejected(401, "please log in first");
        };
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            // 尚未开始事务，切换结束后可手动重试原方案。角色类型失配才需重新选角。
            return rejected(-1, "scene transition in progress");
        };
        let Some((expected, selected)) = self.ready_selection() else {
            return rejected(2, "please select character first");
        };
        if expected.character_id != req.character_id {
            return rejected(2, "selected character mismatch");
        }
        let battle = &self.shared.domain.battle;
        if battle.session_in_battle(self.session_id)
            || battle.active_battle_for_player(player_id).is_some()
        {
            return rejected(405, "player is in battle");
        }
        let choices = match parse_outfit(req.outfit) {
            Ok(choices) => choices,
            Err(message) => return rejected(3, message),
        };
        let mut tx = match self
            .shared
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await
        {
            Ok(tx) => tx,
            Err(error) => return storage_error(error),
        };
        let prepared = match self
            .prepare_fashion_wear(&mut tx, expected, &selected, choices)
            .await
        {
            Ok(response) => response,
            Err(response) => {
                if let Err(error) = tx.rollback().await {
                    warn!("fashion wear rollback failed before commit: {error}");
                }
                return response;
            }
        };
        self.finish_fashion_wear(expected, &selected, prepared, tx.commit().await)
            .await
    }

    async fn prepare_fashion_wear(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        expected: SelectionRef,
        selected: &SelectedCharacter,
        choices: Vec<Choice>,
    ) -> Result<FashionWearResp, FashionWearResp> {
        let character_id = expected.character_id;
        let current = lock_profession(tx, character_id, expected.player_id)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| rejected(2, "character not found or not owned by this account"))?;
        let class = CharacterClassId(current.class_id);
        let tables = &self.shared.tables;
        if current.class_id != selected.character.class_id || !tables.creation_enabled(class) {
            return Err(rejected(409, "character class changed; reload character"));
        }
        let owned = load_fashions(tx, character_id)
            .await
            .map_err(storage_error)?;
        validate_wardrobe(tables, class, &owned).map_err(storage_error)?;
        let plan = resolve_outfit(tables, class, &owned, choices)
            .map_err(|message| rejected(3, message))?;
        let confirmed = apply_outfit(tx, character_id, owned, plan)
            .await
            .map_err(storage_error)?;
        validate_wardrobe(tables, class, &confirmed).map_err(storage_error)?;
        prepare_confirmation(expected, selected, confirmed)
    }

    /// 账号许可持续到此处结束，失去提交应答或缓存版本失配时只核对，不重发写入。
    async fn finish_fashion_wear(
        &self,
        expected: SelectionRef,
        selected: &Arc<SelectedCharacter>,
        prepared: FashionWearResp,
        commit: Result<(), sqlx::Error>,
    ) -> FashionWearResp {
        let (status, message) = match commit {
            Err(error) => {
                warn!("fashion wear commit failed: {error}");
                if failed_commit_status(&error) == CommitStatus::Rejected {
                    return rejected(-1, "fashion wear transaction rolled back");
                }
                (CommitStatus::Unknown, "fashion wear commit outcome unknown")
            }
            Ok(()) => {
                let wardrobe = prepared
                    .wardrobe
                    .as_ref()
                    .expect("prepared wear has a wardrobe");
                if self.confirm_selection(expected, selected, |next| {
                    next.inventory.fashions.clone_from(&wardrobe.fashions);
                }) {
                    self.notify_town_appearance(expected);
                    return prepared;
                }
                (
                    CommitStatus::CommittedNeedsReload,
                    "fashion wear committed; reload character",
                )
            }
        };
        self.reconcile_selection(expected).await;
        FashionWearResp {
            code: 409,
            character_id: expected.character_id,
            message: message.into(),
            commit_status: status.into(),
            wardrobe: None,
        }
    }
}
