use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use crate::config::default_config_dir;

const NXM_GAME_DOMAIN: &str = "stardewvalley";
const HANDLER_BACKUP_FILE: &str = "nxm_handler.json";
const LISTENER_STATE_FILE: &str = "nxm_listener.json";

#[cfg(target_os = "windows")]
const WIN_NXM_KEY: &str = r"HKCU\Software\Classes\nxm";
#[cfg(target_os = "windows")]
const WIN_NXM_CMD_KEY: &str = r"HKCU\Software\Classes\nxm\shell\open\command";

#[cfg(all(unix, not(target_os = "macos")))]
const LINUX_DESKTOP_ID: &str = "prismatic-nxm.desktop";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct SavedHandler {
    previous_handler: Option<String>,
    #[serde(default)]
    temporary: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct ListenerState {
    port: u16,
    token: String,
    pid: u32,
}

pub struct NxmSession {
    listener: NxmWaitListener,
    restore_on_drop: bool,
}

impl NxmSession {
    pub async fn start() -> Result<Self> {
        let listener = NxmWaitListener::start().await?;
        let restore_on_drop = match activate_temporary_handler() {
            Ok(temporary) => temporary,
            Err(err) => {
                eprintln!(
                    "Warning: could not register temporary nxm:// handler ({err}); paste links manually."
                );
                false
            }
        };
        Ok(Self {
            listener,
            restore_on_drop,
        })
    }

    pub async fn recv(&mut self) -> Option<String> {
        self.listener.recv().await
    }
}

impl Drop for NxmSession {
    fn drop(&mut self) {
        if self.restore_on_drop {
            if let Err(err) = restore_temporary_handler() {
                eprintln!("Warning: could not restore previous nxm:// handler: {err}");
            }
        }
    }
}

pub struct NxmWaitListener {
    rx: mpsc::UnboundedReceiver<String>,
    state_path: PathBuf,
    accept_task: JoinHandle<()>,
}

impl NxmWaitListener {
    pub async fn start() -> Result<Self> {
        let state_path = state_dir()?.join(LISTENER_STATE_FILE);
        if let Some(parent) = state_path.parent() {
            fs::create_dir_all(parent).await?;
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let token = format!("{pid}-{port}-{nanos}");

        let state = ListenerState {
            port,
            token: token.clone(),
            pid,
        };
        fs::write(&state_path, serde_json::to_string(&state)?).await?;

        let (tx, rx) = mpsc::unbounded_channel();
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let tx = tx.clone();
                let expected_token = token.clone();
                tokio::spawn(async move {
                    let _ = handle_ipc_connection(stream, &expected_token, &tx).await;
                });
            }
        });

        Ok(Self {
            rx,
            state_path,
            accept_task,
        })
    }

    pub async fn recv(&mut self) -> Option<String> {
        self.rx.recv().await
    }
}

impl Drop for NxmWaitListener {
    fn drop(&mut self) {
        self.accept_task.abort();
        let _ = std::fs::remove_file(&self.state_path);
    }
}

async fn handle_ipc_connection(
    stream: TcpStream,
    expected_token: &str,
    tx: &mpsc::UnboundedSender<String>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read_result = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await;
    if read_result.is_err() {
        return Ok(());
    }
    let trimmed = line.trim();
    if let Some((token, url)) = trimmed.split_once(' ') {
        if token == expected_token && !url.is_empty() && tx.send(url.to_string()).is_ok() {
            let _ = write_half.write_all(b"OK\n").await;
            let _ = write_half.flush().await;
            return Ok(());
        }
    }
    let _ = write_half.write_all(b"ERR\n").await;
    let _ = write_half.flush().await;
    Ok(())
}

fn state_dir() -> Result<PathBuf> {
    default_config_dir()
        .or_else(|| Some(std::env::temp_dir().join("prismatic")))
        .ok_or_else(|| anyhow!("Could not determine prismatic state directory"))
}

fn backup_file_path() -> Result<PathBuf> {
    Ok(state_dir()?.join(HANDLER_BACKUP_FILE))
}

fn load_saved_handler() -> Result<Option<SavedHandler>> {
    let path = backup_file_path()?;
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let saved: SavedHandler = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    Ok(Some(saved))
}

fn write_saved_handler(saved: &SavedHandler) -> Result<()> {
    let path = backup_file_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(saved)?;
    std::fs::write(&path, format!("{body}\n"))
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn remove_saved_handler() {
    if let Ok(path) = backup_file_path() {
        let _ = std::fs::remove_file(path);
    }
}

fn is_prismatic_handler_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("prismatic") && lower.contains("nxm") && lower.contains("handle")
}

fn current_exe_clean() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Could not determine prismatic executable path")?;
    let s = exe.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        Ok(PathBuf::from(stripped))
    } else {
        Ok(exe)
    }
}

fn decide_session_registration(
    existing: Option<&str>,
    saved: Option<&SavedHandler>,
) -> SessionRegistrationPlan {
    if existing.is_some_and(is_prismatic_handler_command) {
        let was_temporary = saved.is_some_and(|s| s.temporary);
        return SessionRegistrationPlan::KeepExisting {
            restore_on_drop: was_temporary,
        };
    }
    SessionRegistrationPlan::InstallTemporary {
        previous_handler: existing.map(ToString::to_string),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionRegistrationPlan {
    KeepExisting { restore_on_drop: bool },
    InstallTemporary { previous_handler: Option<String> },
}

fn activate_temporary_handler() -> Result<bool> {
    let existing = query_current_os_handler()?;
    let saved = load_saved_handler()?;
    match decide_session_registration(existing.as_deref(), saved.as_ref()) {
        SessionRegistrationPlan::KeepExisting { restore_on_drop } => Ok(restore_on_drop),
        SessionRegistrationPlan::InstallTemporary { previous_handler } => {
            write_saved_handler(&SavedHandler {
                previous_handler,
                temporary: true,
            })?;
            if let Err(err) = install_os_handler() {
                remove_saved_handler();
                return Err(err);
            }
            Ok(true)
        }
    }
}

fn restore_temporary_handler() -> Result<()> {
    let saved = load_saved_handler()?;
    let Some(saved) = saved else {
        return Ok(());
    };
    if !saved.temporary {
        return Ok(());
    }
    if let Some(previous) = saved.previous_handler {
        restore_os_handler(&previous)?;
    } else if query_current_os_handler()?
        .as_deref()
        .is_some_and(is_prismatic_handler_command)
    {
        remove_os_handler()?;
    }
    remove_saved_handler();
    Ok(())
}

pub fn register_handler() -> Result<()> {
    let existing = query_current_os_handler()?;
    let already_saved = load_saved_handler()?;
    let previous_handler = match already_saved {
        Some(saved) => saved.previous_handler,
        None => existing.filter(|cmd| !is_prismatic_handler_command(cmd)),
    };
    write_saved_handler(&SavedHandler {
        previous_handler: previous_handler.clone(),
        temporary: false,
    })?;

    install_os_handler()?;
    println!("Registered prismatic as the nxm:// protocol handler.");
    if let Some(prev) = previous_handler {
        println!("Saved previous handler for forwarding/restore: {prev}");
    } else {
        println!("No previous nxm:// handler was registered.");
    }
    Ok(())
}

pub fn unregister_handler() -> Result<()> {
    let saved = load_saved_handler()?;
    if let Some(previous) = saved.and_then(|s| s.previous_handler) {
        restore_os_handler(&previous)?;
        remove_saved_handler();
        println!("Restored previous nxm:// handler: {previous}");
    } else {
        let current = query_current_os_handler()?;
        if current
            .as_deref()
            .is_some_and(is_prismatic_handler_command)
        {
            remove_os_handler()?;
            println!("Removed prismatic nxm:// protocol handler.");
        } else {
            println!("prismatic is not currently registered as the nxm:// handler.");
        }
        remove_saved_handler();
    }
    Ok(())
}

pub fn print_handler_status() -> Result<()> {
    let current = query_current_os_handler()?;
    let saved = load_saved_handler()?;
    match current {
        Some(cmd) => {
            if is_prismatic_handler_command(&cmd) {
                println!("Current nxm:// handler: prismatic ({cmd})");
            } else {
                println!("Current nxm:// handler: {cmd}");
            }
        }
        None => println!("Current nxm:// handler: (none)"),
    }
    match saved.and_then(|s| s.previous_handler) {
        Some(prev) => println!("Saved previous handler: {prev}"),
        None => println!("Saved previous handler: (none)"),
    }
    Ok(())
}

pub async fn handle_incoming_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if is_stardew_nxm_url(trimmed) && try_deliver_to_waiting_session(trimmed).await? {
        return Ok(());
    }

    if let Some(previous) = load_saved_handler()?.and_then(|s| s.previous_handler) {
        if !is_prismatic_handler_command(&previous) {
            forward_to_previous_handler(&previous, trimmed)?;
            return Ok(());
        }
    }

    eprintln!(
        "No active prismatic update session is waiting for this nxm:// link, and no previous handler is saved."
    );
    Ok(())
}

fn is_stardew_nxm_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "nxm"
        && parsed
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(NXM_GAME_DOMAIN))
}

async fn try_deliver_to_waiting_session(url: &str) -> Result<bool> {
    let state_path = state_dir()?.join(LISTENER_STATE_FILE);
    if !state_path.is_file() {
        return Ok(false);
    }
    let Ok(raw) = fs::read_to_string(&state_path).await else {
        return Ok(false);
    };
    let Ok(state) = serde_json::from_str::<ListenerState>(&raw) else {
        let _ = fs::remove_file(&state_path).await;
        return Ok(false);
    };

    let addr = format!("127.0.0.1:{}", state.port);
    let Ok(Ok(stream)) =
        tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(&addr)).await
    else {
        let _ = fs::remove_file(&state_path).await;
        return Ok(false);
    };

    let (read_half, mut write_half) = stream.into_split();
    let payload = format!("{} {url}\n", state.token);
    if write_half.write_all(payload.as_bytes()).await.is_err() || write_half.flush().await.is_err() {
        return Ok(false);
    }
    let mut reader = BufReader::new(read_half);
    let mut ack = String::new();
    match tokio::time::timeout(Duration::from_millis(1500), reader.read_line(&mut ack)).await {
        Ok(Ok(_)) => Ok(ack.trim() == "OK"),
        _ => Ok(false),
    }
}

#[cfg(target_os = "windows")]
fn parse_reg_query_default_value(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        for reg_type in ["REG_SZ", "REG_EXPAND_SZ"] {
            if let Some((_, value)) = trimmed.split_once(reg_type) {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn split_windows_command_template(template: &str, url: &str) -> Result<(String, Vec<String>)> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;

    for ch in template.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        tokens.push(current);
    }

    let mut iter = tokens.into_iter();
    let program = iter
        .next()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| anyhow!("Previous handler command is empty"))?;

    let mut replaced = false;
    let mut args: Vec<String> = iter
        .map(|arg| {
            let mut updated = arg;
            for placeholder in ["%1", "%L", "%l", "%*"] {
                if updated.contains(placeholder) {
                    updated = updated.replace(placeholder, url);
                    replaced = true;
                }
            }
            updated
        })
        .collect();

    if !replaced {
        args.push(url.to_string());
    }
    Ok((program, args))
}

#[cfg(target_os = "windows")]
fn query_current_os_handler() -> Result<Option<String>> {
    let output = Command::new("reg")
        .args(["query", WIN_NXM_CMD_KEY, "/ve"])
        .output()
        .context("Failed to execute reg.exe")?;
    if !output.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_reg_query_default_value(&stdout))
}

#[cfg(target_os = "windows")]
fn install_os_handler() -> Result<()> {
    let exe = current_exe_clean()?;
    let command_value = format!("\"{}\" nxm handle \"%1\"", exe.display());
    run_reg(&[
        "add",
        WIN_NXM_KEY,
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        "URL:Nexus Mod Manager Protocol",
        "/f",
    ])?;
    run_reg(&[
        "add",
        WIN_NXM_KEY,
        "/v",
        "URL Protocol",
        "/t",
        "REG_SZ",
        "/d",
        "",
        "/f",
    ])?;
    run_reg(&[
        "add",
        WIN_NXM_CMD_KEY,
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        &command_value,
        "/f",
    ])?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn restore_os_handler(previous: &str) -> Result<()> {
    run_reg(&[
        "add",
        WIN_NXM_CMD_KEY,
        "/ve",
        "/t",
        "REG_SZ",
        "/d",
        previous,
        "/f",
    ])
}

#[cfg(target_os = "windows")]
fn remove_os_handler() -> Result<()> {
    let output = Command::new("reg")
        .args(["delete", WIN_NXM_KEY, "/f"])
        .output()
        .context("Failed to execute reg.exe")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to delete nxm registry key: {}", stderr.trim());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn run_reg(args: &[&str]) -> Result<()> {
    let output = Command::new("reg")
        .args(args)
        .output()
        .context("Failed to execute reg.exe")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("reg.exe failed: {}", stderr.trim());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn forward_to_previous_handler(previous: &str, url: &str) -> Result<()> {
    let (program, args) = split_windows_command_template(previous, url)?;
    Command::new(&program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to launch previous nxm:// handler '{program}'"))?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn linux_desktop_file_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|dir| dir.join(".local").join("share")))
        .ok_or_else(|| anyhow!("Could not determine XDG data directory"))?;
    Ok(base.join("applications").join(LINUX_DESKTOP_ID))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn query_current_os_handler() -> Result<Option<String>> {
    let output = Command::new("xdg-mime")
        .args(["query", "default", "x-scheme-handler/nxm"])
        .output()
        .context("Failed to execute xdg-mime")?;
    if !output.status.success() {
        return Ok(None);
    }
    let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if val.is_empty() {
        Ok(None)
    } else {
        Ok(Some(val))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn install_os_handler() -> Result<()> {
    let exe = current_exe_clean()?;
    let desktop_path = linux_desktop_file_path()?;
    if let Some(parent) = desktop_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let desktop_entry = format!(
        "[Desktop Entry]\nType=Application\nName=Prismatic NXM Handler\nExec=\"{}\" nxm handle \"%u\"\nMimeType=x-scheme-handler/nxm;\nNoDisplay=true\nTerminal=false\n",
        exe.display()
    );
    std::fs::write(&desktop_path, desktop_entry)?;
    let status = Command::new("xdg-mime")
        .args(["default", LINUX_DESKTOP_ID, "x-scheme-handler/nxm"])
        .status()
        .context("Failed to execute xdg-mime")?;
    if !status.success() {
        bail!("xdg-mime failed to register {LINUX_DESKTOP_ID}");
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn restore_os_handler(previous: &str) -> Result<()> {
    let status = Command::new("xdg-mime")
        .args(["default", previous, "x-scheme-handler/nxm"])
        .status()
        .context("Failed to execute xdg-mime")?;
    if !status.success() {
        bail!("xdg-mime failed to restore {previous}");
    }
    if let Ok(path) = linux_desktop_file_path() {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn remove_os_handler() -> Result<()> {
    if let Ok(path) = linux_desktop_file_path() {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn forward_to_previous_handler(previous: &str, url: &str) -> Result<()> {
    let desktop_name = previous.trim_end_matches(".desktop");
    Command::new("gtk-launch")
        .args([desktop_name, url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to forward nxm:// link to '{previous}' via gtk-launch"))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn query_current_os_handler() -> Result<Option<String>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
fn install_os_handler() -> Result<()> {
    bail!("Automatic nxm:// registration is not yet supported on macOS; paste nxm:// links manually.")
}

#[cfg(target_os = "macos")]
fn restore_os_handler(_previous: &str) -> Result<()> {
    bail!("Automatic nxm:// handler restoration is not yet supported on macOS.")
}

#[cfg(target_os = "macos")]
fn remove_os_handler() -> Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn forward_to_previous_handler(_previous: &str, _url: &str) -> Result<()> {
    bail!("Forwarding nxm:// links is not supported on macOS.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_windows_handler_templates_and_substitutes_url() {
        let url = "nxm://skyrimspecialedition/mods/123/files/456?key=abc&expires=999";
        let (prog, args) = split_windows_command_template(
            r#""C:\Program Files\Black Tree Gaming Ltd\Vortex\Vortex.exe" -d "%1""#,
            url,
        )
        .expect("vortex command should parse");
        assert_eq!(prog, r"C:\Program Files\Black Tree Gaming Ltd\Vortex\Vortex.exe");
        assert_eq!(args, vec!["-d", url]);

        let (prog2, args2) =
            split_windows_command_template(r#""C:\MO2\nxmhandler.exe" "%1""#, url)
                .expect("mo2 command should parse");
        assert_eq!(prog2, r"C:\MO2\nxmhandler.exe");
        assert_eq!(args2, vec![url]);

        let (prog3, args3) = split_windows_command_template(r"C:\Tools\handler.exe", url)
            .expect("command without placeholder should append url");
        assert_eq!(prog3, r"C:\Tools\handler.exe");
        assert_eq!(args3, vec![url]);
    }

    #[test]
    fn detects_stardew_nxm_urls_and_prismatic_handler() {
        assert!(is_stardew_nxm_url(
            "nxm://stardewvalley/mods/1915/files/160463?key=abc&expires=123"
        ));
        assert!(is_stardew_nxm_url(
            "NXM://StardewValley/mods/1915/files/160463?key=abc&expires=123"
        ));
        assert!(!is_stardew_nxm_url(
            "nxm://skyrimspecialedition/mods/1/files/2?key=abc&expires=123"
        ));
        assert!(!is_stardew_nxm_url("https://www.nexusmods.com/stardewvalley/mods/1915"));

        assert!(is_prismatic_handler_command(
            r#""C:\Users\me\.cargo\bin\prismatic.exe" nxm handle "%1""#
        ));
        assert!(!is_prismatic_handler_command(
            r#""C:\MO2\nxmhandler.exe" "%1""#
        ));
    }

    #[test]
    fn plans_temporary_registration_and_restores_only_when_not_already_prismatic() {
        assert_eq!(
            decide_session_registration(Some(r#""C:\MO2\nxmhandler.exe" "%1""#), None),
            SessionRegistrationPlan::InstallTemporary {
                previous_handler: Some(r#""C:\MO2\nxmhandler.exe" "%1""#.into()),
            }
        );

        assert_eq!(
            decide_session_registration(None, None),
            SessionRegistrationPlan::InstallTemporary {
                previous_handler: None,
            }
        );

        let permanent_saved = SavedHandler {
            previous_handler: Some(r#""C:\MO2\nxmhandler.exe" "%1""#.into()),
            temporary: false,
        };
        assert_eq!(
            decide_session_registration(
                Some(r#""C:\Users\me\.cargo\bin\prismatic.exe" nxm handle "%1""#),
                Some(&permanent_saved),
            ),
            SessionRegistrationPlan::KeepExisting {
                restore_on_drop: false,
            }
        );

        let stale_temp_saved = SavedHandler {
            previous_handler: Some(r#""C:\MO2\nxmhandler.exe" "%1""#.into()),
            temporary: true,
        };
        assert_eq!(
            decide_session_registration(
                Some(r#""C:\Users\me\.cargo\bin\prismatic.exe" nxm handle "%1""#),
                Some(&stale_temp_saved),
            ),
            SessionRegistrationPlan::KeepExisting {
                restore_on_drop: true,
            }
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn parses_reg_query_output() {
        let sample = "\r\nHKEY_CURRENT_USER\\Software\\Classes\\nxm\\shell\\open\\command\r\n    (Default)    REG_SZ    \"C:\\Program Files\\Vortex\\Vortex.exe\" -d \"%1\"\r\n\r\n";
        assert_eq!(
            parse_reg_query_default_value(sample).as_deref(),
            Some(r#""C:\Program Files\Vortex\Vortex.exe" -d "%1""#)
        );
    }

    #[tokio::test]
    async fn local_ipc_delivers_url_when_waiting() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("should bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let token = "test-token".to_string();
        let (tx, mut rx) = mpsc::unbounded_channel();

        let expected = token.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            handle_ipc_connection(stream, &expected, &tx)
                .await
                .expect("ipc handler");
        });

        let mut client = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .expect("connect");
        let url = "nxm://stardewvalley/mods/1915/files/160463?key=abc&expires=1798700000";
        client
            .write_all(format!("{token} {url}\n").as_bytes())
            .await
            .expect("write");
        client.flush().await.expect("flush");
        let mut reader = BufReader::new(client);
        let mut ack = String::new();
        reader.read_line(&mut ack).await.expect("read ack");
        assert_eq!(ack.trim(), "OK");

        let received = rx.recv().await.expect("should receive url");
        assert_eq!(received, url);
        server.await.expect("server join");
    }
}
