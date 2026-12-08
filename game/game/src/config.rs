use backend_framework::internal_auth::resolve_internal_auth_token;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// 游戏服配置
#[derive(Debug, Deserialize)]
pub struct GameConfig {
    pub server: ServerSection,
    pub gateway: GatewaySection,
    pub database: DatabaseSection,
    pub tables: TablesSection,
}

/// 服务器自身配置
#[derive(Debug, Deserialize)]
pub struct ServerSection {
    /// 实例ID（用于向网关注册）
    pub instance_id: u32,
}

/// 网关连接配置
#[derive(Debug, Deserialize)]
pub struct GatewaySection {
    /// 网关 internal_listen 地址
    pub addr: String,
    /// 断线重连间隔（秒）
    #[serde(default = "default_reconnect_interval")]
    pub reconnect_interval: u64,
    /// Shared secret sent as ServerRegReq.auth_token.
    /// Missing values fail after the environment override is resolved.
    #[serde(default)]
    pub auth_token: String,
}

fn default_reconnect_interval() -> u64 {
    3
}

/// 数据库配置
#[derive(Debug, Deserialize)]
pub struct DatabaseSection {
    /// PostgreSQL 连接地址
    pub url: String,
    /// 最大连接数
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_max_connections() -> u32 {
    10
}

/// 配置表目录
#[derive(Debug, Deserialize)]
pub struct TablesSection {
    /// Lua 源表目录；相对路径按配置文件所在目录解析，与启动时的工作目录无关
    pub dir: PathBuf,
}

impl GameConfig {
    pub fn load<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)?;
        let mut config: Self = toml::from_str(&content)?;
        if config.tables.dir.is_relative() {
            let base = path.parent().unwrap_or(Path::new(""));
            config.tables.dir = base.join(&config.tables.dir);
        }
        config.gateway.auth_token = resolve_internal_auth_token(config.gateway.auth_token)?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_auth_token_has_no_code_default() {
        let config: GameConfig = toml::from_str(
            r#"
[server]
instance_id = 1

[gateway]
addr = "127.0.0.1:17100"

[database]
url = "postgres://localhost/axmol"

[tables]
dir = "tables"
"#,
        )
        .unwrap();
        assert!(config.gateway.auth_token.is_empty());
    }
}
