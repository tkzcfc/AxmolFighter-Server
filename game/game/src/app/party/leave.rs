use std::time::Duration;

use protocol::game::*;
use protocol::types::PartyDepartureIntent as Intent;

use crate::account::AccountPermit;
use crate::domain::party::{PartyDeparture, PartyError};
use crate::mapping::party_leave_response;
use crate::player::PlayerSessionDelegate;

impl PlayerSessionDelegate {
    pub(crate) async fn handle_party_leave(
        &self,
        req: PartyLeaveReq,
        permit: &mut Option<AccountPermit>,
    ) -> PartyLeaveResp {
        self.handle_party_leave_with_timeout(req, Duration::from_secs(10), permit)
            .await
    }

    pub(super) async fn handle_party_leave_with_timeout(
        &self,
        req: PartyLeaveReq,
        rpc_timeout: Duration,
        permit: &mut Option<AccountPermit>,
    ) -> PartyLeaveResp {
        let respond = |code, message: &str| party_leave_response(&req, code, message);
        let Some(player_id) = self.account_id() else {
            return respond(401, "please login first");
        };
        if !self.live_on_this_session(player_id) {
            return respond(401, "session is no longer active");
        }
        let intent = match Intent::try_from(req.intent) {
            Ok(Intent::LeaveParty)
                if req.party_id != 0
                    && req.party_revision != 0
                    && req.battle_id == 0
                    && req.party_dungeon_id == 0 =>
            {
                Intent::LeaveParty
            }
            Ok(intent @ (Intent::WithdrawDungeon | Intent::ReturnAfterVictory))
                if req.party_id == 0
                    && req.party_revision == 0
                    && req.battle_id != 0
                    && req.party_dungeon_id != 0 =>
            {
                intent
            }
            _ => return respond(400, "invalid party departure identity"),
        };
        let Some(_transition) = self.shared.account.try_begin_transition(&[self.session_id]) else {
            return respond(409, "scene transition in progress");
        };
        let failure = |error| match error {
            PartyError::InactiveSession => respond(401, "session is no longer active"),
            PartyError::NotInParty => respond(404, "player is not in a party"),
            _ => respond(409, "party dungeon changed during leave"),
        };
        if intent == Intent::LeaveParty {
            return match self.shared.remove_party_member_explicit_for_session(
                player_id,
                self.session_id,
                req.party_id,
                req.party_revision,
            ) {
                Ok(()) => respond(0, ""),
                Err(error) => failure(error),
            };
        }
        let Some(run) = self
            .shared
            .domain
            .party
            .party_dungeon(req.battle_id)
            .filter(|run| run.party_dungeon_id == req.party_dungeon_id)
        else {
            return failure(PartyError::PartyChanged);
        };
        let op = PartyDeparture {
            run: &run,
            player_id,
            session_id: self.session_id,
            intent,
        };
        // Keep the original transition, but never block a replacement login on a Battle retry.
        drop(permit.take());
        let reply = match self.shared.request_party_departure(&op, rpc_timeout).await {
            Ok(reply) => reply,
            Err(error) => return failure(error),
        };
        let pending = || respond(202, "battle departure is unconfirmed; await recovery");
        match self.shared.finish_party_departure(&op, reply) {
            Err(PartyError::PartyChanged) => return pending(),
            Err(error) => return failure(error),
            Ok(false) => {
                return match reply {
                    Some(6) => respond(409, "victory is not locked"),
                    Some(7) => respond(409, "victory is already locked"),
                    Some(8) => respond(409, "battle departure reason conflicts"),
                    // A lost success may precede room teardown, a result or an offline notice.
                    // Neither this reply nor a late 1327 is proof of a Town return.
                    Some(2 | 4 | 5) => respond(503, "battle member removal was rejected"),
                    _ => pending(),
                };
            }
            Ok(true) => {}
        }
        self.shared
            .return_party_dungeon_member(run, player_id, self.session_id)
            .await;
        if !self.live_on_this_session(player_id) {
            return failure(PartyError::InactiveSession);
        }
        respond(0, "")
    }
}
