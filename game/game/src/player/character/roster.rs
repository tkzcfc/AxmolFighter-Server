use super::PlayerSessionDelegate;
use protocol::game::{FetchCharacterListReq, FetchCharacterListResp};
use tracing::warn;

fn invalid_session() -> FetchCharacterListResp {
    FetchCharacterListResp {
        code: 401,
        message: "please log in first".into(),
        roster: None,
    }
}

impl PlayerSessionDelegate {
    pub(crate) async fn handle_fetch_character_list(
        &self,
        _req: FetchCharacterListReq,
    ) -> FetchCharacterListResp {
        let Some(player_id) = self
            .account_id()
            .filter(|&id| self.live_on_this_session(id))
        else {
            return invalid_session();
        };
        let result = self.shared.load_roster(player_id).await;
        if !self.live_on_this_session(player_id) {
            return invalid_session();
        }
        match result {
            Ok(roster) => FetchCharacterListResp {
                code: 0,
                message: String::new(),
                roster: Some(roster),
            },
            Err(e) => {
                warn!("fetch character roster failed: {}", e);
                FetchCharacterListResp {
                    code: -1,
                    message: "internal server error".into(),
                    roster: None,
                }
            }
        }
    }
}
