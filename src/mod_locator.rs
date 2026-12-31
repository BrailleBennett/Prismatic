use std::path::{Path, PathBuf};
use json_comments::StripComments;
use serde::de::Error;
use serde::{Deserialize, Deserializer};
use tokio::fs;
use crate::config::Config;

#[derive(Debug, Clone)]
pub struct Mod {
    pub path: PathBuf,
    pub manifest: Manifest,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Manifest {
    pub name: Option<String>,
    pub author: Option<String>,
    pub version: Option<String>,
    pub description: Option<String>,
    #[serde(alias = "UniqueID")]
    pub unique_id: Option<String>,
    #[serde(default)]
    pub update_keys: Vec<UpdateKey>,
}

impl Manifest {
    pub fn is_bundled_smapi_mod(&self) -> bool {
        self.unique_id.as_deref().is_some_and(|id| {
            id.eq_ignore_ascii_case("SMAPI.ConsoleCommands")
                || id.eq_ignore_ascii_case("SMAPI.SaveBackup")
        })
    }
}

#[derive(Debug, Clone)]
pub struct UpdateKey {
    pub source: String,
    pub id: String,
    pub subkey: Option<String>,
}

pub trait UpdateKeys {
    fn preferred(&self, config: &Config) -> Option<&UpdateKey>;
}

impl UpdateKeys for [UpdateKey] {
    fn preferred(&self, config: &Config) -> Option<&UpdateKey> {
        self.iter()
            .find(|key| config.github.enabled && key.source.eq_ignore_ascii_case("github"))
            .or_else(|| {
                self.iter()
                    .find(|key| config.nexus.enabled && key.source.eq_ignore_ascii_case("nexus"))
            })
    }
}

impl<'de> Deserialize<'de> for UpdateKey {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        let (source, key) = value
            .split_once(':')
            .ok_or_else(|| Error::custom("UpdateKey must contain ':'"))?;
        if let Some((id, subkey)) = key.split_once('@') {
            Ok(Self {
                source: source.into(),
                id: id.into(),
                subkey: Some(format!("@{subkey}")),
            })
        } else {
            Ok(Self {
                source: source.into(),
                id: key.into(),
                subkey: None,
            })
        }
    }
}

pub async fn locate_mods(root: &Path) -> anyhow::Result<Vec<Mod>> {
    let mut mods = Vec::new();
    let mut pending_dirs = vec![root.to_path_buf()];

    while let Some(dir) = pending_dirs.pop() {
        let mut entries = fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let file_type = entry.file_type().await?;
            if !file_type.is_dir() {
                continue;
            }
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let manifest_file = path.join("manifest.json");
            if fs::try_exists(&manifest_file).await.unwrap_or(false) {
                let raw = fs::read_to_string(&manifest_file).await?;
                let stripped = raw.trim_start_matches('\u{feff}');
                let Ok(manifest) = serde_json::from_reader(StripComments::new(stripped.as_bytes()))
                else {
                    continue;
                };
                mods.push(Mod { path, manifest });
            } else {
                pending_dirs.push(path);
            }
        }
    }

    mods.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(mods)
}
