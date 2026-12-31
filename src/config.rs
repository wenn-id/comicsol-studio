//! Studio configuration: one absolute data root, served on a loopback address by default.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use thiserror::Error;
use url::Url;

pub const DATA_ROOT_VAR: &str = "COMICSOL_STUDIO_DATA_ROOT";
pub const PUBLIC_ORIGIN_VAR: &str = "COMICSOL_STUDIO_PUBLIC_ORIGIN";
pub const HOST_VAR: &str = "COMICSOL_STUDIO_HOST";
pub const PORT_VAR: &str = "COMICSOL_STUDIO_PORT";
pub const ALLOW_BRIDGE_BIND_VAR: &str = "COMICSOL_STUDIO_ALLOW_BRIDGE_BIND";
pub const WEB_DIR_VAR: &str = "COMICSOL_STUDIO_WEB_DIR";
pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8766;

pub const OPENAI_KEY_VAR: &str = "OPENAI_API_KEY";
pub const ANTHROPIC_KEY_VAR: &str = "ANTHROPIC_API_KEY";
pub const OPENAI_IMAGE_MODEL_VAR: &str = "COMICSOL_STUDIO_OPENAI_IMAGE_MODEL";
pub const OPENAI_TEXT_MODEL_VAR: &str = "COMICSOL_STUDIO_OPENAI_TEXT_MODEL";
pub const ANTHROPIC_TEXT_MODEL_VAR: &str = "COMICSOL_STUDIO_ANTHROPIC_TEXT_MODEL";
pub const DEFAULT_OPENAI_IMAGE_MODEL: &str = "gpt-image-2";
pub const DEFAULT_OPENAI_TEXT_MODEL: &str = "gpt-5.4-mini";
pub const DEFAULT_ANTHROPIC_TEXT_MODEL: &str = "claude-opus-5-5";

fn model_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.:@/-]{0,127}$").expect("valid regex"))
}

fn public_dns_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z](?:[a-z0-9-]{0,61}[a-z0-9])?$",
        )
        .expect("valid regex")
    })
}

/// The requested configuration is unsafe or incomplete.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct ConfigError(pub String);

impl ConfigError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

pub fn is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    stripped
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Provider credentials read from the launching environment. Never sent to the page or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderKeys {
    pub openai: Option<String>,
    pub anthropic: Option<String>,
    pub openai_image_model: String,
    pub openai_text_model: String,
    pub anthropic_text_model: String,
}

impl Default for ProviderKeys {
    fn default() -> Self {
        Self {
            openai: None,
            anthropic: None,
            openai_image_model: DEFAULT_OPENAI_IMAGE_MODEL.to_string(),
            openai_text_model: DEFAULT_OPENAI_TEXT_MODEL.to_string(),
            anthropic_text_model: DEFAULT_ANTHROPIC_TEXT_MODEL.to_string(),
        }
    }
}

impl fmt::Debug for ProviderKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ProviderKeys(openai={}, anthropic={})",
            if self.openai.is_some() {
                "set"
            } else {
                "unset"
            },
            if self.anthropic.is_some() {
                "set"
            } else {
                "unset"
            }
        )
    }
}

impl ProviderKeys {
    pub fn from_env_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let get_model = |var: &str, default: &str| -> Result<String, ConfigError> {
            let value = env
                .get(var)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .unwrap_or(default)
                .to_string();
            if !model_id_regex().is_match(&value) {
                return Err(ConfigError::new(format!(
                    "{var} is not a valid model identifier"
                )));
            }
            Ok(value)
        };
        let clean = |var: &str| -> Option<String> {
            env.get(var)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Ok(Self {
            openai: clean(OPENAI_KEY_VAR),
            anthropic: clean(ANTHROPIC_KEY_VAR),
            openai_image_model: get_model(OPENAI_IMAGE_MODEL_VAR, DEFAULT_OPENAI_IMAGE_MODEL)?,
            openai_text_model: get_model(OPENAI_TEXT_MODEL_VAR, DEFAULT_OPENAI_TEXT_MODEL)?,
            anthropic_text_model: get_model(
                ANTHROPIC_TEXT_MODEL_VAR,
                DEFAULT_ANTHROPIC_TEXT_MODEL,
            )?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct StudioConfig {
    pub data_root: PathBuf,
    pub host: String,
    pub port: u16,
    pub keys: ProviderKeys,
    pub public_origin: Option<String>,
    pub allow_non_loopback: bool,
    pub web_dir: PathBuf,
}

impl StudioConfig {
    pub fn new(data_root: PathBuf) -> Result<Self, ConfigError> {
        Self::build(
            data_root,
            DEFAULT_HOST.to_string(),
            DEFAULT_PORT,
            ProviderKeys::default(),
            None,
            false,
            None,
        )
    }

    pub fn build(
        data_root: PathBuf,
        host: String,
        port: u16,
        keys: ProviderKeys,
        public_origin: Option<String>,
        allow_non_loopback: bool,
        web_dir: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        if !data_root.is_absolute() {
            return Err(ConfigError::new(format!(
                "{DATA_ROOT_VAR} must be an absolute path"
            )));
        }
        if !allow_non_loopback && !is_loopback(&host) {
            return Err(ConfigError::new("Studio serves loopback addresses only"));
        }
        if port == 0 {
            return Err(ConfigError::new("port must be between 1 and 65535"));
        }
        if let Some(origin) = &public_origin {
            validate_public_origin(origin)?;
        }
        let resolved_web_dir = match web_dir {
            Some(dir) => dir,
            None => default_web_dir(),
        };
        Ok(Self {
            data_root,
            host,
            port,
            keys,
            public_origin,
            allow_non_loopback,
            web_dir: resolved_web_dir,
        })
    }

    pub fn from_env_map(
        env: &HashMap<String, String>,
        data_root: Option<PathBuf>,
        port: Option<u16>,
    ) -> Result<Self, ConfigError> {
        let raw_root = match data_root {
            Some(p) => p,
            None => {
                let raw = env
                    .get(DATA_ROOT_VAR)
                    .map(|v| v.as_str())
                    .unwrap_or_default();
                if raw.is_empty() {
                    return Err(ConfigError::new(format!(
                        "set {DATA_ROOT_VAR} or pass --data-root"
                    )));
                }
                PathBuf::from(raw)
            }
        };

        let resolved_port = match port {
            Some(p) => p,
            None => {
                let raw_port = env.get(PORT_VAR).map(|v| v.trim()).unwrap_or_default();
                if raw_port.is_empty() {
                    DEFAULT_PORT
                } else {
                    let parsed: i64 = raw_port
                        .parse()
                        .map_err(|_| ConfigError::new(format!("{PORT_VAR} must be an integer")))?;
                    if !(1..=65535).contains(&parsed) {
                        return Err(ConfigError::new("port must be between 1 and 65535"));
                    }
                    parsed as u16
                }
            }
        };

        let allow_bridge = matches!(
            env.get(ALLOW_BRIDGE_BIND_VAR)
                .map(|v| v.trim().to_ascii_lowercase())
                .as_deref(),
            Some("1" | "true" | "yes")
        );
        let host = env
            .get(HOST_VAR)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_HOST.to_string());
        let public_origin = env
            .get(PUBLIC_ORIGIN_VAR)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let web_dir = env
            .get(WEB_DIR_VAR)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let keys = ProviderKeys::from_env_map(env)?;

        Self::build(
            raw_root,
            host,
            resolved_port,
            keys,
            public_origin,
            allow_bridge,
            web_dir,
        )
    }

    pub fn from_process_env(
        data_root: Option<PathBuf>,
        port: Option<u16>,
    ) -> Result<Self, ConfigError> {
        let env: HashMap<String, String> = std::env::vars().collect();
        Self::from_env_map(&env, data_root, port)
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_root.join("studio.sqlite3")
    }

    pub fn projects_root(&self) -> PathBuf {
        self.data_root.join("projects")
    }

    pub fn staging_root(&self) -> PathBuf {
        self.data_root.join("staging")
    }

    pub fn exports_root(&self) -> PathBuf {
        self.data_root.join("exports")
    }

    pub fn trash_root(&self) -> PathBuf {
        self.data_root.join("trash")
    }

    pub fn cache_root(&self) -> PathBuf {
        self.data_root.join("cache")
    }

    /// `Host` header values a browser on this machine (or configured public origin) sends.
    pub fn allowed_hosts(&self) -> HashSet<String> {
        let mut allowed = HashSet::new();
        for name in ["127.0.0.1", "localhost", "[::1]"] {
            allowed.insert(format!("{name}:{}", self.port));
            allowed.insert(name.to_string());
        }
        if let Some(origin) = &self.public_origin
            && let Ok(parsed) = Url::parse(origin)
            && let Some(host) = parsed.host_str()
        {
            allowed.insert(host.to_ascii_lowercase());
        }
        allowed
    }
}

fn validate_public_origin(origin: &str) -> Result<(), ConfigError> {
    let err = || {
        ConfigError::new(format!(
            "{PUBLIC_ORIGIN_VAR} must be a bare HTTPS origin, e.g. \
             https://studio.example.com (no path, port, or trailing slash)"
        ))
    };
    if !origin.starts_with("https://") {
        return Err(err());
    }
    let rest = &origin["https://".len()..];
    // Reject any slash, query, fragment, userinfo, or port in raw input.
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.contains(':')
    {
        return Err(err());
    }
    let parsed = Url::parse(origin).map_err(|_| err())?;
    let host = parsed.host_str().ok_or_else(err)?;
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || host != rest
        || !public_dns_regex().is_match(host)
    {
        return Err(err());
    }
    Ok(())
}

/// Locate the shipped `web/` directory across local dev, installed binaries, and containers.
pub fn default_web_dir() -> PathBuf {
    if let Ok(raw) = std::env::var(WEB_DIR_VAR) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let candidates: Vec<PathBuf> = vec![
        PathBuf::from("web"),
        PathBuf::from("comicsol_studio/web"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("comicsol_studio/web"),
    ];
    for candidate in &candidates {
        if candidate.join("index.html").is_file() {
            return candidate.clone();
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        for rel in ["web", "../share/comicsol-studio/web", "../../web"] {
            let p = parent.join(rel);
            if p.join("index.html").is_file() {
                return p;
            }
        }
    }
    Path::new("/usr/local/share/comicsol-studio/web").to_path_buf()
}
