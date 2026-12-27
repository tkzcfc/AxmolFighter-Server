use crate::account::{LoginAttempt, hash_password, validate_credentials, verify_password};
use crate::player::{PlayerSessionDelegate, failed_commit_status};
use protocol::game::*;
use protocol::types::*;
use tracing::{info, warn};

const MAX_NICKNAME_BYTES: usize = 64;
const LOGIN_INVALID_CREDENTIALS: &str = "invalid account or password";
const INTERNAL_ERROR: &str = "internal server error";
const LOGIN_ACCOUNT_SWITCH: &str = "account switch requires a new connection";
const LOGIN_STALE_SESSION: &str = "session is no longer the live account session";

fn login_error(result: LoginResult, code: i32, message: &str) -> LoginResp {
    LoginResp {
        code,
        message: message.to_string(),
        result: result as i32,
        ..Default::default()
    }
}

fn invalid_session() -> LoginResp {
    login_error(LoginResult::SessionInvalid, 401, LOGIN_STALE_SESSION)
}

fn unavailable() -> LoginResp {
    login_error(LoginResult::Unavailable, -1, INTERNAL_ERROR)
}

fn register_error(code: i32, message: &str) -> RegisterResp {
    RegisterResp {
        code,
        message: message.to_string(),
        player_id: 0,
        commit_status: CommitStatus::Rejected as i32,
    }
}

pub(crate) struct VerifiedLogin<'a> {
    pub(crate) player_id: i64,
    pub(crate) nickname: String,
    pub(crate) attempt: LoginAttempt<'a>,
}

impl PlayerSessionDelegate {
    fn auth_session_active(&self) -> bool {
        self.identity.is_active()
            && self.account_id().is_none_or(|id| {
                self.shared.account.session_for_player(id) == Some(self.session_id)
            })
    }

    pub(crate) async fn handle_login(&self, req: LoginReq) -> LoginResp {
        info!("login request from session={}", self.session_id);
        if !self.auth_session_active() {
            return invalid_session();
        }
        if let Err(message) = validate_credentials(&req.account, &req.password) {
            return login_error(LoginResult::CredentialsRejected, 3, message);
        }
        let attempt = self.shared.account.login_orders.begin(&req.account);
        let row = match sqlx::query_as::<_, (i64, String, String)>(
            "SELECT id, password_hash, nickname FROM accounts WHERE account = $1",
        )
        .bind(&req.account)
        .fetch_optional(&self.shared.pool)
        .await
        {
            Ok(row) => row,
            Err(e) => {
                warn!("database error during login: {}", e);
                return unavailable();
            }
        };

        // 未注册账号也执行一次同成本的口令校验，但占位哈希永远不能签发身份。
        let hash = row
            .as_ref()
            .map_or(&self.shared.account.dummy_password_hash, |(_, hash, _)| {
                hash
            })
            .clone();
        let password = req.password;
        let accepted = match self
            .shared
            .account
            .run_password_work(move || verify_password(&password, &hash))
            .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(_)) | Err(_) => {
                warn!(
                    "password verification failed for session={}",
                    self.session_id
                );
                return unavailable();
            }
        };
        if !self.auth_session_active() {
            return invalid_session();
        }
        let Some((player_id, _, nickname)) = row.filter(|_| accepted) else {
            return login_error(
                LoginResult::CredentialsRejected,
                1,
                LOGIN_INVALID_CREDENTIALS,
            );
        };
        let max_character_count = match self.shared.query_max_character_count().await {
            Ok(v) => v,
            Err(e) => {
                warn!("query max_character_count failed during login: {}", e);
                return unavailable();
            }
        };
        self.complete_authenticated_login(
            VerifiedLogin {
                player_id,
                nickname,
                attempt,
            },
            max_character_count,
        )
        .await
    }

    /// 同一连接只能重试原账号。账号许可排在旧写之后，映射锁内再次检查离线及认证顺序。
    pub(crate) async fn complete_authenticated_login(
        &self,
        verified: VerifiedLogin<'_>,
        max_character_count: i32,
    ) -> LoginResp {
        if verified.player_id <= 0 || max_character_count <= 0 {
            return unavailable();
        }
        if !self.auth_session_active() {
            return invalid_session();
        }
        if self.account_id().is_some_and(|id| id != verified.player_id) {
            return login_error(LoginResult::AlreadyBound, 401, LOGIN_ACCOUNT_SWITCH);
        }
        let _permit = self
            .shared
            .account
            .account_gate
            .acquire(verified.player_id)
            .await;
        let committed =
            self.shared
                .bind_account_commit(self.session_id, verified.player_id, |owner| {
                    let mut local = self.account_id.lock().unwrap();
                    if local.is_some_and(|id| {
                        id != verified.player_id || owner != Some(self.session_id)
                    }) || !self.identity.is_active()
                        || !verified.attempt.claim()
                    {
                        return false;
                    }
                    *local = Some(verified.player_id);
                    true
                });
        if !committed {
            return invalid_session();
        }
        LoginResp {
            code: 0,
            message: String::new(),
            result: LoginResult::Authenticated as i32,
            server_config: Some(ServerConfig {
                max_character_count,
            }),
            account_info: Some(AccountInfo {
                player_id: verified.player_id,
                account: verified.attempt.account.to_owned(),
                nickname: verified.nickname,
            }),
        }
    }

    pub(crate) async fn handle_register(&self, req: RegisterReq) -> RegisterResp {
        info!("register request from session={}", self.session_id);
        if !self.auth_session_active() {
            return register_error(401, LOGIN_STALE_SESSION);
        }
        if let Err(message) = validate_credentials(&req.account, &req.password) {
            return register_error(2, message);
        }
        if req.nickname.len() > MAX_NICKNAME_BYTES {
            return register_error(2, "nickname is too long");
        }
        let password = req.password;
        let password_hash = match self
            .shared
            .account
            .run_password_work(move || hash_password(&password))
            .await
        {
            Ok(Ok(hash)) => hash,
            Ok(Err(_)) | Err(_) => {
                warn!("password hashing failed for session={}", self.session_id);
                return register_error(-1, INTERNAL_ERROR);
            }
        };
        let mut tx = match self.shared.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                warn!("registration transaction begin failed: {}", e);
                return register_error(-1, INTERNAL_ERROR);
            }
        };
        if !self.auth_session_active() {
            return register_error(401, LOGIN_STALE_SESSION);
        }
        let player_id = match sqlx::query_scalar::<_, i64>(
            "INSERT INTO accounts (account, password_hash, nickname) VALUES ($1, $2, $3) ON CONFLICT (account) DO NOTHING RETURNING id",
        )
        .bind(&req.account)
        .bind(&password_hash)
        .bind(&req.nickname)
        .fetch_optional(&mut *tx)
        .await {
            Ok(Some(id)) if id > 0 => id,
            Ok(None) => return register_error(1, "account already exists"),
            Ok(Some(_)) | Err(_) => {
                warn!("account insertion failed for session={}", self.session_id);
                return register_error(-1, INTERNAL_ERROR);
            }
        };
        if !self.auth_session_active() {
            return register_error(401, LOGIN_STALE_SESSION);
        }
        if let Err(e) = tx.commit().await {
            warn!("registration commit failed for session={}", self.session_id);
            return RegisterResp {
                commit_status: failed_commit_status(&e) as i32,
                ..register_error(-1, INTERNAL_ERROR)
            };
        }
        RegisterResp {
            code: 0,
            message: String::new(),
            player_id,
            commit_status: CommitStatus::Confirmed as i32,
        }
    }
}

#[cfg(test)]
mod login_policy;
