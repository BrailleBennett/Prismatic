use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use anyhow::{anyhow, bail, Context, Result};
use clap::ValueEnum;
use json_comments::StripComments;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::fs;

pub const NEXUS_API_KEYS_URL: &str = "https://www.nexusmods.com/settings/api-keys";
const NEXUS_VALIDATE_URL: &str = "https://api.nexusmods.com/v1/users/validate.json";
const NEXUS_V3_VALIDATE_FALLBACK_URL: &str = "https://api.nexusmods.com/v3/content-settings";
const APP_NAME: &str = env!("CARGO_PKG_NAME");
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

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
    pub mods_dir: Option<PathBuf>,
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
            mods_dir: None,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexusAccountInfo {
    pub name: Option<String>,
    pub is_premium: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct NexusValidateResponse {
    name: Option<String>,
    is_premium: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct NexusValidateError {
    message: Option<String>,
    detail: Option<String>,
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

    pub fn resolve_mods_dir(&self, cli_override: Option<PathBuf>) -> Option<PathBuf> {
        cli_override
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| {
                self.mods_dir
                    .clone()
                    .filter(|p| !p.as_os_str().is_empty())
            })
            .or_else(detect_default_mods_dir)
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

fn parse_steam_library_paths(vdf: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in vdf.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("\"path\"") else {
            continue;
        };
        let rest = rest.trim();
        if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            let unescaped = inner.replace("\\\\", "\\");
            if !unescaped.is_empty() {
                paths.push(PathBuf::from(unescaped));
            }
        }
    }
    paths
}

fn mods_dir_in_steam_library(library: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        library
            .join("steamapps")
            .join("common")
            .join("Stardew Valley")
            .join("Contents")
            .join("MacOS")
            .join("Mods")
    }
    #[cfg(not(target_os = "macos"))]
    {
        library
            .join("steamapps")
            .join("common")
            .join("Stardew Valley")
            .join("Mods")
    }
}

fn candidate_mods_dirs() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut steam_roots = Vec::new();

    #[cfg(target_os = "windows")]
    {
        let default_steam = PathBuf::from(r"C:\Program Files (x86)\Steam");
        steam_roots.push(default_steam.clone());
        candidates.push(mods_dir_in_steam_library(&default_steam));
        candidates.push(PathBuf::from(
            r"C:\Program Files (x86)\GOG Galaxy\Games\Stardew Valley\Mods",
        ));
        candidates.push(PathBuf::from(r"C:\XboxGames\Stardew Valley\Content\Mods"));
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::home_dir() {
            let default_steam = home.join("Library/Application Support/Steam");
            steam_roots.push(default_steam.clone());
            candidates.push(mods_dir_in_steam_library(&default_steam));
        }
        candidates.push(PathBuf::from(
            "/Applications/Stardew Valley.app/Contents/MacOS/Mods",
        ));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(home) = std::env::home_dir() {
            for rel in [
                ".steam/steam",
                ".local/share/Steam",
                ".var/app/com.valvesoftware.Steam/.local/share/Steam",
            ] {
                let root = home.join(rel);
                steam_roots.push(root.clone());
                candidates.push(mods_dir_in_steam_library(&root));
            }
        }
    }

    for steam_root in steam_roots {
        let vdf_path = steam_root.join("steamapps").join("libraryfolders.vdf");
        if let Ok(contents) = std::fs::read_to_string(vdf_path) {
            for library in parse_steam_library_paths(&contents) {
                let candidate = mods_dir_in_steam_library(&library);
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
        }
    }

    candidates
}

pub fn detect_default_mods_dir() -> Option<PathBuf> {
    let candidates = candidate_mods_dirs();
    if let Some(existing) = candidates.iter().find(|path| path.is_dir()) {
        return Some(existing.clone());
    }
    if let Some(existing_game) = candidates
        .iter()
        .find(|path| path.parent().is_some_and(Path::is_dir))
    {
        return Some(existing_game.clone());
    }
    candidates.into_iter().next()
}

#[cfg(test)]
fn parse_config(contents: &str) -> Result<Config> {
    let stripped = contents.trim_start_matches('\u{feff}');
    serde_json::from_reader(StripComments::new(stripped.as_bytes()))
        .map_err(|err| anyhow!("Failed to parse config file: {err}"))
}

fn has_missing_fields(raw: &serde_json::Value, canonical: &serde_json::Value) -> bool {
    match (raw, canonical) {
        (serde_json::Value::Object(raw_map), serde_json::Value::Object(canon_map)) => {
            canon_map.iter().any(|(key, canon_val)| {
                let Some(raw_val) = raw_map.get(key) else {
                    return true;
                };
                if raw_val.is_null() && !canon_val.is_null() {
                    return true;
                }
                has_missing_fields(raw_val, canon_val)
            })
        }
        _ => false,
    }
}

fn parse_config_with_backfill_check(
    contents: &str,
    detected_mods_dir: Option<PathBuf>,
) -> Result<(Config, bool)> {
    let stripped = contents.trim_start_matches('\u{feff}');
    let raw_value: serde_json::Value =
        serde_json::from_reader(StripComments::new(stripped.as_bytes()))
            .map_err(|err| anyhow!("Failed to parse config file: {err}"))?;
    let mut config: Config = serde_json::from_value(raw_value.clone())
        .map_err(|err| anyhow!("Failed to parse config file: {err}"))?;
    if config
        .mods_dir
        .as_ref()
        .is_none_or(|p| p.as_os_str().is_empty())
    {
        config.mods_dir = detected_mods_dir;
    }
    let canonical = serde_json::to_value(&config)?;
    let needs_backfill = has_missing_fields(&raw_value, &canonical);
    Ok((config, needs_backfill))
}

async fn load_and_backfill_file(path: &Path) -> Result<Config> {
    let contents = fs::read_to_string(path)
        .await
        .with_context(|| format!("Failed to read config file {}", path.display()))?;
    let (config, needs_backfill) =
        parse_config_with_backfill_check(&contents, detect_default_mods_dir())?;
    if needs_backfill {
        if let Err(err) = save_config(path, &config).await {
            eprintln!("Warning: could not backfill config file {}: {err}", path.display());
        }
    }
    Ok(config)
}

pub async fn load_config(
    explicit_path: Option<&Path>,
    allow_missing_explicit: bool,
) -> Result<(Config, Option<PathBuf>)> {
    if let Some(path) = explicit_path {
        if !path.is_file() {
            if allow_missing_explicit {
                let config = Config {
                    mods_dir: detect_default_mods_dir(),
                    ..Config::default()
                };
                return Ok((config, Some(path.to_path_buf())));
            }
            bail!("Config file not found: {}", path.display());
        }
        return Ok((load_and_backfill_file(path).await?, Some(path.to_path_buf())));
    }

    let default_path = default_config_path();
    if let Some(path) = default_path.as_deref() {
        if path.is_file() {
            return Ok((load_and_backfill_file(path).await?, Some(path.to_path_buf())));
        }
    }

    let config = Config {
        mods_dir: detect_default_mods_dir(),
        ..Config::default()
    };
    Ok((config, default_path))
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

fn extract_validate_error_message(body: &str) -> Option<String> {
    let err = serde_json::from_str::<NexusValidateError>(body).ok()?;
    err.message
        .or(err.detail)
        .filter(|msg| !msg.trim().is_empty())
}

fn parse_validate_response(status: StatusCode, body: &str) -> Result<NexusAccountInfo> {
    if status.is_success() {
        let parsed: NexusValidateResponse = serde_json::from_str(body)
            .map_err(|err| anyhow!("Unexpected response from Nexus validation API: {err}"))?;
        return Ok(NexusAccountInfo {
            name: parsed.name.filter(|n| !n.trim().is_empty()),
            is_premium: parsed.is_premium,
        });
    }

    let message = extract_validate_error_message(body);
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        if let Some(msg) = message {
            bail!("Invalid Nexus API key ({msg})");
        }
        bail!("Invalid Nexus API key ({status})");
    }
    if let Some(msg) = message {
        bail!("Nexus API validation failed ({status}): {msg}");
    }
    bail!("Nexus API validation failed ({status})")
}

fn parse_v3_fallback_validate_response(status: StatusCode, body: &str) -> Result<NexusAccountInfo> {
    if status.is_success() {
        return Ok(NexusAccountInfo {
            name: None,
            is_premium: None,
        });
    }
    let message = extract_validate_error_message(body);
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        if let Some(msg) = message {
            bail!("Invalid Nexus API key ({msg})");
        }
        bail!("Invalid Nexus API key ({status})");
    }
    if let Some(msg) = message {
        bail!("Nexus API validation failed ({status}): {msg}");
    }
    bail!("Nexus API validation failed ({status})")
}

pub async fn validate_nexus_api_key(api_key: &str) -> Result<NexusAccountInfo> {
    if api_key.chars().any(char::is_control) {
        bail!("Invalid Nexus API key (contains control characters)");
    }
    let client = crate::update::reqwest_client();
    let response = client
        .get(NEXUS_VALIDATE_URL)
        .header("apikey", api_key)
        .header("Application-Name", APP_NAME)
        .header("Application-Version", APP_VERSION)
        .send()
        .await
        .context("Could not reach Nexus Mods to validate API key")?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
        let fallback = client
            .get(NEXUS_V3_VALIDATE_FALLBACK_URL)
            .header("apikey", api_key)
            .header("Application-Name", APP_NAME)
            .header("Application-Version", APP_VERSION)
            .send()
            .await
            .context("Could not reach Nexus Mods v3 API to validate API key")?;
        let fb_status = fallback.status();
        let fb_body = fallback.text().await?;
        return parse_v3_fallback_validate_response(fb_status, &fb_body);
    }
    let body = response.text().await?;
    parse_validate_response(status, &body)
}

pub async fn run_setup_wizard(config: &mut Config, config_path: Option<&Path>) -> Result<()> {
    if config.mods_dir.is_none() {
        config.mods_dir = detect_default_mods_dir();
    }
    let mut updated = config.clone();
    let handle = tokio::runtime::Handle::current();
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
            |key| handle.block_on(validate_nexus_api_key(key)),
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

fn run_setup_wizard_io<R, W, F, V>(
    config: &mut Config,
    reader: &mut R,
    writer: &mut W,
    mut open_url: F,
    mut validate_key: V,
) -> Result<bool>
where
    R: BufRead,
    W: Write,
    F: FnMut(&str) -> Result<()>,
    V: FnMut(&str) -> Result<NexusAccountInfo>,
{
    writeln!(writer, "Welcome to prismatic! Let's configure Nexus Mods.")?;
    if let Some(mods_dir) = config.mods_dir.as_deref() {
        writeln!(writer, "Detected Stardew Valley Mods folder: {}", mods_dir.display())?;
    }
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
        if trimmed_key.is_empty() {
            break;
        }

        writeln!(writer, "Validating API key with Nexus Mods...")?;
        writer.flush()?;
        match validate_key(trimmed_key) {
            Ok(account) => {
                match (account.name, account.is_premium) {
                    (Some(name), Some(is_premium)) => {
                        let tier = if is_premium { "Premium" } else { "Free" };
                        writeln!(
                            writer,
                            "API key accepted! Signed in as {name} ({tier} account)."
                        )?;
                    }
                    (Some(name), None) => {
                        writeln!(writer, "API key accepted! Signed in as {name}.")?;
                    }
                    _ => {
                        writeln!(writer, "API key accepted!")?;
                    }
                }
                config.nexus.api_key = Some(trimmed_key.to_string());
                break;
            }
            Err(err) => {
                writeln!(writer, "{err}. Please try again.")?;
            }
        }
    }

    config.is_first_run = false;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use super::*;

    #[allow(clippy::unnecessary_wraps)]
    fn ok_validator(_key: &str) -> Result<NexusAccountInfo> {
        Ok(NexusAccountInfo {
            name: Some("TestUser".into()),
            is_premium: Some(false),
        })
    }

    #[test]
    fn parses_config_with_comments_and_defaults() {
        let raw = "\u{feff}{\n  // Nexus settings\n  \"mods_dir\": \"D:/Games/Stardew Valley/Mods\",\n  \"nexus\": {\n    \"api_key\": \"  secret-key  \"\n  }\n}";
        let config = parse_config(raw).expect("valid jsonc config should parse");
        assert!(config.is_first_run);
        assert_eq!(
            config.mods_dir,
            Some(PathBuf::from("D:/Games/Stardew Valley/Mods"))
        );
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
            mods_dir: None,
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
    fn parses_steam_library_folders_vdf() {
        let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path"		"C:\\Program Files (x86)\\Steam"
    }
    "1"
    {
        "path"		"D:\\SteamLibrary"
    }
}
"#;
        let libs = parse_steam_library_paths(vdf);
        assert_eq!(
            libs,
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from(r"D:\SteamLibrary"),
            ]
        );
    }

    #[test]
    fn parses_nexus_validation_responses() {
        let ok = parse_validate_response(
            StatusCode::OK,
            r#"{"user_id":42,"name":"BrailleBennett","is_premium":false}"#,
        )
        .expect("valid key response should parse");
        assert_eq!(
            ok,
            NexusAccountInfo {
                name: Some("BrailleBennett".into()),
                is_premium: Some(false),
            }
        );

        let err = parse_validate_response(
            StatusCode::UNAUTHORIZED,
            r#"{"message":"Please provide a valid API Key"}"#,
        )
        .expect_err("401 should fail");
        assert!(err.to_string().contains("Please provide a valid API Key"));

        let v3_ok = parse_v3_fallback_validate_response(
            StatusCode::OK,
            r#"{"data":{"show_adult_content":false}}"#,
        )
        .expect("v3 fallback 200 should succeed");
        assert_eq!(
            v3_ok,
            NexusAccountInfo {
                name: None,
                is_premium: None,
            }
        );

        let v3_err = parse_v3_fallback_validate_response(
            StatusCode::UNAUTHORIZED,
            r#"{"title":"Unauthorized","status":401,"detail":"Invalid API key"}"#,
        )
        .expect_err("v3 fallback 401 should fail");
        assert!(v3_err.to_string().contains("Invalid API key"));
    }

    #[test]
    fn setup_wizard_opens_url_on_enter_and_saves_validated_key() {
        let mut config = Config::default();
        let mut reader = Cursor::new("\nmy-nexus-api-key\n");
        let mut writer = Vec::new();
        let mut opened: Option<String> = None;

        let finished = run_setup_wizard_io(
            &mut config,
            &mut reader,
            &mut writer,
            |url| {
                opened = Some(url.to_string());
                Ok(())
            },
            ok_validator,
        )
        .expect("wizard should succeed");

        assert!(finished);
        assert!(!config.is_first_run);
        assert_eq!(opened.as_deref(), Some(NEXUS_API_KEYS_URL));
        assert_eq!(config.nexus.api_key.as_deref(), Some("my-nexus-api-key"));
        let output = String::from_utf8(writer).expect("utf-8 output");
        assert!(output.contains("Signed in as TestUser (Free account)"));
    }

    #[test]
    fn setup_wizard_rejects_invalid_key_and_reprompts() {
        let mut config = Config::default();
        let mut reader = Cursor::new("skip\nbad-key\ngood-key\n");
        let mut writer = Vec::new();

        let finished = run_setup_wizard_io(
            &mut config,
            &mut reader,
            &mut writer,
            |_| Ok(()),
            |key| {
                if key == "good-key" {
                    Ok(NexusAccountInfo {
                        name: Some("TestUser".into()),
                        is_premium: Some(true),
                    })
                } else {
                    bail!("Invalid Nexus API key (Please provide a valid API Key)")
                }
            },
        )
        .expect("wizard should succeed");

        assert!(finished);
        assert!(!config.is_first_run);
        assert_eq!(config.nexus.api_key.as_deref(), Some("good-key"));
        let output = String::from_utf8(writer).expect("utf-8 output");
        assert!(output.contains("Invalid Nexus API key"));
        assert!(output.contains("Signed in as TestUser (Premium account)"));
    }

    #[test]
    fn setup_wizard_skips_opening_browser_and_allows_blank_key() {
        let mut config = Config::default();
        let mut reader = Cursor::new("skip\n\n");
        let mut writer = Vec::new();
        let mut opened = false;

        let finished = run_setup_wizard_io(
            &mut config,
            &mut reader,
            &mut writer,
            |_| {
                opened = true;
                Ok(())
            },
            ok_validator,
        )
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

        let finished = run_setup_wizard_io(
            &mut config,
            &mut reader,
            &mut writer,
            |_| {
                open_count += 1;
                Ok(())
            },
            ok_validator,
        )
        .expect("wizard should succeed");

        assert!(finished);
        assert!(!config.is_first_run);
        assert_eq!(open_count, 1);
        assert_eq!(config.nexus.api_key.as_deref(), Some("real-key"));
        let output = String::from_utf8(writer).expect("output should be utf-8");
        assert!(output.contains("Invalid input."));
    }

    #[test]
    fn detects_when_config_needs_backfill() {
        let detected = Some(PathBuf::from(r"C:\Stardew\Mods"));
        let incomplete = r#"{ "nexus": { "api_key": "abc" } }"#;
        let (config, needs_backfill) =
            parse_config_with_backfill_check(incomplete, detected.clone())
                .expect("incomplete config should parse");
        assert!(needs_backfill);
        assert_eq!(config.mods_dir, detected);
        assert!(config.github.enabled);
        assert!(config.nexus.enabled);
        assert_eq!(config.progress, ProgressStyle::Inline);

        let complete = r#"{
            // complete config
            "is_first_run": false,
            "mods_dir": "C:\\Stardew\\Mods",
            "progress": "inline",
            "github": { "enabled": true },
            "nexus": { "enabled": true, "api_key": "abc" }
        }"#;
        let (_, needs_backfill_complete) =
            parse_config_with_backfill_check(complete, detected.clone())
                .expect("complete config should parse");
        assert!(!needs_backfill_complete);

        let null_mods_dir = r#"{
            "is_first_run": false,
            "mods_dir": null,
            "progress": "inline",
            "github": { "enabled": true },
            "nexus": { "enabled": true, "api_key": null }
        }"#;
        let (filled, needs_backfill_null) =
            parse_config_with_backfill_check(null_mods_dir, detected.clone())
                .expect("null mods_dir config should parse");
        assert!(needs_backfill_null);
        assert_eq!(filled.mods_dir, detected);
    }
}
