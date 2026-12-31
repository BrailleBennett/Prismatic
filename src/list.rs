use std::path::Path;
use anyhow::Result;
use crate::config::Config;
use crate::mod_locator::{Manifest, Mod, UpdateKeys};

pub fn list(
    mods: &[Mod],
    mods_dir: &Path,
    config: &Config,
    smapi_version: Option<&str>,
) -> Result<()> {
    for Mod {path, manifest: Manifest {name, description, author, version, update_keys, ..}, ..} in mods {
        let relative_path = path.strip_prefix(mods_dir)?;
        if let Some(name) = name {
            println!("{name} ({})", relative_path.display());
        } else {
            println!("{}", relative_path.display());
        }
        if let Some(description) = description {
            println!("{description}");
        }
        if let Some(author) = author {
            println!("Author: {author}");
        }
        if let Some(version) = version {
            println!("Version: {version}");
        }
        if let Some(source) = update_keys.preferred(config) {
            println!("Source: {}", source.source);
        }
        println!();
    }
    if let Some(version) = smapi_version {
        println!("SMAPI version: {version}");
    }
    println!("{} mods found", mods.len());
    Ok(())
}
