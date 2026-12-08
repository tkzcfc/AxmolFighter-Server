use backend_framework::internal_auth::resolve_internal_auth_token;
use serde::Deserialize;
use std::path::Path;

fn default_client_auth_timeout_secs() -> u64 {
    30
}

#[derive(Debug, Deserialize)]
pub struct GatewayConfig {
    pub gateway: GatewaySection,
    #[serde(default)]
    pub route: Vec<RouteEntry>,
}

#[derive(Debug, Deserialize)]
pub struct GatewaySection {
    pub client_listen: String,
    pub internal_listen: String,
    #[serde(default = "default_client_auth_timeout_secs")]
    pub client_auth_timeout_secs: u64,
    /// Shared secret compared against ServerRegReq.auth_token.
    /// Missing values fail after the environment override is resolved.
    #[serde(default)]
    pub auth_token: String,
}

#[derive(Debug, Deserialize)]
pub struct RouteEntry {
    pub service_id: u8,
    pub range: [u16; 2],
    #[serde(default)]
    pub require_binding: bool,
}

impl GatewayConfig {
    pub fn load<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path)?;
        let mut config: Self = toml::from_str(&content)?;
        config.gateway.auth_token = resolve_internal_auth_token(config.gateway.auth_token)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.gateway.auth_token.is_empty() {
            anyhow::bail!("gateway.auth_token must not be empty");
        }
        for entry in &self.route {
            if entry.range[0] > entry.range[1] {
                anyhow::bail!(
                    "route service_id={}: range [{}, {}] is invalid (min > max)",
                    entry.service_id,
                    entry.range[0],
                    entry.range[1]
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(auth_token_line: &str) -> GatewayConfig {
        toml::from_str(&format!(
            r#"
[gateway]
client_listen = "127.0.0.1:0"
internal_listen = "127.0.0.1:0"
{auth_token_line}
"#
        ))
        .unwrap()
    }

    #[test]
    fn missing_or_empty_auth_token_fails_validation() {
        for line in ["", "auth_token = \"\"\n"] {
            let config = parse(line);
            assert!(
                config.validate().is_err(),
                "accepted missing/empty auth_token line={line:?}"
            );
        }
    }
}
