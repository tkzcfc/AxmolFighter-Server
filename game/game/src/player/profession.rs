use protocol::game::{ProfessionChangeReq, ProfessionChangeResp};
use protocol::types::CommitStatus;

use super::{PlayerSessionDelegate, loadout::Edit};
use crate::tables::ProfessionId;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_profession_change(
        &self,
        req: ProfessionChangeReq,
    ) -> ProfessionChangeResp {
        match self
            .write_loadout(
                req.character_id,
                ProfessionId(req.expected_profession_id),
                Edit::Profession(ProfessionId(req.profession_id)),
            )
            .await
        {
            Ok(value) => ProfessionChangeResp {
                commit_status: CommitStatus::Confirmed.into(),
                character_id: req.character_id,
                profession_id: value.profession.0,
                profession_skill_authorization: Some(crate::repository::skills::confirmed_authorization(
                    &self.shared.tables, &value.qualification(),
                )),
                slots: value.slots,
                current_weapon_id: Some(value.weapon.0),
                ..Default::default()
            },
            Err(error) => ProfessionChangeResp {
                code: error.code,
                message: error.message.into(),
                character_id: error.character_id,
                commit_status: error.status.into(),
                ..Default::default()
            },
        }
    }
}

#[cfg(test)]
mod pg_tests;
