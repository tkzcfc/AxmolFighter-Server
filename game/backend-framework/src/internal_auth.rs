use std::ffi::OsString;

/// 覆盖内部服务认证令牌的环境变量。非空值优先于 TOML。
pub const INTERNAL_AUTH_TOKEN_ENV: &str = "AXMOL_INTERNAL_AUTH_TOKEN";

/// 解析内部服务认证令牌。
///
/// 显式设置的非空环境变量覆盖 TOML；显式空值或最终仍为空都拒绝启动。
pub fn resolve_internal_auth_token(toml_token: String) -> anyhow::Result<String> {
    resolve_internal_auth_token_value(std::env::var_os(INTERNAL_AUTH_TOKEN_ENV), toml_token)
}

fn resolve_internal_auth_token_value(
    env_token: Option<OsString>,
    toml_token: String,
) -> anyhow::Result<String> {
    let token = match env_token {
        Some(value) => {
            let value = value
                .into_string()
                .map_err(|_| anyhow::anyhow!("{INTERNAL_AUTH_TOKEN_ENV} must be valid UTF-8"))?;
            if value.is_empty() {
                anyhow::bail!("{INTERNAL_AUTH_TOKEN_ENV} is set but empty");
            }
            value
        }
        None => toml_token,
    };
    if token.is_empty() {
        anyhow::bail!(
            "internal auth token is empty; set {INTERNAL_AUTH_TOKEN_ENV} or provide auth_token in config"
        );
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn nonempty_env_overrides_toml() {
        let token = resolve_internal_auth_token_value(
            Some(OsString::from("env-token")),
            "toml-token".into(),
        )
        .unwrap();
        assert_eq!(token, "env-token");
    }

    #[test]
    fn unset_env_uses_toml_token() {
        let token = resolve_internal_auth_token_value(None, "toml-token".into()).unwrap();
        assert_eq!(token, "toml-token");
    }

    #[test]
    fn explicitly_empty_env_fails_even_with_toml_token() {
        let error =
            resolve_internal_auth_token_value(Some(OsString::from("")), "toml-token".into())
                .unwrap_err();
        assert!(error.to_string().contains("set but empty"));
    }

    #[test]
    fn empty_effective_token_fails() {
        let error = resolve_internal_auth_token_value(None, String::new()).unwrap_err();
        assert!(error.to_string().contains("must not") || error.to_string().contains("is empty"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_env_fails() {
        use std::os::unix::ffi::OsStringExt;

        let error = resolve_internal_auth_token_value(
            Some(OsString::from_vec(vec![0xff])),
            "toml-token".into(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("UTF-8"));
    }
}
