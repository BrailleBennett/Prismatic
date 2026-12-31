use std::collections::HashSet;
use std::path::PathBuf;
use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::json;
use tokio::fs;
use crate::mod_locator::Mod;

pub const SMAPI_MODS_API_URL: &str = "https://smapi.io/api/v3.0/mods";
pub const FALLBACK_API_VERSION: &str = "4.0.7";
const SMAPI_ID: &str = "SMAPI";
const SMAPI_UPDATE_KEY: &str = "GitHub:Pathoschild/SMAPI";
const SMAPI_RELEASES_URL: &str = "https://github.com/Pathoschild/SMAPI/releases";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmapiStatus {
    pub installed_version: Option<String>,
    pub suggested_version: Option<String>,
    pub update_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BatchModQuery {
    pub id: String,
    pub update_key: String,
    pub installed_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchUpdateResult {
    pub smapi_status: SmapiStatus,
    pub mods_with_updates: HashSet<String>,
}

#[derive(Debug, Deserialize)]
struct SmapiModCheckEntry {
    id: String,
    #[serde(rename = "suggestedUpdate")]
    suggested_update: Option<SmapiSuggestedUpdate>,
}

#[derive(Debug, Deserialize)]
struct SmapiSuggestedUpdate {
    version: String,
    url: Option<String>,
}

pub async fn detect_smapi_version(mods: &[Mod]) -> Option<String> {
    if let Some(version) = detect_smapi_version_from_mods(mods) {
        return Some(version);
    }
    let log_path = default_smapi_log_path()?;
    let contents = fs::read_to_string(log_path).await.ok()?;
    parse_smapi_log_version(&contents)
}

fn detect_smapi_version_from_mods(mods: &[Mod]) -> Option<String> {
    for installed_mod in mods {
        if !installed_mod.manifest.is_bundled_smapi_mod() {
            continue;
        }
        if let Some(version) = installed_mod
            .manifest
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(version.to_string());
        }
    }
    None
}

fn default_smapi_log_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|dir| dir.join("StardewValley").join("ErrorLogs").join("SMAPI-latest.txt"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::home_dir().map(|dir| {
            dir.join(".config")
                .join("StardewValley")
                .join("ErrorLogs")
                .join("SMAPI-latest.txt")
        })
    }
}

fn parse_smapi_log_version(contents: &str) -> Option<String> {
    let stripped = contents.trim_start_matches('\u{feff}');
    for line in stripped.lines().take(20) {
        let Some((_, rest)) = line.split_once("] SMAPI ") else {
            continue;
        };
        let candidate = rest.split_whitespace().next()?;
        if candidate.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn parse_batch_check_response(
    installed_smapi_version: Option<&str>,
    body: &str,
) -> Result<BatchUpdateResult> {
    let entries: Vec<SmapiModCheckEntry> = serde_json::from_str(body)
        .map_err(|err| anyhow!("Failed to parse SMAPI update check response: {err}"))?;
    if entries.is_empty() {
        return Err(anyhow!("Unexpected empty response from SMAPI update API"));
    }

    let mut smapi_status = SmapiStatus {
        installed_version: installed_smapi_version.map(ToString::to_string),
        suggested_version: None,
        update_url: None,
    };
    let mut mods_with_updates = HashSet::new();

    for entry in entries {
        if entry.id.eq_ignore_ascii_case(SMAPI_ID) {
            if let Some(update) = entry.suggested_update {
                smapi_status.suggested_version = Some(update.version);
                smapi_status.update_url = Some(
                    update
                        .url
                        .unwrap_or_else(|| SMAPI_RELEASES_URL.to_string()),
                );
            }
        } else if entry.suggested_update.is_some() {
            mods_with_updates.insert(entry.id.to_ascii_lowercase());
        }
    }

    Ok(BatchUpdateResult {
        smapi_status,
        mods_with_updates,
    })
}

pub async fn check_batch_updates(
    installed_smapi_version: Option<&str>,
    mod_queries: &[BatchModQuery],
    client: &reqwest::Client,
) -> Result<BatchUpdateResult> {
    let mut mods_payload = Vec::with_capacity(mod_queries.len() + 1);
    mods_payload.push(json!({
        "id": SMAPI_ID,
        "updateKeys": [SMAPI_UPDATE_KEY],
        "installedVersion": installed_smapi_version.unwrap_or("0.0.0"),
    }));
    for query in mod_queries {
        mods_payload.push(json!({
            "id": query.id,
            "updateKeys": [query.update_key],
            "installedVersion": query.installed_version,
        }));
    }

    let body = client
        .post(SMAPI_MODS_API_URL)
        .json(&json!({
            "mods": mods_payload,
            "apiVersion": installed_smapi_version.unwrap_or(FALLBACK_API_VERSION),
        }))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;

    parse_batch_check_response(installed_smapi_version, &body)
}

pub async fn check_smapi_update(
    installed_version: Option<&str>,
    client: &reqwest::Client,
) -> Result<SmapiStatus> {
    Ok(check_batch_updates(installed_version, &[], client)
        .await?
        .smapi_status)
}

pub fn print_smapi_status(status: &SmapiStatus) {
    match (&status.installed_version, &status.suggested_version) {
        (Some(installed), Some(latest)) => {
            let url = status.update_url.as_deref().unwrap_or(SMAPI_RELEASES_URL);
            println!("[smapi] SMAPI update available: {installed} -> {latest} ({url})");
        }
        (Some(installed), None) => {
            println!("[smapi] SMAPI {installed} is up to date");
        }
        (None, Some(latest)) => {
            let url = status.update_url.as_deref().unwrap_or(SMAPI_RELEASES_URL);
            println!("[smapi] Installed SMAPI version not detected (latest: {latest} - {url})");
        }
        (None, None) => {
            println!("[smapi] Installed SMAPI version not detected");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use crate::mod_locator::Manifest;
    use super::*;

    #[test]
    fn detects_smapi_version_from_bundled_mods() {
        let mods = vec![Mod {
            path: PathBuf::from("ConsoleCommands"),
            manifest: Manifest {
                name: Some("Console Commands".into()),
                author: Some("SMAPI".into()),
                version: Some("4.3.2".into()),
                description: None,
                unique_id: Some("SMAPI.ConsoleCommands".into()),
                update_keys: Vec::new(),
            },
        }];
        assert_eq!(detect_smapi_version_from_mods(&mods).as_deref(), Some("4.3.2"));
    }

    #[test]
    fn parses_smapi_version_from_log_banner() {
        let log = "\u{feff}[18:04:12 INFO  SMAPI] SMAPI 4.5.2-beta.1 with Stardew Valley 1.6.15 on Microsoft Windows 11\n[18:04:12 INFO  SMAPI] Mods go here: C:\\Mods\n";
        assert_eq!(parse_smapi_log_version(log).as_deref(), Some("4.5.2-beta.1"));

        let unrelated = "[18:04:12 INFO  SMAPI] Loading mods...\n";
        assert_eq!(parse_smapi_log_version(unrelated), None);
    }

    #[test]
    fn parses_batch_smapi_and_mod_update_responses() {
        let payload = r#"[
            {"id":"SMAPI","suggestedUpdate":{"version":"4.5.2","url":"https://github.com/Pathoschild/SMAPI/releases"},"errors":[]},
            {"id":"Pathoschild.ContentPatcher","suggestedUpdate":{"version":"2.9.1","url":"https://www.nexusmods.com/stardewvalley/mods/1915"},"errors":[]},
            {"id":"Author.UpToDateMod","errors":[]}
        ]"#;
        let result = parse_batch_check_response(Some("4.1.10"), payload)
            .expect("batch response should parse");
        assert_eq!(
            result.smapi_status,
            SmapiStatus {
                installed_version: Some("4.1.10".into()),
                suggested_version: Some("4.5.2".into()),
                update_url: Some("https://github.com/Pathoschild/SMAPI/releases".into()),
            }
        );
        assert!(result.mods_with_updates.contains("pathoschild.contentpatcher"));
        assert!(!result.mods_with_updates.contains("author.uptodatemod"));
    }

    #[test]
    fn parses_up_to_date_smapi_response() {
        let current_json = r#"[{"id":"SMAPI","errors":[]}]"#;
        let current = parse_batch_check_response(Some("4.5.2"), current_json)
            .expect("up-to-date response should parse")
            .smapi_status;
        assert_eq!(
            current,
            SmapiStatus {
                installed_version: Some("4.5.2".into()),
                suggested_version: None,
                update_url: None,
            }
        );
    }
}
