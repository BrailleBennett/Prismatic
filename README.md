# Prismatic
A CLI tool for updating Stardew Valley mods.

## Installation
To install run `cargo install --git https://github.com/braillebennett/prismatic`.

## Usage
To update all mods simply run `prismatic update`.
To check your installed SMAPI version against the latest release, run `prismatic smapi` (SMAPI updates are also checked
automatically during `prismatic update`, and the detected version is shown in `prismatic list`).
The mod directory is auto-detected from your Steam (including custom Steam libraries), GOG, or Xbox Game Pass Stardew
Valley install and saved in `config.json` as `mods_dir`. You can edit `mods_dir` in the config file or override it per
run with `-d <dir>` (e.g. `prismatic -d <dir> update`).

### Configuration & Sources
Mod sources (GitHub and Nexus Mods) are configured through a JSON config file (comments supported), loaded from:
- Windows: `%APPDATA%\prismatic\config.json`
- macOS: `~/Library/Application Support/prismatic/config.json`
- Linux: `$XDG_CONFIG_HOME/prismatic/config.json` (or `~/.config/prismatic/config.json`)

You can also pass a custom path with `-c <path>` / `--config <path>`.

```json
{
  "is_first_run": false,
  "mods_dir": "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Stardew Valley\\Mods",
  "progress": "inline",
  "github": {
    "enabled": true
  },
  "nexus": {
    "enabled": true,
    "api_key": "your-nexus-personal-api-key"
  }
}
```

- `"mods_dir"` is auto-detected from your Stardew Valley installation and used automatically when `-d` is not passed.
- `"progress"` controls download progress output: `"inline"` (default, updates a single terminal line in place with %, MB, speed, and ETA) or `"line"` (prints clean newline updates every 10% for screen readers / Braille displays). Can also be overridden per run with `--progress inline` or `--progress line`.
- On first run (`is_first_run: true`), `prismatic` runs an interactive setup wizard that lets you press Enter to open `https://www.nexusmods.com/settings/api-keys` in your browser, paste your Personal API Key, and validates it live against Nexus Mods before saving it into the config file. You can re-run the wizard anytime with `prismatic setup`.
- Both `"github"` and `"nexus"` default to `"enabled": true`; set `"enabled": false` under either to disable it.
- Generate a Nexus Personal API Key (available to both free and Premium accounts) at `https://www.nexusmods.com/settings/api-keys`.
- You can optionally provide or override the Nexus API key with the `NEXUS_API_KEY` environment variable.
- **Premium accounts**, **official files**, and **mods with direct downloads enabled** download automatically.
- **Free accounts** on standard mods will have each mod file's Nexus download page automatically opened in their default
  browser; click **Slow download** and either let the `nxm://` handler pass the link automatically (see below) or paste
  the `nxm://` link into the terminal.

### Automatic `nxm://` Handler
When `prismatic update` needs `nxm://` links for a free account on Windows or Linux, it automatically saves your
existing `nxm://` handler (if any), temporarily registers itself for the session, and restores the previous handler
(or removes its temporary registration) when the session ends or is interrupted with Ctrl+C—unless `prismatic` was
already permanently registered. While a session is active, `nxm://` links for other games are forwarded to your
previous mod manager.

You can also manage registration manually if desired:
- `prismatic nxm register` — permanently registers `prismatic` for `nxm://` (saving any previous handler for forwarding/restore).
- `prismatic nxm status` — shows the current OS `nxm://` handler and any saved previous handler.
- `prismatic nxm unregister` — restores the saved previous handler (or removes the `nxm://` registration if none existed).

### Config Files
Currently only files or directories named `config` or `config.json` are copied when updating.
When updating the mod's directory is moved into `.old` and is otherwise untouched,
if some config files aren't automatically copied they can manually be copied from there.
