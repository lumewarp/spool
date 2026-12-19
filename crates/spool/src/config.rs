//! YAML configuration loading and validation for `spool`.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

/// Default listen address when `bind` is omitted.
pub const DEFAULT_BIND: &str = "127.0.0.1:8787";

/// Default maximum HTTP request body size (16 MiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Default `allowed_hosts` for MCP Streamable HTTP host-header checks.
pub fn default_allowed_hosts() -> Vec<String> {
    vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "[::1]".to_owned(),
    ]
}

fn default_bind() -> String {
    DEFAULT_BIND.to_owned()
}

fn default_max_body_bytes() -> usize {
    DEFAULT_MAX_BODY_BYTES
}

fn default_ui() -> bool {
    true
}

/// Errors returned when loading or validating [`Config`].
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse YAML config: {0}")]
    Parse(#[from] yaml_serde::Error),

    #[error("invalid configuration: {0}")]
    Validation(String),
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    data_dir: PathBuf,
    #[serde(default = "default_bind")]
    bind: String,
    #[serde(default = "default_allowed_hosts")]
    allowed_hosts: Vec<String>,
    #[serde(default = "default_max_body_bytes")]
    max_body_bytes: usize,
    #[serde(default = "default_ui")]
    ui: bool,
    tokens: Vec<RawTokenConfig>,
}

#[derive(Debug, Deserialize)]
struct RawTokenConfig {
    name: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    token_env: Option<String>,
    #[serde(default)]
    read: Vec<String>,
    #[serde(default)]
    write: Vec<String>,
}

/// A validated token entry with its secret resolved.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedToken {
    pub name: String,
    pub secret: String,
    pub read: Vec<String>,
    pub write: Vec<String>,
}

impl fmt::Debug for ResolvedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedToken")
            .field("name", &self.name)
            .field("secret", &"<redacted>")
            .field("read", &self.read)
            .field("write", &self.write)
            .finish()
    }
}

/// Validated runtime configuration for the `spool` server.
#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub bind: String,
    pub allowed_hosts: Vec<String>,
    pub max_body_bytes: usize,
    /// Serve the static read-only web UI at `/ui` (default `true`).
    pub ui: bool,
    pub tokens: Vec<ResolvedToken>,
}

impl Config {
    /// Load and validate configuration from a YAML file on disk.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_yaml_str(&raw)
    }

    /// Parse and validate configuration from a YAML string.
    pub fn from_yaml_str(yaml: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = yaml_serde::from_str(yaml)?;
        Self::from_raw(raw)
    }

    fn from_raw(raw: RawConfig) -> Result<Self, ConfigError> {
        if raw.data_dir.as_os_str().is_empty() {
            return Err(ConfigError::Validation("data_dir must not be empty".into()));
        }
        if raw.bind.trim().is_empty() {
            return Err(ConfigError::Validation("bind must not be empty".into()));
        }
        if raw.max_body_bytes == 0 {
            return Err(ConfigError::Validation(
                "max_body_bytes must be greater than 0".into(),
            ));
        }
        if raw.tokens.is_empty() {
            return Err(ConfigError::Validation(
                "tokens list must not be empty".into(),
            ));
        }

        let mut seen_names = HashSet::with_capacity(raw.tokens.len());
        let mut tokens = Vec::with_capacity(raw.tokens.len());

        for entry in raw.tokens {
            if entry.name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "token name must not be empty".into(),
                ));
            }
            if !seen_names.insert(entry.name.clone()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate token name: '{}'",
                    entry.name
                )));
            }

            let secret = match (entry.token, entry.token_env) {
                (Some(t), None) => {
                    if t.is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "token '{}' has an empty secret",
                            entry.name
                        )));
                    }
                    t
                }
                (None, Some(env_var)) => {
                    if env_var.trim().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "token '{}' has an empty token_env",
                            entry.name
                        )));
                    }
                    let val = std::env::var(&env_var).map_err(|_| {
                        ConfigError::Validation(format!(
                            "token '{}' references unset environment variable '{env_var}'",
                            entry.name
                        ))
                    })?;
                    if val.is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "token '{}' environment variable '{env_var}' is empty",
                            entry.name
                        )));
                    }
                    val
                }
                (Some(_), Some(_)) => {
                    return Err(ConfigError::Validation(format!(
                        "token '{}' must specify only one of 'token' or 'token_env'",
                        entry.name
                    )));
                }
                (None, None) => {
                    return Err(ConfigError::Validation(format!(
                        "token '{}' must specify either 'token' or 'token_env'",
                        entry.name
                    )));
                }
            };

            let read = normalize_token_prefixes(&entry.name, "read", entry.read)?;
            let write = normalize_token_prefixes(&entry.name, "write", entry.write)?;

            tokens.push(ResolvedToken {
                name: entry.name,
                secret,
                read,
                write,
            });
        }

        Ok(Self {
            data_dir: raw.data_dir,
            bind: raw.bind,
            allowed_hosts: raw.allowed_hosts,
            max_body_bytes: raw.max_body_bytes,
            ui: raw.ui,
            tokens,
        })
    }
}

fn normalize_token_prefixes(
    token_name: &str,
    field: &str,
    prefixes: Vec<String>,
) -> Result<Vec<String>, ConfigError> {
    let mut normalized = Vec::with_capacity(prefixes.len());
    for raw in prefixes {
        if raw.starts_with('/') {
            return Err(ConfigError::Validation(format!(
                "token '{token_name}' {field} prefix '{raw}' must not start with '/'"
            )));
        }
        normalized.push(crate::auth::normalize_prefix(&raw));
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_config_with_defaults() {
        let yaml = r#"
data_dir: /tmp/spool-data
tokens:
  - name: admin
    token: secret-123
    read: [""]
    write: [""]
"#;
        let cfg = Config::from_yaml_str(yaml).unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/spool-data"));
        assert_eq!(cfg.bind, DEFAULT_BIND);
        assert_eq!(cfg.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
        assert_eq!(cfg.allowed_hosts, default_allowed_hosts());
        assert!(cfg.ui);
        assert_eq!(cfg.tokens.len(), 1);
        assert_eq!(cfg.tokens[0].name, "admin");
        assert_eq!(cfg.tokens[0].secret, "secret-123");
    }

    #[test]
    fn rejects_empty_tokens_and_duplicate_names() {
        let empty = r#"
data_dir: /tmp/spool-data
tokens: []
"#;
        assert!(matches!(
            Config::from_yaml_str(empty),
            Err(ConfigError::Validation(_))
        ));

        let dup = r#"
data_dir: /tmp/spool-data
tokens:
  - name: a
    token: t1
  - name: a
    token: t2
"#;
        assert!(matches!(
            Config::from_yaml_str(dup),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn rejects_both_or_neither_token_sources() {
        let both = r#"
data_dir: /tmp/spool-data
tokens:
  - name: a
    token: t1
    token_env: SOME_VAR
"#;
        assert!(matches!(
            Config::from_yaml_str(both),
            Err(ConfigError::Validation(_))
        ));

        let neither = r#"
data_dir: /tmp/spool-data
tokens:
  - name: a
"#;
        assert!(matches!(
            Config::from_yaml_str(neither),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn normalizes_trailing_slashes_and_rejects_leading_slash_prefixes() {
        let yaml = r#"
data_dir: /tmp/spool-data
tokens:
  - name: scoped
    token: tok-1
    read: ["", "proj/", "a/b//"]
    write: ["proj/drafts/"]
"#;
        let cfg = Config::from_yaml_str(yaml).unwrap();
        assert_eq!(cfg.tokens[0].read, vec!["", "proj", "a/b"]);
        assert_eq!(cfg.tokens[0].write, vec!["proj/drafts"]);

        let leading_slash = r#"
data_dir: /tmp/spool-data
tokens:
  - name: bad
    token: tok-2
    read: ["/proj"]
"#;
        assert!(matches!(
            Config::from_yaml_str(leading_slash),
            Err(ConfigError::Validation(_))
        ));

        let root_slash = r#"
data_dir: /tmp/spool-data
tokens:
  - name: bad
    token: tok-3
    write: ["/"]
"#;
        assert!(matches!(
            Config::from_yaml_str(root_slash),
            Err(ConfigError::Validation(_))
        ));
    }
}
