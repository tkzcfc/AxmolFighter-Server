use backend_framework::internal_auth::resolve_internal_auth_token;
use backend_framework::server_source::validate_instance_id;
use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::rules::SyncConfig;

/// 城镇服配置。
#[derive(Debug, Deserialize)]
pub struct TownConfig {
    /// 自身配置。
    #[serde(default)]
    pub server: ServerSection,
    /// 网关连接配置。
    #[serde(default)]
    pub gateway: GatewaySection,
    /// 城镇同步配置。
    #[serde(default)]
    pub sync: SyncSection,
    /// 配置表目录（必填）：场景地图 id 以 town 表为准。
    pub tables: TablesSection,
}

/// 配置表目录。
#[derive(Debug, Deserialize)]
pub struct TablesSection {
    /// Lua 源表目录；相对路径按配置文件所在目录解析，与启动时的工作目录无关。
    pub dir: PathBuf,
}

/// 服务器自身配置。
#[derive(Debug, Deserialize)]
pub struct ServerSection {
    /// 实例 ID（用于向网关注册）。
    #[serde(default = "default_instance_id")]
    pub instance_id: u32,
}

fn default_instance_id() -> u32 {
    1
}

/// 网关连接配置。
#[derive(Debug, Deserialize)]
pub struct GatewaySection {
    /// 网关 internal_listen 地址。
    #[serde(default = "default_gateway_addr")]
    pub addr: String,
    /// 断线重连间隔（秒）。
    #[serde(default = "default_reconnect_interval")]
    pub reconnect_interval: u64,
    /// Shared secret sent as ServerRegReq.auth_token.
    /// Missing values fail after the environment override is resolved.
    #[serde(default)]
    pub auth_token: String,
}

fn default_gateway_addr() -> String {
    "127.0.0.1:17100".to_string()
}

fn default_reconnect_interval() -> u64 {
    3
}

/// 城镇同步（移动校验 / 广播 / AOI）配置。
#[derive(Debug, Deserialize)]
pub struct SyncSection {
    /// 允许的最大移动速度（像素/秒）。
    #[serde(default = "default_max_speed")]
    pub max_speed: f32,
    /// 位移校验容差（相对 max_speed 的倍数）。
    #[serde(default = "default_tolerance")]
    pub tolerance: f32,
    /// 位移预算（token bucket）的突发时长（秒）：预算上限 = max_speed × tolerance × burst_seconds。
    #[serde(default = "default_burst_seconds")]
    pub burst_seconds: f32,
    /// 广播 tick 间隔（毫秒），默认 10 Hz。
    #[serde(default = "default_tick_ms")]
    pub tick_ms: u64,
    /// AOI 进入半径（地面 XZ 像素）。两个半径同时为 0 时整个场景可见。
    #[serde(default = "default_aoi_radius")]
    pub aoi_radius: f32,
    /// AOI 退出半径（地面 XZ 像素），开启时必须大于进入半径。
    #[serde(default = "default_aoi_radius")]
    pub aoi_leave_radius: f32,
}

fn default_max_speed() -> f32 {
    600.0
}

fn default_tolerance() -> f32 {
    1.5
}

fn default_burst_seconds() -> f32 {
    0.5
}

fn default_tick_ms() -> u64 {
    100
}

fn default_aoi_radius() -> f32 {
    0.0
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            instance_id: default_instance_id(),
        }
    }
}

impl Default for GatewaySection {
    fn default() -> Self {
        Self {
            addr: default_gateway_addr(),
            reconnect_interval: default_reconnect_interval(),
            auth_token: String::new(),
        }
    }
}

impl Default for SyncSection {
    fn default() -> Self {
        Self {
            max_speed: default_max_speed(),
            tolerance: default_tolerance(),
            burst_seconds: default_burst_seconds(),
            tick_ms: default_tick_ms(),
            aoi_radius: default_aoi_radius(),
            aoi_leave_radius: default_aoi_radius(),
        }
    }
}

impl SyncSection {
    pub(crate) fn to_sync_config(&self) -> anyhow::Result<SyncConfig> {
        let config = SyncConfig {
            max_speed: self.max_speed,
            tolerance: self.tolerance,
            burst_seconds: self.burst_seconds,
            tick_ms: self.tick_ms,
            aoi_radius: self.aoi_radius,
            aoi_leave_radius: self.aoi_leave_radius,
            bounds: None,
        };
        config.validate().map_err(anyhow::Error::msg)?;
        Ok(config)
    }
}

impl TownConfig {
    /// 配置文件必须存在：地图表目录没有合理的默认值。
    pub fn load<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)?;
        let mut config: Self = toml::from_str(&content)?;
        if config.tables.dir.is_relative() {
            let base = path.parent().unwrap_or(Path::new(""));
            config.tables.dir = base.join(&config.tables.dir);
        }
        config.gateway.auth_token = resolve_internal_auth_token(config.gateway.auth_token)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> anyhow::Result<()> {
        validate_instance_id(self.server.instance_id)?;
        if self.gateway.reconnect_interval == 0 {
            anyhow::bail!("gateway.reconnect_interval must be greater than 0");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_in_config_keeps_aoi_disabled_until_viewport_limits_are_known() {
        let config: TownConfig = toml::from_str(include_str!("../town.toml")).unwrap();
        let sync = config.sync.to_sync_config().unwrap();
        assert_eq!(sync.aoi_radius, 0.0);
        assert_eq!(sync.aoi_leave_radius, 0.0);
        assert_eq!(sync.tick_ms, 100);
    }

    #[test]
    fn positive_aoi_requires_explicit_valid_hysteresis_without_fallback() {
        for source in [
            "aoi_radius = 10.0",
            "aoi_leave_radius = 12.0",
            "aoi_radius = -1.0",
            "aoi_radius = nan\naoi_leave_radius = 12.0",
            "aoi_radius = 10.0\naoi_leave_radius = inf",
            "aoi_radius = 10.0\naoi_leave_radius = 10.0",
            "aoi_radius = 10.0\naoi_leave_radius = 9.0",
            "aoi_radius = 0.0001\naoi_leave_radius = 1.0",
            "aoi_radius = 0.0011\naoi_leave_radius = 0.0012",
            "aoi_radius = 1.0e30\naoi_leave_radius = 2.0e30",
        ] {
            let section: SyncSection = toml::from_str(source).unwrap();
            let error = section.to_sync_config().unwrap_err().to_string();
            assert!(
                error.starts_with("sync "),
                "unexpected error for {source}: {error}"
            );
        }
        let section: SyncSection =
            toml::from_str("aoi_radius = 4096.0\naoi_leave_radius = 4608.0").unwrap();
        let sync = section.to_sync_config().unwrap();
        assert_eq!(sync.aoi_radius, 4096.0);
        assert_eq!(sync.aoi_leave_radius, 4608.0);
    }

    #[test]
    fn checked_in_config_keeps_local_development_auth_token() {
        let config: TownConfig = toml::from_str(include_str!("../town.toml")).unwrap();
        assert_eq!(config.gateway.auth_token, "axmol-dev-internal-token");
        assert!(GatewaySection::default().auth_token.is_empty());
    }

    #[test]
    fn invalid_movement_budget_and_tick_config_are_rejected() {
        for source in [
            "max_speed = nan",
            "max_speed = 0.0",
            "tolerance = -1.0",
            "burst_seconds = inf",
            "burst_seconds = 0.0",
            "max_speed = 1.0e30\ntolerance = 1.0e30",
            "tick_ms = 0",
            "tick_ms = 9",
        ] {
            let section: SyncSection = toml::from_str(source).unwrap();
            assert!(
                section.to_sync_config().is_err(),
                "accepted invalid config: {source}"
            );
        }
    }

    fn parse_gateway_reconnect(reconnect_line: &str) -> TownConfig {
        toml::from_str(&format!(
            r#"
[tables]
dir = "tables"

[gateway]
addr = "127.0.0.1:17100"
{reconnect_line}
"#
        ))
        .unwrap()
    }

    #[test]
    fn instance_id_must_fit_a_concrete_target() {
        let mut config = parse_gateway_reconnect("");
        for id in [0, i32::MAX as u32] {
            config.server.instance_id = id;
            config.validate().unwrap();
        }
        for id in [i32::MAX as u32 + 1, u32::MAX] {
            config.server.instance_id = id;
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("server.instance_id"), "{error}");
        }
    }

    #[test]
    fn zero_reconnect_interval_is_rejected() {
        let error = parse_gateway_reconnect("reconnect_interval = 0\n")
            .validate()
            .unwrap_err()
            .to_string();
        assert_eq!(error, "gateway.reconnect_interval must be greater than 0");
    }

    #[test]
    fn missing_reconnect_interval_defaults_to_three() {
        let config = parse_gateway_reconnect("");
        assert_eq!(config.gateway.reconnect_interval, 3);
        config.validate().unwrap();
    }

    #[test]
    fn omitted_gateway_section_defaults_reconnect_interval_to_three() {
        let config: TownConfig = toml::from_str(
            r#"
[tables]
dir = "tables"
"#,
        )
        .unwrap();
        assert_eq!(config.gateway.reconnect_interval, 3);
        config.validate().unwrap();
    }

    #[test]
    fn positive_reconnect_interval_is_accepted() {
        // TOML 0.8 integer text is signed 64-bit; 1 / 3 / i64::MAX as u64 are loadable.
        for interval in [1_u64, 3, i64::MAX as u64] {
            let config = parse_gateway_reconnect(&format!("reconnect_interval = {interval}\n"));
            assert_eq!(config.gateway.reconnect_interval, interval);
            config.validate().unwrap();
        }
        // Runtime field is u64; u64::MAX is not TOML-loadable. Assign after parse so
        // validate does not clamp or reject values above the text domain.
        let mut config = parse_gateway_reconnect("reconnect_interval = 1\n");
        config.gateway.reconnect_interval = u64::MAX;
        config.validate().unwrap();
    }
}
