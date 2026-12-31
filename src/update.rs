use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use anyhow::{anyhow, bail, Result};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::json;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;
use zip::ZipArchive;
use crate::config::{Config, ProgressStyle};
use crate::mod_locator::{Mod, UpdateKey, UpdateKeys};
use crate::nxm::NxmSession;
use crate::smapi::{
    check_batch_updates, check_smapi_update, print_smapi_status, BatchModQuery,
};

const APP_NAME: &str = env!("CARGO_PKG_NAME");
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_CONCURRENT_UPDATES: usize = 8;

const NEXUS_GAME_DOMAIN: &str = "stardewvalley";
const NEXUS_GAME_ID: &str = "1303";
const NEXUS_API_V3_BASE: &str = "https://api.nexusmods.com/v3";
const NEXUS_GRAPHQL_URL: &str = "https://api.nexusmods.com/v2/graphql";

static REQWEST: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(format!("{APP_NAME}/{APP_VERSION}"))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

static TEMP_ARCHIVE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct UpdateOptions {
    pub force: bool,
    pub config: Config,
    pub nexus_api_key: Option<String>,
    pub config_path: Option<PathBuf>,
    pub smapi_version: Option<String>,
}

pub(crate) fn reqwest_client() -> &'static reqwest::Client {
    &REQWEST
}

struct TempArchive {
    path: PathBuf,
}

impl Drop for TempArchive {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct CandidateMod {
    installed_mod: Mod,
    source: UpdateKey,
    query_id: String,
}

pub async fn update(mods: &[Mod], mods_dir: &Path, options: UpdateOptions) -> Result<()> {
    let mut updated = 0;
    let mut skipped = 0;
    let (candidates, mut failed) = collect_candidates(mods, mods_dir, &options.config)?;

    let to_update = filter_outdated_mods(candidates, mods_dir, &options, &mut skipped).await;

    let needs_nexus_key = options.config.nexus.enabled
        && to_update
            .iter()
            .any(|item| item.source.source.eq_ignore_ascii_case("nexus"));
    if needs_nexus_key && options.nexus_api_key.is_none() {
        let config_hint = options.config_path.as_deref().map_or_else(
            || "your config file".to_string(),
            |path| path.display().to_string(),
        );
        bail!(
            "Nexus API key is required to update Nexus mods. Set nexus.api_key in {config_hint} or set the NEXUS_API_KEY environment variable (generate one at https://www.nexusmods.com/settings/api-keys), or set nexus.enabled to false in your config file."
        );
    }

    let mut pending_nxm: Vec<(Mod, PendingNxmDownload)> = Vec::new();
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_UPDATES));
    let mut set: JoinSet<(Mod, UpdateResult)> = JoinSet::new();
    let parallel_progress = if to_update.len() <= 1 {
        effective_progress_style(options.config.progress)
    } else {
        ProgressStyle::Line
    };

    for item in to_update {
        let label = mod_display_name(&item.installed_mod, mods_dir)?;
        spawn_update(
            &mut set,
            item.installed_mod,
            label,
            item.source,
            &options,
            parallel_progress,
            &semaphore,
        );
    }

    while let Some(res) = set.join_next().await {
        let (installed_mod, result) = res?;
        let name = mod_display_name(&installed_mod, mods_dir)?;
        let source = installed_mod
            .manifest
            .update_keys
            .preferred(&options.config)
            .map_or(String::new(), |source| {
                format!("[{}] ", source.source.to_lowercase())
            });
        match result {
            UpdateResult::Success { new_version } => {
                updated += 1;
                print_updated(
                    &source,
                    &name,
                    installed_mod.manifest.version.as_deref(),
                    &new_version,
                );
            }
            UpdateResult::AlreadyUpToDate => {
                skipped += 1;
                eprintln!("{source}{name}: Already up to date");
            }
            UpdateResult::NeedsNxmLink(pending) => {
                pending_nxm.push((installed_mod, pending));
            }
            UpdateResult::Failure(message) => {
                failed += 1;
                eprintln!("{source}{name}: {message}");
            }
        }
    }

    if !pending_nxm.is_empty() {
        let api_key = options.nexus_api_key.as_deref().unwrap_or_default();
        let nxm_progress = effective_progress_style(options.config.progress);
        let (nxm_updated, nxm_failed) =
            process_pending_nxm(pending_nxm, mods_dir, api_key, nxm_progress).await?;
        updated += nxm_updated;
        failed += nxm_failed;
    }

    if options.force {
        eprintln!("{updated} updated, {failed} failed");
    } else {
        eprintln!("{updated} updated, {failed} failed, {skipped} already up to date");
    }
    Ok(())
}

fn collect_candidates(
    mods: &[Mod],
    mods_dir: &Path,
    config: &Config,
) -> Result<(Vec<CandidateMod>, usize)> {
    let mut candidates = Vec::new();
    let mut failed = 0;

    for (index, installed_mod) in mods.iter().cloned().enumerate() {
        if installed_mod.manifest.is_bundled_smapi_mod() {
            continue;
        }
        let name = mod_display_name(&installed_mod, mods_dir)?;
        let Some(source) = installed_mod.manifest.update_keys.preferred(config).cloned() else {
            failed += 1;
            eprintln!("{name}: {}", unsupported_source_message(&installed_mod, config));
            continue;
        };
        if source.subkey.is_some() {
            failed += 1;
            eprintln!("{name}: Subkeys are not yet supported");
            continue;
        }
        let query_id = installed_mod
            .manifest
            .unique_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| format!("FAKE.{index}.{}.{}", source.source, source.id));
        candidates.push(CandidateMod {
            installed_mod,
            source,
            query_id,
        });
    }

    Ok((candidates, failed))
}

async fn filter_outdated_mods(
    candidates: Vec<CandidateMod>,
    mods_dir: &Path,
    options: &UpdateOptions,
    skipped: &mut usize,
) -> Vec<CandidateMod> {
    if options.force {
        match check_smapi_update(options.smapi_version.as_deref(), reqwest_client()).await {
            Ok(status) => print_smapi_status(&status),
            Err(err) => eprintln!("[smapi] Warning: could not check for SMAPI updates: {err}"),
        }
        return candidates;
    }

    let queries: Vec<BatchModQuery> = candidates
        .iter()
        .map(|item| BatchModQuery {
            id: item.query_id.clone(),
            update_key: format!("{}:{}", item.source.source, item.source.id),
            installed_version: item
                .installed_mod
                .manifest
                .version
                .clone()
                .unwrap_or_default(),
        })
        .collect();

    let batch = match check_batch_updates(
        options.smapi_version.as_deref(),
        &queries,
        reqwest_client(),
    )
    .await
    {
        Ok(batch) => {
            print_smapi_status(&batch.smapi_status);
            batch
        }
        Err(err) => {
            eprintln!("[smapi] Warning: batch update check failed ({err}); proceeding directly.");
            return candidates;
        }
    };

    let mut outdated = Vec::new();
    for item in candidates {
        if batch
            .mods_with_updates
            .contains(&item.query_id.to_ascii_lowercase())
        {
            outdated.push(item);
        } else {
            *skipped += 1;
            let name = mod_display_name(&item.installed_mod, mods_dir)
                .unwrap_or_else(|_| item.query_id.clone());
            eprintln!(
                "[{}] {name}: Already up to date",
                item.source.source.to_lowercase()
            );
        }
    }
    outdated
}

fn unsupported_source_message(installed_mod: &Mod, config: &Config) -> &'static str {
    let has_disabled_github = !config.github.enabled
        && installed_mod
            .manifest
            .update_keys
            .iter()
            .any(|key| key.source.eq_ignore_ascii_case("github"));
    let has_disabled_nexus = !config.nexus.enabled
        && installed_mod
            .manifest
            .update_keys
            .iter()
            .any(|key| key.source.eq_ignore_ascii_case("nexus"));
    match (has_disabled_github, has_disabled_nexus) {
        (true, true) => "GitHub and Nexus updates are disabled in config",
        (true, false) => "GitHub updates are disabled in config",
        (false, true) => "Nexus updates are disabled in config",
        (false, false) => "Unknown or unsupported source",
    }
}

fn spawn_update(
    set: &mut JoinSet<(Mod, UpdateResult)>,
    installed_mod: Mod,
    label: String,
    source: UpdateKey,
    options: &UpdateOptions,
    progress_style: ProgressStyle,
    semaphore: &Arc<Semaphore>,
) {
    let permit_sem = Arc::clone(semaphore);
    match &*source.source.to_lowercase() {
        "github" => {
            let force = options.force;
            set.spawn(async move {
                let res = match permit_sem.acquire_owned().await {
                    Ok(_permit) => github(installed_mod.clone(), &label, source, force, progress_style)
                        .await
                        .into(),
                    Err(err) => UpdateResult::Failure(format!("Error: {err}")),
                };
                (installed_mod, res)
            });
        }
        "nexus" => {
            let api_key = options.nexus_api_key.clone().unwrap_or_default();
            set.spawn(async move {
                let res = match permit_sem.acquire_owned().await {
                    Ok(_permit) => {
                        nexus(installed_mod.clone(), &label, source, api_key, progress_style)
                            .await
                            .into()
                    }
                    Err(err) => UpdateResult::Failure(format!("Error: {err}")),
                };
                (installed_mod, res)
            });
        }
        _ => unreachable!(),
    }
}

async fn process_pending_nxm(
    pending_nxm: Vec<(Mod, PendingNxmDownload)>,
    mods_dir: &Path,
    api_key: &str,
    progress_style: ProgressStyle,
) -> Result<(usize, usize)> {
    let mut updated = 0;
    let mut failed = 0;
    let mut nxm_session = match NxmSession::start().await {
        Ok(session) => Some(session),
        Err(err) => {
            eprintln!(
                "Warning: could not start local nxm:// session ({err}); paste links manually."
            );
            None
        }
    };
    let mut stdin_rx = spawn_stdin_reader();

    eprintln!(
        "\n{} Nexus mod(s) require a Mod Manager Download (nxm://) link:",
        pending_nxm.len()
    );
    let total = pending_nxm.len();
    for (idx, (installed_mod, pending)) in pending_nxm.into_iter().enumerate() {
        let name = mod_display_name(&installed_mod, mods_dir)?;
        match handle_pending_nxm(
            &installed_mod,
            &name,
            &pending,
            api_key,
            progress_style,
            nxm_session.as_mut(),
            &mut stdin_rx,
        )
        .await
        {
            PendingNxmOutcome::Result(UpdateResult::Success { new_version }) => {
                updated += 1;
                print_updated(
                    "[nexus] ",
                    &name,
                    installed_mod.manifest.version.as_deref(),
                    &new_version,
                );
            }
            PendingNxmOutcome::Result(UpdateResult::Failure(message)) => {
                failed += 1;
                eprintln!("[nexus] {name}: {message}");
            }
            PendingNxmOutcome::Cancelled => {
                failed += total - idx;
                eprintln!("\nInterrupted; restoring previous nxm:// handler.");
                break;
            }
            PendingNxmOutcome::Result(
                UpdateResult::AlreadyUpToDate | UpdateResult::NeedsNxmLink(_),
            ) => unreachable!(),
        }
    }
    Ok((updated, failed))
}

fn spawn_stdin_reader() -> mpsc::UnboundedReceiver<Option<String>> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || loop {
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => {
                let _ = tx.send(None);
                break;
            }
            Ok(_) => {
                if tx.send(Some(line)).is_err() {
                    break;
                }
            }
        }
    });
    rx
}

fn mod_display_name(mod_: &Mod, mods_dir: &Path) -> Result<String> {
    Ok(mod_
        .manifest
        .name
        .clone()
        .unwrap_or(mod_.path.strip_prefix(mods_dir)?.display().to_string()))
}

fn print_updated(source: &str, name: &str, old_version: Option<&str>, new_version: &str) {
    if let Some(old_version) = old_version {
        println!("{source}{name}: {old_version} -> {new_version}");
    } else {
        println!("{source}{name}: {new_version}");
    }
}

pub(crate) fn open_url_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut command = Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut command = Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

enum UpdateResult {
    Success {
        new_version: String,
    },
    AlreadyUpToDate,
    NeedsNxmLink(PendingNxmDownload),
    Failure(String),
}

struct PendingNxmDownload {
    mod_id: String,
    file_id: String,
    new_version: String,
}

impl From<Result<UpdateResult>> for UpdateResult {
    fn from(value: Result<Self>) -> Self {
        match value {
            Ok(inner) => inner,
            Err(error) => Self::Failure(format!("Error: {error}")),
        }
    }
}

async fn github(
    mod_: Mod,
    label: &str,
    update_key: UpdateKey,
    force: bool,
    progress_style: ProgressStyle,
) -> Result<UpdateResult> {
    let (owner, repo) = update_key
        .id
        .split_once('/')
        .ok_or_else(|| anyhow!("Invalid GitHub repo"))?;
    let release = octocrab::instance()
        .repos(owner, repo)
        .releases()
        .get_latest()
        .await?;
    let version = release.tag_name.trim_start_matches(['v', 'V']);
    if !force && mod_.manifest.version.as_deref() == Some(version) {
        return Ok(UpdateResult::AlreadyUpToDate);
    }
    let assets: Vec<_> = release
        .assets
        .iter()
        .filter(|asset| asset.name.to_lowercase().ends_with(".zip"))
        .collect();
    if assets.is_empty() {
        return Ok(UpdateResult::Failure("No valid release assets found".into()));
    }
    if assets.len() > 1 {
        return Ok(UpdateResult::Failure(format!(
            "Multiple valid assets found: {assets:?}"
        )));
    }
    download_and_install_url(
        &mod_,
        label,
        assets[0].browser_download_url.as_str(),
        progress_style,
    )
    .await?;
    Ok(UpdateResult::Success {
        new_version: version.into(),
    })
}

#[derive(Debug, Deserialize)]
struct NexusProblemDetails {
    title: Option<String>,
    detail: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NexusModEnvelope {
    data: NexusModDetails,
}

#[derive(Debug, Deserialize)]
struct NexusModDetails {
    version: Option<String>,
    main_file_version: Option<NexusMainFileVersion>,
}

#[derive(Debug, Deserialize)]
struct NexusMainFileVersion {
    game_scoped_id: String,
}

#[derive(Debug, Deserialize)]
struct NexusGraphQlResponse {
    data: Option<NexusGraphQlData>,
    errors: Option<Vec<NexusGraphQlError>>,
}

#[derive(Debug, Deserialize)]
struct NexusGraphQlError {
    message: String,
}

#[derive(Debug, Deserialize)]
struct NexusGraphQlData {
    #[serde(rename = "modFiles")]
    mod_files: Vec<NexusGraphQlModFile>,
}

#[derive(Debug, Clone, Deserialize)]
struct NexusGraphQlModFile {
    #[serde(rename = "fileId")]
    file_id: u64,
    version: Option<String>,
    category: Option<String>,
    primary: i32,
    date: i64,
}

#[derive(Debug, Deserialize)]
struct NexusDownloadLinksEnvelope {
    data: NexusDownloadLinks,
}

#[derive(Debug, Deserialize)]
struct NexusDownloadLinks {
    links: Vec<NexusDownloadLink>,
}

#[derive(Debug, Deserialize)]
struct NexusDownloadLink {
    url: String,
}

#[derive(Debug, Clone)]
struct NexusFileInfo {
    file_id: String,
    version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NxmDownloadParams {
    file_id: String,
    key: String,
    expires: u64,
}

enum NexusDownloadOutcome {
    Url(String),
    NeedsNxmKey,
}

fn parse_problem_detail(body: &str) -> Option<String> {
    let problem: NexusProblemDetails = serde_json::from_str(body).ok()?;
    match (problem.title, problem.detail) {
        (Some(title), Some(detail)) if !detail.is_empty() && detail != title => {
            Some(format!("{title}: {detail}"))
        }
        (_, Some(detail)) if !detail.is_empty() => Some(detail),
        (Some(title), _) if !title.is_empty() => Some(title),
        _ => None,
    }
}

fn format_nexus_error(status: StatusCode, body: &str) -> String {
    if let Some(detail) = parse_problem_detail(body) {
        format!("Nexus API error ({status}): {detail}")
    } else {
        format!("Nexus API error ({status})")
    }
}

fn is_hard_forbidden(body: &str) -> bool {
    let Some(detail) = parse_problem_detail(body) else {
        return false;
    };
    let lower = detail.to_lowercase();
    lower.contains("quarantin") || lower.contains("moderation") || lower.contains("unavailable")
}

fn select_nexus_file(files: &[NexusGraphQlModFile]) -> Option<NexusFileInfo> {
    let pick_latest = |candidates: Vec<&NexusGraphQlModFile>| -> Option<NexusFileInfo> {
        let best = candidates
            .into_iter()
            .max_by_key(|file| (file.date, file.file_id))?;
        Some(NexusFileInfo {
            file_id: best.file_id.to_string(),
            version: best
                .version
                .clone()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "latest".into()),
        })
    };

    let primary_main: Vec<_> = files
        .iter()
        .filter(|file| {
            file.category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("MAIN"))
                && file.primary != 0
        })
        .collect();
    if let Some(selected) = pick_latest(primary_main) {
        return Some(selected);
    }

    let main_files: Vec<_> = files
        .iter()
        .filter(|file| {
            file.category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("MAIN"))
        })
        .collect();
    if let Some(selected) = pick_latest(main_files) {
        return Some(selected);
    }

    let update_files: Vec<_> = files
        .iter()
        .filter(|file| {
            file.category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("UPDATE"))
        })
        .collect();
    pick_latest(update_files)
}

async fn resolve_nexus_file(mod_id: &str, api_key: &str) -> Result<NexusFileInfo> {
    let client = reqwest_client();
    let url = format!("{NEXUS_API_V3_BASE}/games/{NEXUS_GAME_DOMAIN}/mods/{mod_id}");
    let response = client
        .get(url)
        .header("apikey", api_key)
        .header("Application-Name", APP_NAME)
        .header("Application-Version", APP_VERSION)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        bail!("{}", format_nexus_error(status, &body));
    }
    let parsed: NexusModEnvelope = serde_json::from_str(&body)
        .map_err(|err| anyhow!("Failed to parse Nexus mod metadata: {err}"))?;
    if let Some(main) = parsed.data.main_file_version {
        return Ok(NexusFileInfo {
            file_id: main.game_scoped_id,
            version: parsed
                .data
                .version
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "latest".into()),
        });
    }

    let gql_response = client
        .post(NEXUS_GRAPHQL_URL)
        .header("apikey", api_key)
        .header("Application-Name", APP_NAME)
        .header("Application-Version", APP_VERSION)
        .json(&json!({
            "query": "query ModFiles($modId: ID!, $gameId: ID!) { modFiles(modId: $modId, gameId: $gameId) { fileId version category primary date } }",
            "variables": {
                "modId": mod_id,
                "gameId": NEXUS_GAME_ID,
            },
        }))
        .send()
        .await?;
    let gql_status = gql_response.status();
    let gql_body = gql_response.text().await?;
    if !gql_status.is_success() {
        bail!("{}", format_nexus_error(gql_status, &gql_body));
    }
    let gql: NexusGraphQlResponse = serde_json::from_str(&gql_body)
        .map_err(|err| anyhow!("Failed to parse Nexus GraphQL modFiles response: {err}"))?;
    if let Some(errors) = gql.errors {
        if let Some(first) = errors.first() {
            bail!("Nexus GraphQL error: {}", first.message);
        }
    }
    let files = gql
        .data
        .ok_or_else(|| anyhow!("Nexus GraphQL response missing data"))?
        .mod_files;
    select_nexus_file(&files)
        .ok_or_else(|| anyhow!("Could not locate a main or update file on Nexus Mods"))
}

async fn request_nexus_download_url(
    file_id: &str,
    api_key: &str,
    nxm: Option<(&str, u64)>,
) -> Result<NexusDownloadOutcome> {
    let url = format!(
        "{NEXUS_API_V3_BASE}/games/{NEXUS_GAME_DOMAIN}/mod-file-versions/{file_id}/download-link"
    );
    let mut request = reqwest_client()
        .get(url)
        .header("apikey", api_key)
        .header("Application-Name", APP_NAME)
        .header("Application-Version", APP_VERSION);
    if let Some((key, expires)) = nxm {
        let expires_str = expires.to_string();
        request = request.query(&[("key", key), ("expires", expires_str.as_str())]);
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.text().await?;

    if status.is_success() {
        let parsed: NexusDownloadLinksEnvelope = serde_json::from_str(&body)
            .map_err(|err| anyhow!("Failed to parse Nexus download links response: {err}"))?;
        let link = parsed
            .data
            .links
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("Nexus API returned no download links"))?;
        return Ok(NexusDownloadOutcome::Url(link.url));
    }

    if status == StatusCode::UNAUTHORIZED {
        bail!(
            "{}. Verify your Nexus API key in your config file or NEXUS_API_KEY.",
            format_nexus_error(status, &body)
        );
    }

    if status == StatusCode::FORBIDDEN && nxm.is_none() && !is_hard_forbidden(&body) {
        return Ok(NexusDownloadOutcome::NeedsNxmKey);
    }

    bail!("{}", format_nexus_error(status, &body))
}

fn parse_nxm_url(input: &str, expected_mod_id: &str) -> Result<NxmDownloadParams> {
    let trimmed = input.trim();
    let parsed = Url::parse(trimmed).map_err(|err| anyhow!("Invalid URL: {err}"))?;
    if parsed.scheme() != "nxm" {
        bail!("Expected an nxm:// URL");
    }
    let Some(host) = parsed.host_str() else {
        bail!("nxm:// URL is missing game domain");
    };
    if !host.eq_ignore_ascii_case(NEXUS_GAME_DOMAIN) {
        bail!("Expected game '{NEXUS_GAME_DOMAIN}' in nxm:// URL, got '{host}'");
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .ok_or_else(|| anyhow!("nxm:// URL is missing path"))?
        .collect();
    let [mods_seg, mod_id, files_seg, file_id] = segments.as_slice() else {
        bail!("Expected nxm://{NEXUS_GAME_DOMAIN}/mods/<mod_id>/files/<file_id>?key=...&expires=...");
    };
    if !mods_seg.eq_ignore_ascii_case("mods") || !files_seg.eq_ignore_ascii_case("files") {
        bail!("Unexpected nxm:// path structure");
    }
    if *mod_id != expected_mod_id {
        bail!("nxm:// link is for mod {mod_id}, expected mod {expected_mod_id}");
    }
    if file_id.is_empty() || !file_id.chars().all(|c| c.is_ascii_digit()) {
        bail!("Invalid file ID in nxm:// URL: '{file_id}'");
    }

    let mut key: Option<String> = None;
    let mut expires: Option<u64> = None;
    for (param, value) in parsed.query_pairs() {
        match param.as_ref() {
            "key" if !value.is_empty() => key = Some(value.into_owned()),
            "expires" => {
                expires = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| anyhow!("Invalid expires timestamp in nxm:// URL"))?,
                );
            }
            _ => {}
        }
    }

    let key = key.ok_or_else(|| anyhow!("nxm:// URL is missing 'key' query parameter"))?;
    let expires =
        expires.ok_or_else(|| anyhow!("nxm:// URL is missing 'expires' query parameter"))?;

    Ok(NxmDownloadParams {
        file_id: (*file_id).to_string(),
        key,
        expires,
    })
}

const LINE_PROGRESS_STEP_PERCENT: u64 = 10;
const LINE_PROGRESS_UNKNOWN_STEP_BYTES: u64 = 5 * 1024 * 1024;
const INLINE_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

fn effective_progress_style(requested: ProgressStyle) -> ProgressStyle {
    match requested {
        ProgressStyle::Inline if std::io::stderr().is_terminal() => ProgressStyle::Inline,
        ProgressStyle::Inline | ProgressStyle::Line => ProgressStyle::Line,
    }
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

fn format_duration(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn format_progress_line(
    label: &str,
    downloaded: u64,
    total: Option<u64>,
    bytes_per_sec: f64,
) -> String {
    let speed = format!("{}/s", format_bytes(bytes_per_sec.max(0.0) as u64));
    if let Some(total) = total.filter(|&t| t > 0) {
        let clamped = downloaded.min(total);
        let percent = (clamped.saturating_mul(100)) / total;
        let eta = if bytes_per_sec >= 1.0 && clamped < total {
            let remaining = ((total - clamped) as f64 / bytes_per_sec).ceil() as u64;
            format!(", ETA {}", format_duration(remaining))
        } else {
            String::new()
        };
        format!(
            "Downloading {label}: {percent}% ({} / {}, {speed}{eta})",
            format_bytes(clamped),
            format_bytes(total),
        )
    } else {
        format!("Downloading {label}: {} ({speed})", format_bytes(downloaded))
    }
}

struct DownloadProgress {
    label: String,
    total: Option<u64>,
    style: ProgressStyle,
    started_at: Instant,
    last_draw: Instant,
    last_inline_width: usize,
    next_percent_milestone: u64,
    next_bytes_milestone: u64,
    downloaded: u64,
}

impl DownloadProgress {
    fn new(label: &str, total: Option<u64>, style: ProgressStyle, now: Instant) -> Self {
        Self {
            label: label.to_string(),
            total: total.filter(|&t| t > 0),
            style,
            started_at: now,
            last_draw: now,
            last_inline_width: 0,
            next_percent_milestone: LINE_PROGRESS_STEP_PERCENT,
            next_bytes_milestone: LINE_PROGRESS_UNKNOWN_STEP_BYTES,
            downloaded: 0,
        }
    }

    fn start<W: Write>(&mut self, writer: &mut W) {
        match self.style {
            ProgressStyle::Inline => {
                let line = format_progress_line(&self.label, 0, self.total, 0.0);
                self.write_inline(writer, &line);
            }
            ProgressStyle::Line => {
                if let Some(total) = self.total {
                    let _ = writeln!(
                        writer,
                        "Downloading {} ({})...",
                        self.label,
                        format_bytes(total)
                    );
                } else {
                    let _ = writeln!(writer, "Downloading {}...", self.label);
                }
                let _ = writer.flush();
            }
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn speed(&self, now: Instant) -> f64 {
        let elapsed = now.duration_since(self.started_at).as_secs_f64();
        if elapsed > 0.0 {
            self.downloaded as f64 / elapsed
        } else {
            0.0
        }
    }

    fn update<W: Write>(&mut self, writer: &mut W, added_bytes: u64, now: Instant) {
        self.downloaded = self.downloaded.saturating_add(added_bytes);
        match self.style {
            ProgressStyle::Inline => {
                if now.duration_since(self.last_draw) >= INLINE_PROGRESS_INTERVAL {
                    let line = format_progress_line(
                        &self.label,
                        self.downloaded,
                        self.total,
                        self.speed(now),
                    );
                    self.write_inline(writer, &line);
                    self.last_draw = now;
                }
            }
            ProgressStyle::Line => {
                if let Some(total) = self.total {
                    let percent = (self.downloaded.min(total).saturating_mul(100)) / total;
                    if percent >= self.next_percent_milestone && percent < 100 {
                        let line = format_progress_line(
                            &self.label,
                            self.downloaded,
                            Some(total),
                            self.speed(now),
                        );
                        let _ = writeln!(writer, "{line}");
                        let _ = writer.flush();
                        while self.next_percent_milestone <= percent {
                            self.next_percent_milestone += LINE_PROGRESS_STEP_PERCENT;
                        }
                    }
                } else if self.downloaded >= self.next_bytes_milestone {
                    let line =
                        format_progress_line(&self.label, self.downloaded, None, self.speed(now));
                    let _ = writeln!(writer, "{line}");
                    let _ = writer.flush();
                    while self.next_bytes_milestone <= self.downloaded {
                        self.next_bytes_milestone += LINE_PROGRESS_UNKNOWN_STEP_BYTES;
                    }
                }
            }
        }
    }

    fn finish<W: Write>(&mut self, writer: &mut W, now: Instant) {
        let elapsed_secs = now.duration_since(self.started_at).as_secs();
        let summary = format!(
            "Downloaded {} ({} in {}). Extracting...",
            self.label,
            format_bytes(self.downloaded),
            format_duration(elapsed_secs),
        );
        match self.style {
            ProgressStyle::Inline => {
                self.write_inline(writer, &summary);
                let _ = writeln!(writer);
                let _ = writer.flush();
            }
            ProgressStyle::Line => {
                let _ = writeln!(writer, "{summary}");
                let _ = writer.flush();
            }
        }
    }

    fn write_inline<W: Write>(&mut self, writer: &mut W, text: &str) {
        let pad = self.last_inline_width.saturating_sub(text.len());
        let _ = write!(writer, "\r{text}{}", " ".repeat(pad));
        let _ = writer.flush();
        self.last_inline_width = text.len();
    }
}

async fn download_to_temp_file(
    url: &str,
    label: &str,
    progress_style: ProgressStyle,
) -> Result<TempArchive> {
    let mut response = reqwest_client().get(url).send().await?.error_for_status()?;
    let total = response.content_length();
    let seq = TEMP_ARCHIVE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "prismatic-{}-{seq}.zip",
        std::process::id()
    ));
    let temp = TempArchive { path };
    let mut file = fs::File::create(&temp.path).await?;

    let mut progress = DownloadProgress::new(label, total, progress_style, Instant::now());
    {
        let mut stderr = std::io::stderr();
        progress.start(&mut stderr);
    }

    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk).await?;
        let mut stderr = std::io::stderr();
        progress.update(&mut stderr, chunk.len() as u64, Instant::now());
    }
    file.flush().await?;
    {
        let mut stderr = std::io::stderr();
        progress.finish(&mut stderr, Instant::now());
    }
    Ok(temp)
}

async fn download_and_install_url(
    mod_: &Mod,
    label: &str,
    url: &str,
    progress_style: ProgressStyle,
) -> Result<()> {
    let archive = download_to_temp_file(url, label, progress_style).await?;
    let mod_clone = mod_.clone();
    let archive_path = archive.path.clone();
    tokio::task::spawn_blocking(move || install_from_path(&mod_clone, &archive_path)).await??;
    drop(archive);
    Ok(())
}

async fn nexus(
    mod_: Mod,
    label: &str,
    update_key: UpdateKey,
    api_key: String,
    progress_style: ProgressStyle,
) -> Result<UpdateResult> {
    let mod_id = update_key.id.trim();
    if mod_id.is_empty() || !mod_id.chars().all(|c| c.is_ascii_digit()) {
        bail!("Invalid Nexus mod ID: '{mod_id}'");
    }

    let file_info = resolve_nexus_file(mod_id, &api_key).await?;
    match request_nexus_download_url(&file_info.file_id, &api_key, None).await? {
        NexusDownloadOutcome::Url(url) => {
            download_and_install_url(&mod_, label, &url, progress_style).await?;
            Ok(UpdateResult::Success {
                new_version: file_info.version,
            })
        }
        NexusDownloadOutcome::NeedsNxmKey => Ok(UpdateResult::NeedsNxmLink(PendingNxmDownload {
            mod_id: mod_id.to_string(),
            file_id: file_info.file_id,
            new_version: file_info.version,
        })),
    }
}

enum NxmInputEvent {
    BrowserUrl(String),
    StdinLine(String),
    Eof,
    Cancelled,
}

enum PendingNxmOutcome {
    Result(UpdateResult),
    Cancelled,
}

async fn recv_nxm_or_stdin(
    nxm_session: Option<&mut NxmSession>,
    stdin_rx: &mut mpsc::UnboundedReceiver<Option<String>>,
) -> NxmInputEvent {
    if let Some(session) = nxm_session {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => NxmInputEvent::Cancelled,
            incoming = session.recv() => incoming.map_or(NxmInputEvent::Eof, NxmInputEvent::BrowserUrl),
            line = stdin_rx.recv() => line.flatten().map_or(NxmInputEvent::Eof, NxmInputEvent::StdinLine),
        }
    } else {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => NxmInputEvent::Cancelled,
            line = stdin_rx.recv() => line.flatten().map_or(NxmInputEvent::Eof, NxmInputEvent::StdinLine),
        }
    }
}

async fn handle_pending_nxm(
    mod_: &Mod,
    name: &str,
    pending: &PendingNxmDownload,
    api_key: &str,
    progress_style: ProgressStyle,
    mut nxm_session: Option<&mut NxmSession>,
    stdin_rx: &mut mpsc::UnboundedReceiver<Option<String>>,
) -> PendingNxmOutcome {
    let page_url = format!(
        "https://www.nexusmods.com/{NEXUS_GAME_DOMAIN}/mods/{}?tab=files&file_id={}&nmm=1",
        pending.mod_id, pending.file_id
    );
    let version_info = match mod_.manifest.version.as_deref() {
        Some(old) => format!("{old} -> {}", pending.new_version),
        None => pending.new_version.clone(),
    };
    eprintln!("\n[nexus] {name} ({version_info})");
    match open_url_in_browser(&page_url) {
        Ok(()) => {
            eprintln!("Opened in browser: {page_url}");
            eprintln!("Click \"Slow download\" in your browser.");
        }
        Err(err) => {
            eprintln!("Could not open browser automatically ({err}). Open this URL manually:");
            eprintln!("  {page_url}");
            eprintln!("Then click \"Slow download\" in your browser.");
        }
    }

    loop {
        eprint!("Waiting for nxm:// link (or paste one manually, or press Enter to skip): ");
        let _ = std::io::stderr().flush();
        let input = match recv_nxm_or_stdin(nxm_session.as_deref_mut(), stdin_rx).await {
            NxmInputEvent::BrowserUrl(url) => {
                eprintln!("\nReceived nxm:// link from browser.");
                url
            }
            NxmInputEvent::StdinLine(line) => {
                if line.trim().is_empty() {
                    return PendingNxmOutcome::Result(UpdateResult::Failure(
                        "Skipped (no nxm:// link provided)".into(),
                    ));
                }
                line
            }
            NxmInputEvent::Eof => {
                return PendingNxmOutcome::Result(UpdateResult::Failure(
                    "Skipped (no nxm:// link provided)".into(),
                ));
            }
            NxmInputEvent::Cancelled => return PendingNxmOutcome::Cancelled,
        };
        let params = match parse_nxm_url(&input, &pending.mod_id) {
            Ok(params) => params,
            Err(err) => {
                eprintln!("Invalid link: {err}");
                continue;
            }
        };
        match request_nexus_download_url(
            &params.file_id,
            api_key,
            Some((&params.key, params.expires)),
        )
        .await
        {
            Ok(NexusDownloadOutcome::Url(url)) => {
                return PendingNxmOutcome::Result(
                    match download_and_install_url(mod_, name, &url, progress_style).await {
                        Ok(()) => UpdateResult::Success {
                            new_version: pending.new_version.clone(),
                        },
                        Err(err) => UpdateResult::Failure(format!("Error: {err}")),
                    },
                );
            }
            Ok(NexusDownloadOutcome::NeedsNxmKey) => {
                return PendingNxmOutcome::Result(UpdateResult::Failure(
                    "Nexus API still rejected download with the provided nxm:// link".into(),
                ));
            }
            Err(err) => {
                eprintln!("{err}");
            }
        }
    }
}

fn install_from_path(mod_: &Mod, archive_path: &Path) -> Result<()> {
    let old_dir = mod_.path.join("../.old/");
    if !old_dir.is_dir() {
        std::fs::create_dir(&old_dir)?;
    }
    let old_dir = old_dir.canonicalize()?;
    let mod_dir_name = mod_
        .path
        .file_name()
        .ok_or_else(|| anyhow!("Invalid mod directory path"))?
        .to_string_lossy();
    let old_subdir = old_dir.join(format!(
        "{mod_dir_name} - {}",
        mod_.manifest.version.as_deref().unwrap_or("unknown")
    ));
    if old_subdir.is_dir() {
        bail!("File exists: {}", old_subdir.display());
    }
    let archive_file = std::fs::File::open(archive_path)?;
    let mut zip = ZipArchive::new(archive_file)?;
    if zip.is_empty() {
        bail!("Zip archive is empty");
    }
    let mut base: HashSet<String> = HashSet::new();
    for name in zip.file_names() {
        let name = name?;
        if let Some((root, _)) = name.split_once('/') {
            base.insert(root.to_string());
        }
    }
    if base.len() != 1 {
        bail!("Zip archive must contain exactly one item in the root");
    }
    let base = base
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("Zip archive root directory missing"))?;
    let new_dir = mod_.path.with_file_name(&base);
    std::fs::rename(&mod_.path, &old_subdir)?;
    if new_dir.exists() {
        bail!("File exists: {base}");
    }
    let parent_dir = mod_
        .path
        .parent()
        .ok_or_else(|| anyhow!("Mod directory has no parent"))?;
    zip.extract(parent_dir)?;
    for file in old_subdir.read_dir()?.flatten().filter(|file| {
        ["config.json", "config"].contains(&&*file.file_name().to_string_lossy())
    }) {
        let new_path = new_dir.join(file.path().strip_prefix(&old_subdir)?);
        if new_path.exists() {
            std::fs::rename(
                &new_path,
                new_path.with_file_name(format!("{}.new", file.file_name().to_string_lossy())),
            )?;
        }
        copy_recursive(&file.path(), &new_path)?;
    }
    Ok(())
}

fn copy_recursive(from: &Path, to: &Path) -> Result<()> {
    if from.is_file() {
        std::fs::copy(from, to)?;
    } else if from.is_dir() {
        std::fs::create_dir(to)?;
        for entry in from.read_dir()?.flatten() {
            copy_recursive(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else {
        bail!("{} is neither a file nor a directory", from.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_nxm_url() {
        let url = "nxm://stardewvalley/mods/1915/files/160463?key=abcDEF_123&expires=1798700000&user_id=42";
        let params = parse_nxm_url(url, "1915").expect("valid nxm url should parse");
        assert_eq!(
            params,
            NxmDownloadParams {
                file_id: "160463".into(),
                key: "abcDEF_123".into(),
                expires: 1_798_700_000,
            }
        );
    }

    #[test]
    fn rejects_wrong_mod_or_game_in_nxm_url() {
        let wrong_mod = "nxm://stardewvalley/mods/9999/files/160463?key=abc&expires=1798700000";
        assert!(parse_nxm_url(wrong_mod, "1915").is_err());

        let wrong_game = "nxm://skyrimspecialedition/mods/1915/files/160463?key=abc&expires=1798700000";
        assert!(parse_nxm_url(wrong_game, "1915").is_err());
    }

    #[test]
    fn rejects_missing_key_or_expires_in_nxm_url() {
        let missing_key = "nxm://stardewvalley/mods/1915/files/160463?expires=1798700000";
        assert!(parse_nxm_url(missing_key, "1915").is_err());

        let missing_expires = "nxm://stardewvalley/mods/1915/files/160463?key=abc";
        assert!(parse_nxm_url(missing_expires, "1915").is_err());

        let bad_expires = "nxm://stardewvalley/mods/1915/files/160463?key=abc&expires=notanumber";
        assert!(parse_nxm_url(bad_expires, "1915").is_err());
    }

    #[test]
    fn selects_primary_main_then_newest_main_then_update() {
        let files = vec![
            NexusGraphQlModFile {
                file_id: 1,
                version: Some("1.0.0".into()),
                category: Some("OLD_VERSION".into()),
                primary: 0,
                date: 100,
            },
            NexusGraphQlModFile {
                file_id: 2,
                version: Some("2.0.0".into()),
                category: Some("MAIN".into()),
                primary: 0,
                date: 200,
            },
            NexusGraphQlModFile {
                file_id: 3,
                version: Some("2.1.0".into()),
                category: Some("MAIN".into()),
                primary: 1,
                date: 150,
            },
        ];
        let picked = select_nexus_file(&files).expect("should select primary main file");
        assert_eq!(picked.file_id, "3");
        assert_eq!(picked.version, "2.1.0");

        let only_updates = vec![
            NexusGraphQlModFile {
                file_id: 10,
                version: Some("1.1.0".into()),
                category: Some("UPDATE".into()),
                primary: 0,
                date: 100,
            },
            NexusGraphQlModFile {
                file_id: 11,
                version: Some("1.2.0".into()),
                category: Some("UPDATE".into()),
                primary: 0,
                date: 200,
            },
        ];
        let picked = select_nexus_file(&only_updates).expect("should fall back to latest update");
        assert_eq!(picked.file_id, "11");
        assert_eq!(picked.version, "1.2.0");
    }

    #[test]
    fn distinguishes_hard_forbidden_from_free_account_403() {
        assert!(is_hard_forbidden(
            r#"{"title":"Forbidden","detail":"This file is quarantined and cannot be downloaded."}"#
        ));
        assert!(is_hard_forbidden(
            r#"{"title":"Forbidden","detail":"This mod is currently under moderation."}"#
        ));
        assert!(!is_hard_forbidden(
            r#"{"title":"Forbidden","detail":"A download key is required for non-premium users."}"#
        ));
    }

    #[test]
    fn formats_download_progress_and_emits_line_milestones() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(185), "3m 05s");

        let line = format_progress_line("Stardew Voices", 50 * 1024 * 1024, Some(100 * 1024 * 1024), 2.0 * 1024.0 * 1024.0);
        assert!(line.contains("50%"));
        assert!(line.contains("50.0 MB / 100.0 MB"));
        assert!(line.contains("2.0 MB/s"));
        assert!(line.contains("ETA 25s"));

        let start = Instant::now();
        let mut tracker = DownloadProgress::new("Test Mod", Some(1000), ProgressStyle::Line, start);
        let mut out = Vec::new();
        tracker.start(&mut out);
        tracker.update(&mut out, 50, start + Duration::from_secs(1)); // 5% -> no milestone
        tracker.update(&mut out, 100, start + Duration::from_secs(2)); // 15% -> emits 15%
        tracker.update(&mut out, 850, start + Duration::from_secs(4)); // 100% -> finished by finish()
        tracker.finish(&mut out, start + Duration::from_secs(4));

        let text = String::from_utf8(out).expect("utf-8 output");
        assert!(text.contains("Downloading Test Mod (1000 B)..."));
        assert!(text.contains("15%"));
        assert!(text.contains("Downloaded Test Mod (1000 B in 4s). Extracting..."));
        assert!(!text.contains('\r'));
    }

    #[test]
    fn emits_inline_carriage_return_updates() {
        let start = Instant::now();
        let mut tracker =
            DownloadProgress::new("Test Mod", Some(1000), ProgressStyle::Inline, start);
        let mut out = Vec::new();
        tracker.start(&mut out);
        tracker.update(&mut out, 500, start + Duration::from_millis(300));
        tracker.finish(&mut out, start + Duration::from_secs(1));

        let text = String::from_utf8(out).expect("utf-8 output");
        assert!(text.contains('\r'));
        assert!(text.contains("50%"));
        assert!(text.ends_with('\n'));
    }
}
