use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;

pub const DEFAULTS_TOML: &str = include_str!("../assets/defaults.toml");

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Config {
    pub theme: ThemeConfig,
    pub font: FontConfig,
    pub layout: LayoutConfig,
    pub shell: ShellConfig,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ThemeConfig {
    pub name: String,
    pub background: String,
    pub rosewater: String,
    pub flamingo: String,
    pub pink: String,
    pub mauve: String,
    pub red: String,
    pub maroon: String,
    pub peach: String,
    pub yellow: String,
    pub green: String,
    pub teal: String,
    pub sky: String,
    pub sapphire: String,
    pub blue: String,
    pub lavender: String,
    pub text: String,
    pub subtext1: String,
    pub subtext0: String,
    pub overlay2: String,
    pub overlay1: String,
    pub overlay0: String,
    pub surface2: String,
    pub surface1: String,
    pub surface0: String,
    pub base: String,
    pub mantle: String,
    pub crust: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct FontConfig {
    pub preference: Vec<String>,
    pub size_px: u16,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct LayoutConfig {
    pub padding_px: u16,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ShellConfig {
    pub default: ShellPolicy,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ShellPolicy {
    Powershell,
}

#[derive(Debug)]
pub enum ConfigError {
    Defaults(Box<toml::de::Error>),
    ReadUser {
        path: PathBuf,
        source: std::io::Error,
    },
    UserToml {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    Deserialize(Box<toml::de::Error>),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Defaults(source) => write!(formatter, "embedded defaults are invalid: {source}"),
            Self::ReadUser { path, source } => {
                write!(
                    formatter,
                    "could not read user config {}: {source}",
                    path.display()
                )
            }
            Self::UserToml { path, source } => {
                write!(
                    formatter,
                    "user config {} is invalid: {source}",
                    path.display()
                )
            }
            Self::Deserialize(source) => write!(formatter, "configuration is invalid: {source}"),
        }
    }
}

impl Error for ConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Defaults(source) | Self::Deserialize(source) => Some(source.as_ref()),
            Self::ReadUser { source, .. } => Some(source),
            Self::UserToml { source, .. } => Some(source.as_ref()),
        }
    }
}

impl Config {
    pub fn defaults() -> Result<Self, ConfigError> {
        toml::from_str(DEFAULTS_TOML).map_err(|source| ConfigError::Defaults(Box::new(source)))
    }

    pub fn load() -> Result<Self, ConfigError> {
        let mut value: toml::Value = DEFAULTS_TOML
            .parse()
            .map_err(|source| ConfigError::Defaults(Box::new(source)))?;

        if let Some(path) = user_config_path().filter(|candidate| candidate.is_file()) {
            let contents = fs::read_to_string(&path).map_err(|source| ConfigError::ReadUser {
                path: path.clone(),
                source,
            })?;
            let user_value = contents.parse().map_err(|source| ConfigError::UserToml {
                path,
                source: Box::new(source),
            })?;
            merge_toml(&mut value, user_value);
        }

        value
            .try_into()
            .map_err(|source| ConfigError::Deserialize(Box::new(source)))
    }
}

pub fn user_config_path() -> Option<PathBuf> {
    env::var_os("APPDATA")
        .or_else(|| env::var_os("LOCALAPPDATA"))
        .map(|directory| {
            PathBuf::from(directory)
                .join("WinGhost")
                .join("config.toml")
        })
}

fn merge_toml(base: &mut toml::Value, override_value: toml::Value) {
    match (base, override_value) {
        (toml::Value::Table(base_table), toml::Value::Table(override_table)) => {
            for (key, override_entry) in override_table {
                match base_table.get_mut(&key) {
                    Some(base_entry) => merge_toml(base_entry, override_entry),
                    None => {
                        base_table.insert(key, override_entry);
                    }
                }
            }
        }
        (base, override_value) => *base = override_value,
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, ShellPolicy};

    #[test]
    fn embedded_defaults_are_typed() {
        let config = Config::defaults().expect("embedded defaults must parse");

        assert_eq!(config.theme.background, "#1E1E2E");
        assert_eq!(
            config.font.preference,
            ["JetBrains Mono", "Cascadia Code", "Consolas"]
        );
        assert_eq!(config.font.size_px, 16);
        assert_eq!(config.layout.padding_px, 20);
        assert_eq!(config.shell.default, ShellPolicy::Powershell);
    }
}
