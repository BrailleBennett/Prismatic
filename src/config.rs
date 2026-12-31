use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use anyhow::{anyhow, bail, Context, Result};
use clap::ValueEnum;
use json_comments::StripComments;
use serde::{Deserialize, Serialize};
use tokio::fs;

pub const NEXUS_API_KEYS_URL: &str = "https://www.nexusmods.com/settings/api-keys";

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ProgressStyle {
    /// Update a single terminal line in place (falls back to line mode when redirected)
    #[default]
    Inline,
    /// Print clean newline progress updates every 10% (screen-reader / Braille friendly)
    Line,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Config {
    #[serde(default = "default_true")]
    pub is_first_run: bool,
    #[serde(default)]
    pub progress: ProgressStyle,
    #[serde(default)]
    pub github: GithubConfig,
    #[serde(default)]
    pub nexus: NexusConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            is_first_run: true,
            progress: ProgressStyle::default(),
            github: GithubConfig::default(),
            nexus: NexusConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct GithubConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct NexusConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub api_key: Option<String>,
}

const fn default_true() -> bool {
    true
}

impl Default for NexusConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_key: None,
        }
    }
}

impl Config {
    pub fn resolve_nexus_api_key(&self) -> Option<String> {
        self.resolve_nexus_api_key_with(std::env::var("NEXUS_API_KEY").ok())
    }

    fn resolve_nexus_api_key_with(&self, env_key: Option<String>) -> Option<String> {
        env_key
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
            .or_else(|| {
                self.nexus
                    .api_key
                    .as_deref()
                    .map(|key| key.trim().to_string())
                    .filter(|key| !key.is_empty())
            })
    }
}

pub fn default_config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|dir| dir.join(".config")))
            .map(|dir| dir.join("prismatic"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::home_dir().map(|dir| dir.join("Library").join("Application Support"))
            })
            .map(|dir| dir.join("prismatic"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|dir| dir.join(".config")))
            .map(|dir| dir.join("prismatic"))
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join("config.json"))
}

pub fn parse_config(contents: &str) -> Result<Config> {
    let stripped = contents.trim_start_matches('\u{feff}');
    serde_json::from_reader(StripComments::new(stripped.as_bytes()))
        .map_err(|err| anyhow!("Failed to parse config file: {err}"))
}

pub async fn load_config(
    explicit_path: Option<&Path>,
    allow_missing_explicit: bool,
) -> Result<(Config, Option<PathBuf>)> {
    if let Some(path) = explicit_path {
        if !path.is_file() {
            if allow_missing_explicit {
                return Ok((Config::default(), Some(path.to_path_buf())));
            }
            bail!("Config file not found: {}", path.display());
        }
        let contents = fs::read_to_string(path)
            .await
            .with_context(|| format!("Failed to read config file {}", path.display()))?;
        return Ok((parse_config(&contents)?, Some(path.to_path_buf())));
    }

    let default_path = default_config_path();
    if let Some(path) = default_path.as_deref() {
        if path.is_file() {
            let contents = fs::read_to_string(path)
                .await
                .with_context(|| format!("Failed to read config file {}", path.display()))?;
            return Ok((parse_config(&contents)?, Some(path.to_path_buf())));
        }
    }

    Ok((Config::default(), default_path))
}

pub async fn save_config(path: &Path, config: &Config) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Failed to create config directory {}", parent.display()))?;
        }
    }
    let serialized = serde_json::to_string_pretty(config)?;
    fs::write(path, format!("{serialized}\n"))
        .await
        .with_context(|| format!("Failed to write config file {}", path.display()))?;
    Ok(())
}

pub async fn run_setup_wizard(config: &mut Config, config_path: Option<&Path>) -> Result<()> {
    let mut updated = config.clone();
    let completed = tokio::task::spawn_blocking(move || -> Result<(Config, bool)> {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let stderr = std::io::stderr();
        let mut writer = stderr.lock();
        let finished = run_setup_wizard_io(
            &mut updated,
            &mut reader,
            &mut writer,
            crate::update::open_url_in_browser,
        )?;
        Ok((updated, finished))
    })
    .await??;

    let (updated_config, finished) = completed;
    *config = updated_config;
    if !finished {
        return Ok(());
    }

    if let Some(path) = config_path {
        save_config(path, config).await?;
        eprintln!("Saved configuration to {}", path.display());
    } else {
        eprintln!(
            "Could not determine a default config path to save settings; pass -c <path> or set NEXUS_API_KEY."
        );
    }
    Ok(())
}

fn run_setup_wizard_io<R, W, F>(
    config: &mut Config,
    reader: &mut R,
    writer: &mut W,
    mut open_url: F,
) -> Result<bool>
where
    R: BufRead,
    W: Write,
    F: FnMut(&str) -> Result<()>,
{
    writeln!(writer, "Welcome to prismatic! Let's configure Nexus Mods.")?;
    writeln!(
        writer,
        "A Personal API Key (available to both free and Premium accounts) is needed to update Nexus mods."
    )?;

    loop {
        write!(
            writer,
            "Press Enter to open {NEXUS_API_KEYS_URL} in your browser (or type 'skip' and press Enter): "
        )?;
        writer.flush()?;

        let mut open_choice = String::new();
        if reader.read_line(&mut open_choice)? == 0 {
            return Ok(false);
        }
        match open_choice.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" | "o" | "open" => {
                match open_url(NEXUS_API_KEYS_URL) {
                    Ok(()) => writeln!(writer, "Opened {NEXUS_API_KEYS_URL} in your browser.")?,
                    Err(err) => writeln!(
                        writer,
                        "Could not open browser automatically ({err}). Open this URL manually:\n  {NEXUS_API_KEYS_URL}"
                    )?,
                }
                break;
            }
            "s" | "skip" | "n" | "no" => break,
            _ => {
                writeln!(
                    writer,
                    "Invalid input. Press Enter to open the API keys page, or type 'skip' to continue without opening it."
                )?;
            }
        }
    }

    loop {
        write!(
            writer,
            "Paste your Nexus Personal API Key (type 'open' to open the page, or press Enter to leave unset): "
        )?;
        writer.flush()?;

        let mut key_input = String::new();
        if reader.read_line(&mut key_input)? == 0 {
            return Ok(false);
        }
        let trimmed_key = key_input.trim();
        if trimmed_key.eq_ignore_ascii_case("open") {
            match open_url(NEXUS_API_KEYS_URL) {
                Ok(()) => writeln!(writer, "Opened {NEXUS_API_KEYS_URL} in your browser.")?,
                Err(err) => writeln!(
                    writer,
                    "Could not open browser automatically ({err}). Open this URL manually:\n  {NEXUS_API_KEYS_URL}"
                )?,
            }
            continue;
        }
        if !trimmed_key.is_empty() {
            config.nexus.api_key = Some(trimmed_key.to_string());
        }
        break;
    }

    config.is_first_run = false;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use super::*;

    #[test]
    fn parses_config_with_comments_and_defaults() {
        let raw = "\u{feff}{\n  // Nexus settings\n  \"nexus\": {\n    \"api_key\": \"  secret-key  \"\n  }\n}";
        let config = parse_config(raw).expect("valid jsonc config should parse");
        assert!(config.is_first_run);
        assert!(config.github.enabled);
        assert!(config.nexus.enabled);
        assert_eq!(config.nexus.api_key.as_deref(), Some("  secret-key  "));
        assert_eq!(
            config.resolve_nexus_api_key_with(None).as_deref(),
            Some("secret-key")
        );
    }

    #[test]
    fn allows_disabling_sources_in_config() {
        let raw = r#"{ "is_first_run": false, "progress": "line", "github": { "enabled": false }, "nexus": { "enabled": false } }"#;
        let config = parse_config(raw).expect("valid config should parse");
        assert!(!config.is_first_run);
        assert_eq!(config.progress, ProgressStyle::Line);
        assert!(!config.github.enabled);
        assert!(!config.nexus.enabled);
        assert_eq!(config.resolve_nexus_api_key_with(None), None);
    }

    #[test]
    fn env_var_overrides_config_api_key() {
        let config = Config {
            is_first_run: false,
            progress: ProgressStyle::Inline,
            github: GithubConfig::default(),
            nexus: NexusConfig {
                enabled: true,
                api_key: Some("from-file".into()),
            },
        };
        assert_eq!(
            config
                .resolve_nexus_api_key_with(Some("  from-env  ".into()))
                .as_deref(),
            Some("from-env")
        );
        assert_eq!(
            config
                .resolve_nexus_api_key_with(Some("   ".into()))
                .as_deref(),
            Some("from-file")
        );
    }

    #[test]
    fn setup_wizard_opens_url_on_enter_and_saves_key() {
        let mut config = Config::default();
        let mut reader = Cursor::new("\nmy-nexus-api-key\n");
        let mut writer = Vec::new();
        let mut opened: Option<String> = None;

        let finished = run_setup_wizard_io(&mut config, &mut reader, &mut writer, |url| {
            opened = Some(url.to_string());
            Ok(())
        })
        .expect("wizard should succeed");

        assert!(finished);
        assert!(!config.is_first_run);
        assert_eq!(opened.as_deref(), Some(NEXUS_API_KEYS_URL));
        assert_eq!(config.nexus.api_key.as_deref(), Some("my-nexus-api-key"));
    }

    #[test]
    fn setup_wizard_skips_opening_browser_and_allows_blank_key() {
        let mut config = Config::default();
        let mut reader = Cursor::new("skip\n\n");
        let mut writer = Vec::new();
        let mut opened = false;

        let finished = run_setup_wizard_io(&mut config, &mut reader, &mut writer, |_| {
            opened = true;
            Ok(())
        })
        .expect("wizard should succeed");

        assert!(finished);
        assert!(!config.is_first_run);
        assert!(!opened);
        assert_eq!(config.nexus.api_key, None);
    }

    #[test]
    fn setup_wizard_reprompts_on_invalid_open_choice_and_supports_open_at_key_prompt() {
        let mut config = Config::default();
        let mut reader = Cursor::new("oops\nskip\nopen\nreal-key\n");
        let mut writer = Vec::new();
        let mut open_count = 0;

        let finished = run_setup_wizard_io(&mut config, &mut reader, &mut writer, |_| {
            open_count += 1;
            Ok(())
        })
        .expect("wizard should succeed");

        assert!(finished);
        assert!(!config.is_first_run);
        assert_eq!(open_count, 1);
        assert_eq!(config.nexus.api_key.as_deref(), Some("real-key"));
        let output = String::from_utf8(writer).expect("output should be utf-8");
        assert!(output.contains("Invalid input."));
    }
}
