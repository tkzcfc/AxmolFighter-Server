use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use protocol::game::*;
use protocol::types::*;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::player::PlayerSessionDelegate;

/// 账号名字节上限，与 accounts.account 列宽一致。
const MAX_ACCOUNT_BYTES: usize = 64;
/// 昵称字节上限，与 accounts.nickname 列宽一致。
const MAX_NICKNAME_BYTES: usize = 64;
/// 密码字节上限：argon2 的耗时随输入增长，限制长度防止超长密码拖垮服务。
const MAX_PASSWORD_BYTES: usize = 128;

/// Argon2id v19: 19 MiB memory, 2 iterations, 1 lane.
const ARGON2_M_KIB: u32 = 19_456;
const ARGON2_T_COST: u32 = 2;
const ARGON2_P_COST: u32 = 1;

const LOGIN_INVALID_CREDENTIALS: &str = "invalid account or password";
const INTERNAL_ERROR: &str = "internal server error";
/// LoginResp.code=401，与其它 game RPC 的 invalid login/session 相同。
const LOGIN_ACCOUNT_SWITCH: &str = "account switch requires a new connection";
const LOGIN_STALE_SESSION: &str = "session is no longer the live account session";

fn password_hasher() -> Argon2<'static> {
    let params = Params::new(ARGON2_M_KIB, ARGON2_T_COST, ARGON2_P_COST, None)
        .expect("argon2 params are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// 生成 argon2 PHC 字符串（含随机盐）。CPU 密集，调用方放到阻塞线程池执行。
fn hash_password(password: &str) -> Result<String, argon2::password_hash::Error> {
    let salt = SaltString::generate(&mut OsRng);
    Ok(password_hasher()
        .hash_password(password.as_bytes(), &salt)?
        .to_string())
}

/// 校验密码。`Err` 表示库里保存的哈希本身不合法（数据损坏），与“密码错误”区分开。
fn verify_password(password: &str, stored_hash: &str) -> Result<bool, argon2::password_hash::Error> {
    let parsed = PasswordHash::new(stored_hash)?;
    match password_hasher().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Dummy PHC hash used when the account is missing, so login timing matches a real verify.
pub(crate) fn generate_dummy_password_hash() -> String {
    hash_password("timing-dummy")
        .expect("dummy argon2 hash can be generated at startup")
}

/// Concurrent argon2 hashing cap: twice the available CPU count.
pub(crate) fn argon2_semaphore() -> Semaphore {
    let permits = std::thread::available_parallelism()
        .map(|n| n.get().saturating_mul(2))
        .unwrap_or(2)
        .max(1);
    Semaphore::new(permits)
}

fn validate_credentials(account: &str, password: &str) -> Result<(), &'static str> {
    if account.is_empty() || account.len() > MAX_ACCOUNT_BYTES {
        return Err("account length is invalid");
    }
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
        return Err("password length is invalid");
    }
    Ok(())
}

fn login_error(code: i32, message: &str) -> LoginResp {
    LoginResp {
        code,
        message: message.to_string(),
        player_id: 0,
        nickname: String::new(),
        server_config: None,
        account_info: None,
    }
}

fn register_error(code: i32, message: &str) -> RegisterResp {
    RegisterResp {
        code,
        message: message.to_string(),
        player_id: 0,
    }
}

/// 账号行与密码均已确认后的身份；角色上限由调用方在查询后传入。
pub(crate) struct VerifiedLogin {
    pub(crate) player_id: i64,
    pub(crate) nickname: String,
    pub(crate) account: String,
}

fn login_success(verified: &VerifiedLogin, max_character_count: i32) -> LoginResp {
    LoginResp {
        code: 0,
        message: String::new(),
        player_id: verified.player_id,
        nickname: verified.nickname.clone(),
        server_config: Some(ServerConfig {
            max_character_count,
        }),
        account_info: Some(AccountInfo {
            player_id: verified.player_id,
            account: verified.account.clone(),
            nickname: verified.nickname.clone(),
        }),
    }
}

impl PlayerSessionDelegate {
    async fn run_password_work<T, F>(&self, work: F) -> Result<T, tokio::task::JoinError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let _permit = self
            .shared
            .argon2_limiter
            .acquire()
            .await
            .expect("argon2 semaphore is never closed");
        tokio::task::spawn_blocking(work).await
    }

    pub(crate) async fn handle_login(&self, req: LoginReq) -> LoginResp {
        info!(
            "login request from session={}: account={}",
            self.session_id, req.account
        );

        if let Err(message) = validate_credentials(&req.account, &req.password) {
            return login_error(3, message);
        }

        let login_result = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT id, password_hash, nickname FROM accounts WHERE account = $1",
        )
        .bind(&req.account)
        .fetch_optional(&self.shared.pool)
        .await;

        let (player_id, stored_hash, nickname) = match login_result {
            Ok(Some(row)) => row,
            Ok(None) => {
                let password = req.password.clone();
                let dummy_hash = self.shared.dummy_password_hash.clone();
                let _ = self
                    .run_password_work(move || verify_password(&password, &dummy_hash))
                    .await;
                return login_error(1, LOGIN_INVALID_CREDENTIALS);
            }
            Err(e) => {
                warn!("database error during login: {}", e);
                return login_error(-1, INTERNAL_ERROR);
            }
        };

        let password = req.password.clone();
        let verified = self
            .run_password_work(move || verify_password(&password, &stored_hash))
            .await;
        match verified {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return login_error(1, LOGIN_INVALID_CREDENTIALS),
            Ok(Err(e)) => {
                warn!("stored password hash of account {} is invalid: {}", player_id, e);
                return login_error(-1, INTERNAL_ERROR);
            }
            Err(e) => {
                warn!("password verification task failed: {}", e);
                return login_error(-1, INTERNAL_ERROR);
            }
        }

        let max_character_count = match self.shared.query_max_character_count().await {
            Ok(v) => v,
            Err(e) => {
                warn!("query max_character_count failed during login: {}", e);
                return login_error(-1, INTERNAL_ERROR);
            }
        };

        // 查询与 Argon2 都已通过；身份提交不再读库，失败路径也不会走到这里。
        self.complete_authenticated_login(
            VerifiedLogin {
                player_id,
                nickname,
                account: req.account,
            },
            max_character_count,
        )
        .await
    }

    /// 本连接的 live 身份以 account_sessions 为准，避免仅凭本地残留账号去抢已易主的绑定。
    /// Credential SQL/Argon2 stays outside the gate; bind and same-account retry serialize here.
    pub(crate) async fn complete_authenticated_login(
        &self,
        verified: VerifiedLogin,
        max_character_count: i32,
    ) -> LoginResp {
        if !self.identity.is_active() {
            return login_error(401, LOGIN_STALE_SESSION);
        }
        let local_account_id = self.account_id();
        let live_account_id = local_account_id
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id));

        if let Some(current) = live_account_id {
            if current != verified.player_id {
                return login_error(401, LOGIN_ACCOUNT_SWITCH);
            }
            let _permit = self.shared.account_gate.acquire(verified.player_id).await;
            if !self.identity.is_active()
                || self.shared.session_for_player(current) != Some(self.session_id)
            {
                return login_error(401, LOGIN_STALE_SESSION);
            }
            return login_success(&verified, max_character_count);
        }

        if local_account_id.is_some() {
            return login_error(401, LOGIN_STALE_SESSION);
        }

        let _permit = self.shared.account_gate.acquire(verified.player_id).await;
        if !self.identity.is_active() {
            return login_error(401, LOGIN_STALE_SESSION);
        }
        let local_account_id = self.account_id();
        let live_account_id = local_account_id
            .filter(|&id| self.shared.session_for_player(id) == Some(self.session_id));
        if let Some(current) = live_account_id {
            if current != verified.player_id {
                return login_error(401, LOGIN_ACCOUNT_SWITCH);
            }
            return login_success(&verified, max_character_count);
        }
        if local_account_id.is_some() {
            return login_error(401, LOGIN_STALE_SESSION);
        }

        *self.account_id.lock().unwrap() = Some(verified.player_id);
        self.shared
            .bind_account_commit(self.session_id, verified.player_id);
        login_success(&verified, max_character_count)
    }

    pub(crate) async fn handle_register(&self, req: RegisterReq) -> RegisterResp {
        info!(
            "register request from session={}: account={}",
            self.session_id, req.account
        );

        if let Err(message) = validate_credentials(&req.account, &req.password) {
            return register_error(2, message);
        }
        if req.nickname.len() > MAX_NICKNAME_BYTES {
            return register_error(2, "nickname is too long");
        }

        let password = req.password.clone();
        let password_hash = match self.run_password_work(move || hash_password(&password)).await {
            Ok(Ok(hash)) => hash,
            Ok(Err(e)) => {
                warn!("password hashing failed: {}", e);
                return register_error(-1, INTERNAL_ERROR);
            }
            Err(e) => {
                warn!("password hashing task failed: {}", e);
                return register_error(-1, INTERNAL_ERROR);
            }
        };

        match sqlx::query_scalar::<_, i64>(
            "INSERT INTO accounts (account, password_hash, nickname) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(&req.account)
        .bind(&password_hash)
        .bind(&req.nickname)
        .fetch_one(&self.shared.pool)
        .await
        {
            Ok(player_id) => RegisterResp {
                code: 0,
                message: String::new(),
                player_id,
            },
            Err(e) => {
                if let Some(db_err) = e.as_database_error()
                    && db_err.is_unique_violation()
                {
                    return register_error(1, "account already exists");
                }
                warn!("database error during register: {}", e);
                register_error(-1, INTERNAL_ERROR)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_round_trip() {
        let hash = hash_password("secret").unwrap();
        assert_ne!(hash, "secret", "plaintext must never be stored");
        assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(verify_password("secret", &hash).unwrap());
        assert!(!verify_password("wrong", &hash).unwrap());
    }

    #[test]
    fn corrupt_stored_hash_is_an_error_not_a_mismatch() {
        assert!(verify_password("secret", "secret").is_err());
    }

    #[test]
    fn credentials_are_length_bounded() {
        assert!(validate_credentials("a", "p").is_ok());
        assert!(validate_credentials("", "p").is_err());
        assert!(validate_credentials("a", "").is_err());
        assert!(validate_credentials("a", &"x".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
        assert!(validate_credentials(&"a".repeat(MAX_ACCOUNT_BYTES + 1), "p").is_err());
    }

    #[test]
    fn dummy_hash_is_valid_phc() {
        let hash = generate_dummy_password_hash();
        assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(PasswordHash::new(&hash).is_ok());
    }

    #[test]
    fn wrong_password_fails_with_real_argon2_verifier() {
        let hash = hash_password("correct-secret").unwrap();
        assert!(!verify_password("wrong-secret", &hash).unwrap());
        assert!(verify_password("correct-secret", &hash).unwrap());
    }
}

#[cfg(test)]
mod login_policy;
