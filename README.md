# osu!ST · Server Tweaks

osu!ST is a Windows launcher and local gateway for **osu!stable**. It manages server profiles, runs an offline Local server, and adds a chat for tools such as PP calculation and practice beatmap generation. The desktop manager is available in English and Russian.

## Quick start

1. Download the Windows x64 archive from [Releases](../../releases). Extract `osu-st.exe` and `osu-gate.exe` into the same folder.
2. Run `osu-st.exe`. Under **General**, set your osu!stable installation and check the **Songs** folder. Set the Songs path explicitly if your library is stored elsewhere.
3. On the **Servers** page, open the hosts setup menu and apply the entry for `gateway.osu-st.local`. Windows asks for administrator approval for this hosts change. The manager, gateway, and game run with regular user permissions.
4. Check the certificate indicator on the **Launch** card. The local HTTPS certificate is installed in the current user's certificate store.
5. Select a profile and use **Connect and launch**. For an offline account, create a **Local** profile and register a player first.

The launcher can also start the gateway by itself or create a desktop shortcut for the selected profile. When the game is launched through the manager, the gateway normally stops when the game closes.

## Server profiles

- Store separate profiles for Bancho, Akatsuki, other compatible servers, and the offline Local server. Profiles retain their own sign-in snapshots.
- Drag entries in the profile dropdown to change their order. The selected profile is the active profile.
- Customize the nickname, avatar, rank, PP, and accuracy displayed on your own client. These appearance settings apply locally.
- Switch to a previously signed-in profile from the game with `!profile Profile Name`. The client reconnects after the target server accepts the login. For score submission on the target server, open that profile directly from the manager.

## osu!direct, download mirrors, and online leaderboards

The **osu!supporter** page controls optional gateway features per profile. Enter an osu! API v2 Client ID and Client Secret for features that use the public API, and select a download mirror. Gateway settings take effect the next time it starts.

- **Direct search and downloads** use public beatmap metadata and a configured archive mirror. The gateway can try fallback mirrors when a download fails.
- **Auto mirror selection** learns from successful downloads during the current gateway session. Timeouts, temporary server failures, and rate limits put a mirror on cooldown. A missing beatmapset is tracked separately for each mirror and archive variant.
- **Bancho leaderboard views** include selected mods, friends, and country when the profile and API settings allow them. The country view is assembled from available public API results and can be partial.
- **FC in the selected-mods leaderboard** is a separate option under **General**. It displays a reference row at rank zero with the PP for a 100% full combo on the selected map and mods. It works in osu!standard Vanilla, Relax, and Autopilot on Local and supported remote profiles when the client can open that view.

osu!ST is an independent project. Check the rules of the server you connect to before enabling online gateway features.

## Offline Local server

Hover over **Add** in the profile toolbar and choose **Local**. Use **Register player** to create a local account, or **osu! login** to select an existing one. Each Local profile has its own database, accounts, and score history.

- The **Local Server** page lists players and leaderboards. Open a player profile to see statistics and top plays. osu!standard separates **Vanilla**, **Relax**, and **Autopilot** scores, ranks, and PP.
- **General → Local map leaderboards** controls how in-game map leaderboards select and order each player's best result in those three variants. Choose **By score** or **By PP per score**. In the PP view, osu!stable's fixed **Score** label displays rounded PP.
- **Map status** can treat all maps as ranked or use the status from a supported remote profile. Use `!status` to check the selected difficulty's status or set a local override.
- **Save Relax and Autopilot to local osu! scores** is an optional setting under **General**. When launching through the manager, completed Local plays with replays can be added to osu!stable's local records after the game closes. They appear the next time the client starts.

## Chat commands

After connecting, open **#osu!ST** for commands and replies. Select a map and open its network leaderboard before using commands that need the current difficulty.

| Command | What it does |
| --- | --- |
| `!help` | Lists the available osu!ST commands. |
| `!pp` | Calculates PP for the selected map in No Mod. Pass an accuracy or mods to change the calculation, for example `!pp 98 HDDT`. |
| `!with HDDT` | Recalculates the last map used with `!pp`, using the new mods and the same accuracy. |
| `!train rate=1.2 ar=9.5 od=8` | Generates a practice copy of the selected installed difficulty. See the options below. |
| `!profile Akatsuki` | Switches to a profile that has already been signed in through the manager. Profile names with spaces can be entered directly. |
| `!local rank=1 pp=10000 acc=100 nick=Local Name` | Changes the local rank, PP, accuracy, or nickname. Include only the fields you want to set. |
| `!status ranked` | Sets the selected map's status on Local. Run `!status` to inspect it, and `!status auto` to restore automatic status selection. |
| `!mirror` or `!mirror 332532` | Posts up to four download links in the current online multiplayer lobby. Run it in the lobby or from **#osu!ST** while in a lobby. |

### Practice beatmaps

The in-game trainer creates a separate difficulty from an installed map, inspired by [osu-trainer](https://github.com/FunOrange/osu-trainer). The source difficulty is kept as-is.

- Use `rate=1.2` for a speed multiplier from **0.5× to 2×**, or `bpm=220` to set the base tempo.
- Set any combination of `ar`, `od`, `cs`, and `hp` from **0 to 10**.
- Add `nospinners` to remove spinners or `pitch` to change the audio pitch along with the tempo.
- Speed changes require **FFmpeg** on `PATH`. Timing and audio are adjusted together. Speed-adjusted copies omit video and storyboards.
- The gateway creates a local `.osz` and requests import in the running client. Look for `osusttrainer` in song select to find training copies. If import is unavailable, the chat reply shows the path to the archive.

## Data and architecture

- **osu-st.exe** is the Rust desktop manager. It manages profiles, launches osu!stable, and passes the chosen settings to the gateway.
- **osu-gate.exe** is the Rust gateway. It routes the supported game requests, implements the offline server, and handles osu!ST chat commands.
- User settings, caches, logs, local server databases, and practice exports are stored under `%APPDATA%\osu!ST`. Local server data lives in `local-servers`, and practice archives waiting for import live in `trainer`.

## Build and release

From the repository root in PowerShell:

```powershell
.\build.ps1 -Release -BuildGateway
```

This builds both programs and copies the EXEs to the repository root. Omit `-BuildGateway` to use the bundled gateway in `crates/gateway/prebuilt`. Windows builds need the resource compiler for the selected Rust toolchain, such as `rc.exe` for MSVC or `windres` for GNU.

Run the test suites independently:

```powershell
cargo test --workspace --locked
cargo test --manifest-path crates/gateway/Cargo.toml --locked
```

The [Windows build and release workflow](.github/workflows/rust.yml) builds and tests both programs and uploads a ZIP containing the two EXEs. Pushing a version tag such as `v2.2.0` publishes that tested ZIP in GitHub Releases.
