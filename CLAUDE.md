# Tollgate project notes

Use `README.md` for the user guide. This file records the current development and deployment state for anyone working in this checkout.

## Current setup (verified 24 December 2026)

- The Mac mini (`mewtMini`) is the **only active scheduler**. Its `tollgate-server` runs schedules, timers, and the 24/7 activity log from `/var/lib/tollgate`. The Windows app has `desktop_scheduler_enabled=false` (**Settings → Where schedules run → Server runs schedules**). Do not turn the Windows scheduler back on while the server scheduler is active.
- The Mac mini web app is reachable on the LAN at `http://192.168.4.20:8790/` and through Tailscale at `https://adpc-macmini.taila1cfba.ts.net/`. Both the Windows desktop app (`%LOCALAPPDATA%\Tollgate\tollgate.exe`) and the deployed server (`/usr/local/bin/tollgate-server`, updated 24 December 2026 from `5627225`) run the current shared UI. Both localhost and Tailscale `/api/health` endpoints reported healthy and signed in on 24 December 2026. The deployed server listens on port 8790; do not change that route as part of a desktop build.
- The Windows app connects to the Mac mini over Tailscale HTTPS (`https://adpc-macmini.taila1cfba.ts.net/`) for **two-way device name and group sync** (and read-only Schedules + 24/7 Activity). Server `nicks` and `groups` are authoritative. Windows refreshes them every 15 seconds, writes changes to the server first, and keeps a local mirror for outages. If the server is unreachable, new name/group edits fail rather than silently becoming local-only. Windows keeps its other preferences locally.
- The sync password is stored under the Windows user account with DPAPI in `prefs-sync.json` inside the Tauri app data directory. Do not print, commit, or request it in chat. **Settings → Names and groups sync → Connect through** offers one-click **Tailscale (anywhere)** and **Home Wi-Fi only** (LAN HTTP, which sends Basic-auth unencrypted) choices (`SERVER_ROUTES` in `ui/app.js`); the address field still takes any root URL. Leaving the password blank on an existing connection reuses the saved DPAPI password.
- Manual pause/resume/block controls still work from Windows. In server mode, the Windows Schedules tab fetches the Mac mini's schedules and shows a read-only view, with an **Open web app to edit** button and a retry/error state, and the Activity tab fetches the server's 24/7 event log (`get_server_events`). Create or edit schedules and timed pauses in the server web app. The Windows app retains old local schedule files but does not execute them in server mode. The server data is displayed separately from local `schedules` in the UI, so local group-follow behavior is unchanged.
- In the Windows Devices view, the Online/Paused/Blocked/Offline totals filter the device list. Clicking the active total or **Clear filter** resets it. Choosing a group switches back to the group view; **All** clears both filters. The group action buttons always apply to the whole group. **Edit group** has search plus status and Selected filters; filtering never changes membership or the picked count. Switching device-list filters clears any pending bulk selection so hidden devices cannot receive a bulk action by surprise.
- **Themes:** `ui/app.js` provides a theme controller (`THEMES`, `getThemeState()`, `setTheme({ style, mode })`, `applyTheme()`, exposed on `window.TollgateTheme`) with two styles in `ui/style.css` (`data-style="boreal"` and `data-style="classic"`), each supporting `default`, `system`, `light`, and `dark` color modes (`data-theme`). **Boreal** (Alpine Sky & Seafoam Emerald) defaults to light mode; **Classic** (original Slate & Indigo) defaults to dark on desktop and light on web. Switchable from **Settings → Appearance** and the quick toggle button in `.side-nav` / `.web-nav`.

## Code map

- `crates/core/src/lib.rs`: eero client, local data storage, timers, schedules, 24/7 activity event log (`events.json`, random MAC / Guest Wi-Fi / node detection), scheduler loop, preference key allowlist.
- `crates/server/src/main.rs`: headless HTTP server, Basic auth, `/api/{cmd}`, `/api/events`, `/api/health`, and embedded UI serving.
- `src/main.rs`: Windows Tauri commands, tray, autostart, scheduler mode, server schedule/event proxying, and sync command wiring.
- `src/prefs_sync.rs`: server preference client, URL validation, DPAPI password storage, sync status, and tests.
- `ui/index.html`, `ui/app.js`, `ui/style.css`: shared desktop and browser UI (Devices, Schedules, Activity, Settings, Boreal/Classic themes); no JavaScript bundler (`frontendDist: ./ui`).
- `deploy/`: Linux installer, systemd unit, Mac mini power-on helper.

## Build and verification

```text
cargo check -p tollgate --offline
cargo test -p tollgate --offline prefs_sync
node --check ui/app.js
cargo build --release -p tollgate --offline
```

The Windows executable is **`target/release/tollgate.exe`**. Rebuild in that same directory; do not create another release folder. The Start Menu shortcut (`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Tollgate.lnk`) launches the installed copy at **`%LOCALAPPDATA%\Tollgate\tollgate.exe`**. **Every time you make a new Windows release build**, stop any running `tollgate.exe`, copy `target/release/tollgate.exe` over `%LOCALAPPDATA%\Tollgate\tollgate.exe` (verify the hash/timestamp), and relaunch `%LOCALAPPDATA%\Tollgate\tollgate.exe` so the Start Menu entry never runs a stale copy.

To update the Linux server on `mewtMini` (`/home/mewt/tollgate`): pull `main`, run `cargo build --release -p tollgate-server`, then install `/home/mewt/tollgate/target/release/tollgate-server` to `/usr/local/bin/tollgate-server` with interactive `sudo` and restart `tollgate.service`.

`Cargo.toml` and `tauri.conf.json` both carry the app version and must agree for a release. `cargo tauri build` makes the NSIS installer. The desktop app data lives under `%APPDATA%\dev.mewt.eero-widget`; the server data lives under `/var/lib/tollgate`.

## Shared checkout

Inspect `git status` and diffs before editing; preserve other agents' changes. `graphify-out/` and `.graphifyignore` exist in the checkout and are unrelated to app builds — keep them untracked. `mewtMini` has SSH access (`mewt@adpc-macmini.taila1cfba.ts.net`), while `sudo` requires an interactive password (never ask for or store it in chat).
