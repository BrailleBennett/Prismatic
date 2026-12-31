#![warn(clippy::pedantic)]
#![warn(clippy::unwrap_used)]
#![warn(clippy::dbg_macro)]
#![warn(clippy::panic)]
#![cfg_attr(not(debug_assertions), forbid(clippy::dbg_macro))]

mod config;
mod mod_locator;
mod list;
mod nxm;
mod smapi;
mod update;

use std::env::home_dir;
use std::io::IsTerminal;
use std::path::PathBuf;
use clap::{Parser, Subcommand};
use anyhow::{anyhow, bail, Result};
use crate::config::{load_config, run_setup_wizard, ProgressStyle};
use crate::list::list;
use crate::mod_locator::locate_mods;
use crate::nxm::{handle_incoming_url, print_handler_status, register_handler, unregister_handler};
use crate::smapi::{check_smapi_update, detect_smapi_version, print_smapi_status};
use crate::update::{reqwest_client, update, UpdateOptions};

#[derive(Debug, Parser)]
#[command(author, version, about)]
#[allow(clippy::doc_markdown)]
struct Args {
    /// Directory that contains mods
    /// 
    /// Defaults to ~/.steam/steam/steamapps/common/Stardew Valley/Mods on Unix based systems
    /// and C:\Program Files (x86)\Steam\steamapps\common\Stardew Valley\Mods on Windows
    #[clap(long, short = 'd')]
    mods_dir: Option<PathBuf>,
    /// Path to config file (JSON)
    ///
    /// Defaults to %APPDATA%\prismatic\config.json on Windows,
    /// ~/Library/Application Support/prismatic/config.json on macOS,
    /// and ~/.config/prismatic/config.json on Linux
    #[clap(long, short = 'c', global = true)]
    config: Option<PathBuf>,
    /// Download progress display style (overrides config file)
    #[clap(long, value_enum, global = true)]
    progress: Option<ProgressStyle>,
    #[clap(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Not yet implemented
    Add {
        source: String,
    },
    /// Not yet implemented
    Remove {
        id: String,
    },
    /// Lists all installed mods
    List,
    /// Manage the OS nxm:// protocol handler (save, forward, and restore previous handler)
    Nxm {
        #[clap(subcommand)]
        command: NxmCommand,
    },
    /// Run the interactive setup wizard to configure Nexus Mods
    Setup,
    /// Checks the installed SMAPI version against the latest release
    Smapi,
    /// Updates all installed mods if needed
    Update {
        /// Skip the update check and update all mods
        #[clap(long, short)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum NxmCommand {
    /// Register prismatic as the nxm:// handler (saves any existing handler for forwarding/restore)
    Register,
    /// Unregister prismatic and restore the previously saved nxm:// handler
    Unregister,
    /// Show the current OS nxm:// handler and any saved previous handler
    Status,
    /// Internal handler invoked by the OS when an nxm:// link is opened
    #[command(hide = true)]
    Handle {
        url: String,
    },
}

#[tokio::main]
async fn main() {
    if let Err(err) = main_inner().await {
        eprintln!("Error: {err}");
        #[cfg(debug_assertions)] {
            eprintln!("{err:?}");
        }
    }
}

async fn main_inner() -> Result<()> {
    let args = Args::parse();
    if let Command::Nxm { command } = args.command {
        match command {
            NxmCommand::Register => register_handler()?,
            NxmCommand::Unregister => unregister_handler()?,
            NxmCommand::Status => print_handler_status()?,
            NxmCommand::Handle { url } => handle_incoming_url(&url).await?,
        }
        return Ok(());
    }

    let is_setup = matches!(args.command, Command::Setup);
    let (mut config, config_path) = load_config(args.config.as_deref(), is_setup).await?;
    if is_setup {
        run_setup_wizard(&mut config, config_path.as_deref()).await?;
        return Ok(());
    }
    if config.is_first_run && std::io::stdin().is_terminal() {
        run_setup_wizard(&mut config, config_path.as_deref()).await?;
    }

    let mods_dir = match args.mods_dir {
        Some(dir) => dir,
        None if cfg!(unix) => home_dir()
            .ok_or_else(|| anyhow!("Could not determine home directory, please specify with -d <dir>"))?
            .join(".steam/steam/steamapps/common/Stardew Valley/Mods"),
        None if cfg!(windows) => {
            PathBuf::from(r"C:\Program Files (x86)\Steam\steamapps\common\Stardew Valley\Mods")
        }
        None => bail!("Could not determine mods directory, please specify with -d <dir>"),
    };
    if !mods_dir.is_dir() {
        bail!("Invalid mods directory");
    }
    let mods = locate_mods(&mods_dir).await?;
    let smapi_version = detect_smapi_version(&mods).await;
    match args.command {
        Command::Add { .. } | Command::Remove { .. } => bail!("Not yet implemented"),
        Command::List => list(&mods, &mods_dir, &config, smapi_version.as_deref())?,
        Command::Nxm { .. } | Command::Setup => unreachable!(),
        Command::Smapi => {
            let status = check_smapi_update(smapi_version.as_deref(), reqwest_client()).await?;
            print_smapi_status(&status);
        }
        Command::Update { force } => {
            if let Some(progress) = args.progress {
                config.progress = progress;
            }
            let nexus_api_key = config.resolve_nexus_api_key();
            let options = UpdateOptions {
                force,
                config,
                nexus_api_key,
                config_path,
                smapi_version,
            };
            update(&mods, &mods_dir, options).await?;
        }
    }
    Ok(())
}
