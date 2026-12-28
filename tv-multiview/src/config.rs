use crate::domain::Host;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fmt, fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;
use thiserror::Error;

const CONFIG_ENV: &str = "TV_MULTIVIEW_CONFIG";

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct CertificateFingerprint([u8; 32]);

impl CertificateFingerprint {
    pub fn from_certificate(certificate: &[u8]) -> Self {
        Self(Sha256::digest(certificate).into())
    }

    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        let mut bytes = [0_u8; 32];
        let mut fields = value.split(':');
        for byte in &mut bytes {
            let field = fields.next().ok_or(ConfigError::InvalidTvCertFingerprint)?;
            if field.len() != 2 || !field.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ConfigError::InvalidTvCertFingerprint);
            }
            *byte =
                u8::from_str_radix(field, 16).map_err(|_| ConfigError::InvalidTvCertFingerprint)?;
        }
        if fields.next().is_some() {
            return Err(ConfigError::InvalidTvCertFingerprint);
        }
        Ok(Self(bytes))
    }

    pub fn constant_time_eq(&self, other: &Self) -> bool {
        bool::from(self.0.ct_eq(&other.0))
    }
}

impl fmt::Debug for CertificateFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CertificateFingerprint(")?;
        for (index, byte) in self.0.iter().enumerate() {
            if index != 0 {
                formatter.write_str(":")?;
            }
            write!(formatter, "{byte:02x}")?;
        }
        formatter.write_str(")")
    }
}

impl fmt::Display for CertificateFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if index != 0 {
                formatter.write_str(":")?;
            }
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    pub bind_address: SocketAddr,
    pub tv_ip: IpAddr,
    pub tv_cert_fingerprint: String,
    pub server_host: Host,
    pub controller_token: String,
    pub client_key_path: PathBuf,
    pub inputs: BTreeMap<Host, String>,
    #[serde(default)]
    pub wake_on_lan: BTreeMap<Host, String>,
    #[serde(default)]
    pub timeouts: Timeouts,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Timeouts {
    pub command_ms: u64,
    pub observation_ms: u64,
    pub grant_ms: u64,
    pub wake_ms: u64,
    pub lease_ms: u64,
    pub signal_poll_ms: u64,
    pub reconnect_initial_ms: u64,
    pub reconnect_max_ms: u64,
    pub keepalive_ms: u64,
    pub keepalive_timeout_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            command_ms: 10_000,
            observation_ms: 5_000,
            grant_ms: 5_000,
            wake_ms: 60_000,
            lease_ms: 15_000,
            signal_poll_ms: 10_000,
            reconnect_initial_ms: 1_000,
            reconnect_max_ms: 60_000,
            keepalive_ms: 10_000,
            keepalive_timeout_ms: 30_000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub command_queue: usize,
    pub safety_queue: usize,
    pub retained_requests: usize,
    pub reconnect_alert_after: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            command_queue: 64,
            safety_queue: 16,
            retained_requests: 32,
            reconnect_alert_after: 10,
        }
    }
}

impl DaemonConfig {
    pub fn load() -> Result<Self, ConfigError> {
        let path = match env::var_os(CONFIG_ENV) {
            Some(path) => PathBuf::from(path),
            None => {
                let home = env::var_os("HOME").ok_or(ConfigError::HomeMissing)?;
                PathBuf::from(home)
                    .join(".config")
                    .join("tv-multiview")
                    .join("config.toml")
            }
        };
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let contents = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config: Self = toml::from_str(&contents)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.tv_cert_fingerprint()?;
        if self.controller_token.is_empty() {
            return Err(ConfigError::EmptyControllerToken);
        }
        let server_input = self
            .inputs
            .get(&self.server_host)
            .ok_or(ConfigError::MissingInput(self.server_host))?;
        if server_input.trim().is_empty() {
            return Err(ConfigError::EmptyInput(self.server_host));
        }
        for (host, input) in &self.inputs {
            if input.trim().is_empty() {
                return Err(ConfigError::EmptyInput(*host));
            }
        }
        for (name, value) in [
            ("command_ms", self.timeouts.command_ms),
            ("observation_ms", self.timeouts.observation_ms),
            ("grant_ms", self.timeouts.grant_ms),
            ("wake_ms", self.timeouts.wake_ms),
            ("lease_ms", self.timeouts.lease_ms),
            ("signal_poll_ms", self.timeouts.signal_poll_ms),
            ("reconnect_initial_ms", self.timeouts.reconnect_initial_ms),
            ("reconnect_max_ms", self.timeouts.reconnect_max_ms),
            ("keepalive_ms", self.timeouts.keepalive_ms),
            ("keepalive_timeout_ms", self.timeouts.keepalive_timeout_ms),
        ] {
            if value == 0 {
                return Err(ConfigError::ZeroTimeout(name));
            }
        }
        for (name, value) in [
            ("command_queue", self.limits.command_queue),
            ("safety_queue", self.limits.safety_queue),
            ("retained_requests", self.limits.retained_requests),
            ("reconnect_alert_after", self.limits.reconnect_alert_after),
        ] {
            if value == 0 {
                return Err(ConfigError::ZeroLimit(name));
            }
        }
        Ok(())
    }

    pub fn tv_cert_fingerprint(&self) -> Result<CertificateFingerprint, ConfigError> {
        CertificateFingerprint::parse(&self.tv_cert_fingerprint)
    }

    pub fn input_for(&self, host: Host) -> Option<&str> {
        self.inputs.get(&host).map(String::as_str)
    }

    pub fn display_hosts(&self) -> BTreeSet<Host> {
        self.inputs.keys().copied().collect()
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("HOME is unset and {CONFIG_ENV} was not provided")]
    HomeMissing,
    #[error("failed to read configuration {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid TOML configuration: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("tv_cert_fingerprint must be a colon-separated 32-byte SHA-256 hex digest")]
    InvalidTvCertFingerprint,
    #[error("controller_token must not be empty")]
    EmptyControllerToken,
    #[error("missing HDMI input mapping for server host {0}")]
    MissingInput(Host),
    #[error("HDMI input mapping for {0} is empty")]
    EmptyInput(Host),
    #[error("timeout {0} must be greater than zero")]
    ZeroTimeout(&'static str),
    #[error("limit {0} must be greater than zero")]
    ZeroLimit(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_FINGERPRINT: &str = "00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:01:23:45:67:89:ab:cd:ef:fe:dc:ba:98:76:54:32:10";

    const VALID: &str = r#"
bind_address = "127.0.0.1:8765"
tv_ip = "192.0.2.10"
tv_cert_fingerprint = "00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:01:23:45:67:89:ab:cd:ef:fe:dc:ba:98:76:54:32:10"
server_host = "controller"
controller_token = "test-token"
client_key_path = "/tmp/key.sqlite"

[inputs]
controller = "HDMI_4"
right = "HDMI_3"
left = "HDMI_2"
"#;

    #[test]
    fn parses_complete_configuration() {
        let config: DaemonConfig = toml::from_str(VALID).unwrap();
        config.validate().unwrap();
        assert_eq!(config.server_host, Host::Controller);
        assert_eq!(config.input_for(Host::Left), Some("HDMI_2"));
        assert_eq!(
            config.tv_cert_fingerprint().unwrap().to_string(),
            VALID_FINGERPRINT
        );
    }

    #[test]
    fn parses_uppercase_tv_cert_fingerprint() {
        let mut config: DaemonConfig = toml::from_str(VALID).unwrap();
        config.tv_cert_fingerprint = VALID_FINGERPRINT.to_ascii_uppercase();
        config.validate().unwrap();
        assert_eq!(
            config.tv_cert_fingerprint().unwrap(),
            CertificateFingerprint::parse(VALID_FINGERPRINT).unwrap()
        );
    }

    #[test]
    fn rejects_missing_tv_cert_fingerprint_field() {
        let without_fp = VALID.replace(
            &format!("tv_cert_fingerprint = \"{VALID_FINGERPRINT}\"\n"),
            "",
        );
        assert!(toml::from_str::<DaemonConfig>(&without_fp).is_err());
    }

    #[test]
    fn rejects_empty_or_malformed_tv_cert_fingerprint() {
        for invalid in [
            "",
            "00:11:22",
            &format!("{VALID_FINGERPRINT}:00"),
            &VALID_FINGERPRINT.replace("ff", "zz"),
            &VALID_FINGERPRINT.replace("00", "+0"),
            &VALID_FINGERPRINT.replace(':', ""),
            &format!(" {VALID_FINGERPRINT}"),
        ] {
            let mut config: DaemonConfig = toml::from_str(VALID).unwrap();
            config.tv_cert_fingerprint = invalid.to_string();
            assert!(
                matches!(
                    config.validate(),
                    Err(ConfigError::InvalidTvCertFingerprint)
                ),
                "expected InvalidTvCertFingerprint for {invalid:?}"
            );
        }
    }

    #[test]
    fn accepts_remote_host_without_display_route() {
        let config: DaemonConfig = toml::from_str(&VALID.replace("right = \"HDMI_3\"\n", ""))
            .expect("syntactically valid");
        config.validate().unwrap();
        assert_eq!(config.input_for(Host::Right), None);
    }

    #[test]
    fn rejects_missing_server_mapping() {
        let config: DaemonConfig = toml::from_str(&VALID.replace("controller = \"HDMI_4\"\n", ""))
            .expect("syntactically valid");
        assert!(matches!(
            config.validate(),
            Err(ConfigError::MissingInput(Host::Controller))
        ));
    }

    #[test]
    fn rejects_zero_deadline() {
        let mut config: DaemonConfig = toml::from_str(VALID).unwrap();
        config.timeouts.grant_ms = 0;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroTimeout("grant_ms"))
        ));
    }

    #[test]
    fn rejects_zero_reconnect_alert_threshold() {
        let mut config: DaemonConfig = toml::from_str(VALID).unwrap();
        config.limits.reconnect_alert_after = 0;
        assert!(matches!(
            config.validate(),
            Err(ConfigError::ZeroLimit("reconnect_alert_after"))
        ));
    }
}
