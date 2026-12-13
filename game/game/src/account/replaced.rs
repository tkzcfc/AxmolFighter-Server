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
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameSelectCharacterReq(_) => SelectCharacterResp {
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
        MessageType::GamePartyLeaveReq(_) => PartyLeaveResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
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
        }
        .into(),
        MessageType::GameArmamentSyncReq(_) => ArmamentSyncResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GameSkillSlotsSyncReq(_) => SkillSlotsSyncResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GamePetSyncReq(_) => PetSyncResp {
            code: 401,
            message: MESSAGE.to_string(),
        }
        .into(),
        MessageType::GameProfessionChangeReq(_) => ProfessionChangeResp {
            code: 401,
            message: MESSAGE.to_string(),
            ..Default::default()
        }
        .into(),
        MessageType::GameSkillUpgradeReq(req) => SkillUpgradeResp {
            code: 401,
            message: MESSAGE.to_string(),
            leaf_id: req.leaf_id,
            ..Default::default()
        }
        .into(),
        MessageType::GameStoryCompleteReq(req) => StoryCompleteResp {
            code: 401,
            message: MESSAGE.to_string(),
            story_id: req.story_id,
            ..Default::default()
        }
        .into(),
        MessageType::GameArtifactSlotSyncReq(_) => ArtifactSlotSyncResp {
            code: 401,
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
