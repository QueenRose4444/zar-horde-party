# Zombies Aren't Real — More Players Co-op Mod

A drop-in, non-destructive native `winhttp.dll` proxy mod for **Zombies Aren't Real** that expands co-op from 2 players up to **3–8 players** (default **4**) and adds **configurable co-op money scaling** (including 2-player co-op).

## Features
- **3–8 Player Co-op** (default `max_players = 4`): uses the exact same normal **Steam Invite / Join Friend** flow (as well as `--coop-host` / `--coop-join` direct TCP). No special launcher or alternate networking method required.
- **Host-Relay Star Topology**: guests connect to the host as usual; the host relays lockstep battle commands, seals, state hashes, loadouts, pings, cursors, and stage/rule/plan updates to all players.
- **Independent Per-Player Battle Loadouts & Cooldowns**: extends the game's per-player battle stock (`PlayerStock[0..N-1]`) so all players keep independent battle abilities, SP, and recharge timers with deterministic lockstep execution.
- **Configurable Co-op Money Scaling** (`zar_moreplayers.ini`):
  - Default `money_mode = scaled`, `extra_player_bonus = 0.50` (+50% stage budget per extra player, split evenly):
    - **2 players**: 150% total (**75%** each)
    - **3 players**: 200% total (**66.7%** each)
    - **4 players**: 250% total (**62.5%** each)
  - Supports `equal_split` (`100% / N`), `fixed_per_player`, custom `extra_player_bonus` (e.g. `0.25`), and `money_multiplier`.
  - **Live Hot-Reload**: edit `zar_moreplayers.ini` while the game is running (~1s reload) and the Host automatically syncs the updated settings to all connected guests.
- **Drop-In & Save Safe**:
  - Leaves `zombies-arent-real.exe`, `steam_api64.dll`, `config.ini`, and `steam_cloud/` saves completely untouched.
  - Delete `winhttp.dll` at any time to return immediately to 100% vanilla and continue the exact same saves solo or with fewer players.
  - Mid-session guest disconnects do not kick remaining players; players joining mid-battle wait cleanly for the next stage/retry without stalling lockstep.

## Installation
1. Download `zar-more-players-v0.1.0-win64.zip` from [Releases](../../releases).
2. Extract `winhttp.dll` and `zar_moreplayers.ini` into your game folder (beside `zombies-arent-real.exe`, typically `...\steamapps\common\Zombies-Arent-Real\`).
3. Every player joining a 3+ player lobby installs the same `winhttp.dll`.
4. Launch the game normally through Steam and invite up to `max_players - 1` friends!

### Uninstall
Delete `winhttp.dll` (and optionally `zar_moreplayers.ini`) from the game folder.

## Configuration (`zar_moreplayers.ini`)
`zar_moreplayers.ini` is auto-created on first launch if missing. Host settings automatically sync to all connected guests.

```ini
[coop]
max_players = 4
ownership_mode = per_player

[economy]
money_mode = scaled
extra_player_bonus = 0.50
fixed_per_player_share = 0.50
money_multiplier = 1.00

[debug]
debug_log = true
```

Diagnostic logs are written to `logs/zar-more-players-<pid>.log`.

## Building From Source
Requires Rust (`x86_64-pc-windows-msvc`) and MSVC Build Tools:

```powershell
cargo test --lib
cargo build --release
```

Output DLL: `target/release/winhttp.dll`.

## License
MIT
