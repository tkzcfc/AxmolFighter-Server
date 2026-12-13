use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use tokio::sync::Semaphore;

use super::AccountRuntime;

/// 账号名字节上限，与 accounts.account 列宽一致。
const MAX_ACCOUNT_BYTES: usize = 64;
/// 密码字节上限：argon2 的耗时随输入增长，限制长度防止超长密码拖垮服务。
const MAX_PASSWORD_BYTES: usize = 128;

/// Argon2id v19: 19 MiB memory, 2 iterations, 1 lane.
const ARGON2_M_KIB: u32 = 19_456;
const ARGON2_T_COST: u32 = 2;
const ARGON2_P_COST: u32 = 1;

fn password_hasher() -> Argon2<'static> {
    let params = Params::new(ARGON2_M_KIB, ARGON2_T_COST, ARGON2_P_COST, None)
        .expect("argon2 params are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// 生成 argon2 PHC 字符串（含随机盐）。CPU 密集，调用方放到阻塞线程池执行。
pub(crate) fn hash_password(password: &str) -> Result<String, argon2::password_hash::Error> {
    let salt = SaltString::generate(&mut OsRng);
    Ok(password_hasher()
        .hash_password(password.as_bytes(), &salt)?
        .to_string())
}

/// 校验密码。`Err` 表示库里保存的哈希本身不合法（数据损坏），与“密码错误”区分开。
pub(crate) fn verify_password(
    password: &str,
    stored_hash: &str,
) -> Result<bool, argon2::password_hash::Error> {
    let parsed = PasswordHash::new(stored_hash)?;
    match password_hasher().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Dummy PHC hash used when the account is missing, so login timing matches a real verify.
pub(crate) fn generate_dummy_password_hash() -> String {
    hash_password("timing-dummy").expect("dummy argon2 hash can be generated at startup")
}

/// Concurrent argon2 hashing cap: twice the available CPU count.
pub(crate) fn argon2_semaphore() -> Semaphore {
    let permits = std::thread::available_parallelism()
        .map(|n| n.get().saturating_mul(2))
        .unwrap_or(2)
        .max(1);
    Semaphore::new(permits)
}

pub(crate) fn validate_credentials(account: &str, password: &str) -> Result<(), &'static str> {
    if account.is_empty() || account.len() > MAX_ACCOUNT_BYTES {
        return Err("account length is invalid");
    }
    if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
        return Err("password length is invalid");
    }
    Ok(())
}

impl AccountRuntime {
    pub(crate) async fn run_password_work<T, F>(&self, work: F) -> Result<T, tokio::task::JoinError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let _permit = self
            .argon2_limiter
            .acquire()
            .await
            .expect("argon2 semaphore is never closed");
        tokio::task::spawn_blocking(work).await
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
