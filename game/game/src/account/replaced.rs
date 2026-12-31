use protocol::game::*;
use protocol::message_map::MessageType;

/// Centralized 401 for dispatch rejection after a live session was replaced.
/// Unauthenticated requests do not use this path; they keep handler semantics.
pub(crate) fn replaced_401(msg: &MessageType) -> MessageType {
    const MESSAGE: &str = "session is no longer active";
    match msg {
        MessageType::GameFetchCharacterListReq(_) => FetchCharacterListResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameCreateCharacterReq(_) => CreateCharacterResp {
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameReadSelectedCharacterReq(_) => ReadSelectedCharacterResp {
            code: 401,
            message: MESSAGE.to_string(),
            snapshot: None,
        }
        .into(),
        MessageType::GameFinishPrologueReq(req) => FinishPrologueResp {
            code: 401,
            message: MESSAGE.to_string(),
            character_id: req.character_id,
            terminal_reason: None,
            commit_status: protocol::types::CommitStatus::Rejected.into(),
        }
        .into(),
        MessageType::GameSelectCharacterReq(_) => SelectCharacterResp {
            result: protocol::types::SelectionResult::ResyncRequired as i32,
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameDuelInviteReq(_) => DuelInviteResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GameDuelRespondReq(_) => DuelRespondResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GamePartyCreateReq(_) => PartyCreateResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyInviteReq(_) => PartyInviteResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyRespondReq(_) => PartyRespondResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyLeaveReq(req) => {
            crate::mapping::party_leave_response(req, 401, MESSAGE).into()
        }
        MessageType::GamePartyKickReq(_) => PartyKickResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyBrowseReq(_) => PartyBrowseResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyInspectReq(_) => PartyInspectResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyNearbyReq(_) => PartyNearbyResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyJoinReq(_) => PartyJoinResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyJoinRespondReq(_) => PartyJoinRespondResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyTransferCaptainReq(_) => PartyTransferCaptainResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePartyEnterDungeonReq(_) => PartyEnterDungeonResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameEnterSceneReq(req) => EnterSceneResp {
            code: 401,
            message: MESSAGE.to_string(),
            enter_id: req.enter_id,
            ..Default::default()
        }
        .into(),
        MessageType::GameLeaveSceneReq(_) => LeaveSceneResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameFashionWearReq(_) => FashionWearResp {
            code: 401,
            message: MESSAGE.to_string(),
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            ..Default::default()
        }
        .into(),
        MessageType::GameSkillSlotsSyncReq(_) => SkillSlotsSyncResp {
            code: 401,
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GamePetSyncReq(_) => PetSyncResp {
            code: 401,
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameProfessionChangeReq(_) => ProfessionChangeResp {
            code: 401,
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameStoryCompleteReq(req) => StoryCompleteResp {
            code: 401,
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            message: MESSAGE.to_string(),
            story_id: req.story_id,
            ..Default::default()
        }
        .into(),
        MessageType::GameMainlineQueryReq(req) => MainlineQueryResp {
            code: 401,
            message: MESSAGE.into(),
            character_id: req.character_id,
            operation_id: req.operation_id,
            rule_version: req.rule_version.unwrap_or(0),
            ..Default::default()
        }.into(),
        MessageType::GameMainlineWriteReq(req) => MainlineWriteResp {
            code: 401,
            message: MESSAGE.into(),
            character_id: req.character_id,
            operation_id: req.operation_id,
            rule_version: req.rule_version,
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            ..Default::default()
        }.into(),
        MessageType::GameWeaponSelectReq(_) => WeaponSelectResp {
            code: 401,
            commit_status: protocol::types::CommitStatus::Rejected as i32,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        _ => MessageType::GameCommonErrorResp(CommonErrorResp {
            code: 401,
            message: MESSAGE.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::types::CommitStatus;

    #[test]
    fn rejected_character_commands_never_claim_a_committed_domain() {
        macro_rules! check {
            ($request:expr, $variant:ident, $response:ident $(, $field:ident = $value:expr)*) => {{
                let MessageType::$variant(response) = replaced_401(&$request.into()) else {
                    panic!("wrong replacement response type");
                };
                assert_eq!(response, $response {
                    code: 401,
                    commit_status: CommitStatus::Rejected.into(),
                    message: "session is no longer active".into(),
                    $($field: $value,)*
                    ..Default::default()
                });
            }};
        }
        check!(
            SkillSlotsSyncReq {
                character_id: 11,
                ..Default::default()
            },
            GameSkillSlotsSyncResp,
            SkillSlotsSyncResp
        );
        check!(
            ProfessionChangeReq {
                character_id: 11,
                ..Default::default()
            },
            GameProfessionChangeResp,
            ProfessionChangeResp
        );
        check!(
            WeaponSelectReq {
                character_id: 11,
                current_weapon_id: Some(0),
                ..Default::default()
            },
            GameWeaponSelectResp,
            WeaponSelectResp
        );
        check!(
            PetSyncReq {
                character_id: 11,
                target_active_pet_id: Some(0),
                ..Default::default()
            },
            GamePetSyncResp,
            PetSyncResp
        );
        check!(
            StoryCompleteReq {
                character_id: 11,
                story_id: 10_001_010_101
            },
            GameStoryCompleteResp,
            StoryCompleteResp,
            story_id = 10_001_010_101
        );
        check!(
            FinishPrologueReq {
                character_id: 11,
                reason: protocol::types::PrologueFinishReason::Completed.into(),
            },
            GameFinishPrologueResp,
            FinishPrologueResp,
            character_id = 11,
            terminal_reason = None
        );
    }
}
