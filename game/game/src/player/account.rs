use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use protocol::game::*;
use protocol::types::*;
use tracing::{info, warn};

use crate::player::PlayerSessionDelegate;

/// 账号名字节上限，与 accounts.account 列宽一致。
const MAX_ACCOUNT_BYTES: usize = 64;
/// 昵称字节上限，与 accounts.nickname 列宽一致。
const MAX_NICKNAME_BYTES: usize = 64;
/// 密码字节上限：argon2 的耗时随输入增长，限制长度防止超长密码拖垮服务。
const MAX_PASSWORD_BYTES: usize = 128;

/// 生成 argon2 PHC 字符串（含随机盐）。CPU 密集，调用方放到阻塞线程池执行。
fn hash_password(password: &str) -> Result<String, argon2::password_hash::Error> {
    let salt = SaltString::generate(&mut OsRng);
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)?
        .to_string())
}

/// 校验密码。`Err` 表示库里保存的哈希本身不合法（数据损坏），与“密码错误”区分开。
fn verify_password(password: &str, stored_hash: &str) -> Result<bool, argon2::password_hash::Error> {
    let parsed = PasswordHash::new(stored_hash)?;
    match Argon2::default().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(e) => Err(e),
    }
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

impl PlayerSessionDelegate {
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
            Ok(None) => return login_error(2, "账号不存在"),
            Err(e) => {
                warn!("database error during login: {}", e);
                return login_error(-1, "服务器内部错误");
            }
        };

        let password = req.password.clone();
        let verified =
            tokio::task::spawn_blocking(move || verify_password(&password, &stored_hash)).await;
        match verified {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return login_error(1, "密码错误"),
            Ok(Err(e)) => {
                warn!("stored password hash of account {} is invalid: {}", player_id, e);
                return login_error(-1, "服务器内部错误");
            }
            Err(e) => {
                warn!("password verification task failed: {}", e);
                return login_error(-1, "服务器内部错误");
            }
        }

        let max_character_count = match self.shared.query_max_character_count().await {
            Ok(v) => v,
            Err(e) => {
                warn!("query max_character_count failed during login: {}", e);
                return login_error(-1, "服务器内部错误");
            }
        };

        *self.account_id.lock().unwrap() = Some(player_id);
        *self.selected_character.lock().unwrap() = None;
        self.shared.bind_account(self.session_id, player_id).await;

        LoginResp {
            code: 0,
            message: String::new(),
            player_id,
            nickname: nickname.clone(),
            server_config: Some(ServerConfig {
                max_character_count,
            }),
            account_info: Some(AccountInfo {
                player_id,
                account: req.account,
                nickname,
            }),
        }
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
        let password_hash = match tokio::task::spawn_blocking(move || hash_password(&password)).await
        {
            Ok(Ok(hash)) => hash,
            Ok(Err(e)) => {
                warn!("password hashing failed: {}", e);
                return register_error(-1, "服务器内部错误");
            }
            Err(e) => {
                warn!("password hashing task failed: {}", e);
                return register_error(-1, "服务器内部错误");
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
                    return register_error(1, "账号已存在");
                }
                warn!("database error during register: {}", e);
                register_error(-1, "服务器内部错误")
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
}
