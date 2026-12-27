use protocol::game::{PetSyncReq, PetSyncResp};
use protocol::types::{CommitStatus, PetInfo};

use super::{PlayerSessionDelegate, WriteFailure, response_fits, snapshot_fits};
use crate::repository::pets;
use crate::tables::GameTables;

#[cfg(test)]
mod tests;

fn invalid(message: &'static str) -> WriteFailure {
    WriteFailure::reject(3, message)
}

fn validate_request(tables: &GameTables, req: &mut PetSyncReq) -> Result<(), WriteFailure> {
    if req.targets.is_empty() && req.target_active_pet_id.is_none() {
        return Err(invalid("missing pet targets"));
    }
    if let Some(id) = req.target_active_pet_id
        && id != 0
        && !tables.known_pet(id)
    {
        return Err(invalid("unknown active pet"));
    }
    req.targets.sort_unstable_by_key(|target| target.config_id);
    let mut previous = None;
    for target in &req.targets {
        if target.config_id <= 0 {
            return Err(invalid("pet config_id must be positive"));
        }
        if previous == Some(target.config_id) {
            return Err(invalid("duplicate pet config_id"));
        }
        previous = Some(target.config_id);
        if target.level.is_none() && target.star.is_none() {
            return Err(invalid("missing pet level and star"));
        }
        if !tables.known_pet(target.config_id) {
            return Err(invalid("unknown pet config_id"));
        }
    }
    Ok(())
}

struct PetUpdate {
    all: Vec<PetInfo>,
    changed: Vec<PetInfo>,
    confirmed: Vec<PetInfo>,
    active: i32,
}

/// 只在已锁定角色的持有行上合并；省略字段不能从客户端副本或初始值补出。
fn merge_targets(
    tables: &GameTables,
    req: &PetSyncReq,
    mut all: Vec<PetInfo>,
    previous_active: i32,
) -> Result<PetUpdate, WriteFailure> {
    let mut changed = Vec::new();
    let mut confirmed = Vec::with_capacity(req.targets.len());
    for target in &req.targets {
        let index = all
            .binary_search_by_key(&target.config_id, |p| p.config_id)
            .map_err(|_| invalid("pet is not owned"))?;
        let pet = &mut all[index];
        let next = PetInfo {
            config_id: pet.config_id,
            level: target.level.unwrap_or(pet.level),
            star: target.star.unwrap_or(pet.star),
        };
        if !tables.valid_saved_pet(&next) {
            return Err(invalid("pet level or star is out of range"));
        }
        if *pet != next {
            changed.push(next.clone());
            *pet = next.clone();
        }
        confirmed.push(next);
    }
    let active = req.target_active_pet_id.unwrap_or(previous_active);
    if req.target_active_pet_id.is_some() && !tables.valid_follower(&all, active) {
        return Err(invalid("active pet is not available"));
    }
    // 已跟随的未知配置可以保留或明确取消，不能因此丢弃其它未改的宠物。
    if all.iter().any(|p| !tables.valid_saved_pet(p))
        || (active != 0 && !all.iter().any(|p| p.config_id == active))
    {
        return Err(WriteFailure::reject(-1, "invalid stored pet progress"));
    }
    Ok(PetUpdate {
        all,
        changed,
        confirmed,
        active,
    })
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_pet_sync(&self, mut req: PetSyncReq) -> PetSyncResp {
        match self.update_pets(&mut req).await {
            Ok(confirmed) => confirmed,
            Err(error) => PetSyncResp {
                code: error.code,
                message: error.message.into(),
                character_id: error.character_id(req.character_id),
                commit_status: error.status.into(),
                ..Default::default()
            },
        }
    }

    async fn update_pets(&self, req: &mut PetSyncReq) -> Result<PetSyncResp, WriteFailure> {
        let (expected, selected) = self
            .write_selection(req.character_id)
            .map_err(|(code, message)| WriteFailure::reject(code, message))?;
        let tables = &self.shared.tables;
        validate_request(tables, req)?;
        // 开局只冻结跟随 ID；独立的等级和星级变更不占用场景切换许可。
        let _transition = if req.target_active_pet_id.is_some() {
            let transition = self
                .shared
                .account
                .try_begin_transition(&[self.session_id])
                .ok_or_else(|| WriteFailure::reject(409, "scene transition in progress"))?;
            let battle = &self.shared.domain.battle;
            if battle.session_in_battle(self.session_id)
                || battle
                    .active_battle_for_player(expected.player_id)
                    .is_some()
            {
                return Err(WriteFailure::reject(405, "player is in battle"));
            }
            Some(transition)
        } else {
            None
        };

        let mut tx = self.begin_progress_write(expected).await?;
        let (current, previous_active) = pets::current(&mut tx, expected.character_id).await?;
        let PetUpdate {
            all,
            changed,
            confirmed,
            active,
        } = merge_targets(tables, req, current, previous_active)?;
        let response = PetSyncResp {
            character_id: expected.character_id,
            pets: confirmed,
            active_pet_id: Some(active),
            commit_status: CommitStatus::Confirmed.into(),
            ..Default::default()
        };
        if !response_fits(&response)
            || !snapshot_fits(expected, &selected, |next| {
                next.character.pets.clone_from(&all);
                next.character.active_pet_id = Some(active);
            })
        {
            return Err(WriteFailure::reject(
                413,
                "pet progress exceeds the packet size limit",
            ));
        }
        if !changed.is_empty() || active != previous_active {
            pets::update(&mut tx, expected.character_id, &changed, active).await?;
        }
        let result = self
            .finish_progress_write(expected, &selected, tx.commit().await, |next| {
                next.character.pets = all;
                next.character.active_pet_id = Some(active);
            })
            .await;
        // 不确定的提交只有在主库重读恢复后才可能有新外观。只通知仍属于原选角的跟随变化。
        if let Some((current, restored)) = self.ready_selection()
            && current == expected
            && restored.character.active_pet_id != selected.character.active_pet_id
        {
            self.notify_town_appearance(expected);
        }
        result.map(|()| response)
    }
}
