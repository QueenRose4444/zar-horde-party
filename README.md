# Zombies Aren't Real — More Players Co-op Mod

A drop-in, non-destructive native `winhttp.dll` mod for **Zombies Aren't Real** that expands co-op from 2 players up to **3–8 players** (default **4**) and adds **configurable co-op money scaling** (including 2-player co-op). The same DLL is also a small **mod loader** with an in-game **Settings > MODS** page.

## Features
- **3–8 Player Co-op** (default `max_players = 4`): uses the exact same normal **Steam Invite / Join Friend** flow (as well as `--coop-host` / `--coop-join` direct TCP). No special launcher or alternate networking method required.
- **Host-Relay Star Topology**: guests connect to the host as usual; the host relays lockstep battle commands, seals, state hashes, loadouts, pings, and stage/rule/plan updates to all players. Planning cursors are batched: the host sends each guest the other guests' cursors in one message, at most about 15 times a second and only when one moved.
- **Every player as themselves**: each player has their own colour (picked on the MODS page) and name, and every other player's planning cursor is drawn in its colour with its name. Where the game names "the partner" for one build, it names the player who built it (see [Players, names and colours](#players-names-and-colours)).
- **Independent Per-Player Battle Loadouts & Cooldowns**: extends the game's per-player battle stock (`PlayerStock[0..N-1]`) so all players keep independent battle abilities, SP, and recharge timers with deterministic lockstep execution.
- **Configurable Co-op Money**:
  - Default `money_mode = per_player`, `coop_bonus_percent = 50`: every player gets a fixed share of the solo stage grant, `50% * (1 + coop_bonus_percent / 100)`:
    - `coop_bonus_percent = 0`: **50%** each (exact vanilla 2-player share)
    - `coop_bonus_percent = 50` (default): **75%** each
    - `coop_bonus_percent = 100`: **100%** each (full solo stage grant)
  - Because the share is the same at any player count, a player joining or leaving never changes anyone else's money; a joiner simply receives their own share.
  - Also supports `scaled`, `equal_split` (`100% / N`), `fixed_per_player`, custom `extra_player_bonus`, and `money_multiplier`.
  - **100% per-player cap**: every mode's final per-player share (after `money_multiplier`) is capped at **100%** (`1.0`) of a solo stage grant, because the game clamps each player's planning money every frame to the sum of the solo stage grants so far (any share above 1.0 would be cut by the game).
- **Planning money fixes**: players who joined in the menu no longer get the game's one-time "over budget" hint at the start of planning (the money is rescaled once the stage's cash exists), and with `ownership_mode = shared` selling another player's build in the same change as a partner's owed build still refunds its builder.
- **Settings > MODS page** in the game's own settings screen (see below): change the mod's settings in game; they are saved and applied at once.
- **Live Hot-Reload**: editing the ini while the game runs also works (~1 s); in co-op the host sends the new settings to every guest.
- **Mod loader**: loads `mods/*.dll` and Ultimate ASI Loader style `scripts/*.asi` plugins, so other mods that would also ship as `winhttp.dll` can be used beside this one (see below).
- **Per-player co-op saves** (since v0.1.3): each player's builds and money are kept beside the game's save, so a co-op campaign can be continued with the same players in any join order, with fewer, more or different players, or without the mod (see [Co-op saves](#co-op-saves)).
- **Drop-In**:
  - Leaves `zombies-arent-real.exe`, `steam_api64.dll` and `config.ini` untouched. The game's own campaign save (`steam_cloud/progress/*.progress`) is still written by the game, in its own format; when the host saves a co-op game the mod fills in the team's money there (see [Co-op saves](#co-op-saves)), so a game without the mod can still continue it.
  - Delete `winhttp.dll` to return to the vanilla game. A save made in a 3+ player game then continues solo or as a vanilla 2-player game: all guest builds go to the one vanilla guest, and the game's own money limits apply (see [Without the mod](#without-the-mod)).
  - Mid-session guest disconnects do not kick remaining players; players joining mid-battle wait cleanly for the next stage/retry without stalling lockstep.
- **Build check**: the mod only patches the game build it was made for; after a game update it switches itself off (the game runs normally) until the mod is updated.

## Installation
1. Download the release zip from [Releases](../../releases).
2. Put `winhttp.dll` in your game folder (beside `zombies-arent-real.exe`, typically `...\steamapps\common\Zombies-Arent-Real\`).
3. Every player joining a 3+ player lobby installs the same `winhttp.dll`.
4. Launch the game normally through Steam and invite up to `max_players - 1` friends!

### Uninstall
Delete `winhttp.dll` from the game folder. The `mods/` folder can stay or go; the game never reads it.

## Files and folders
Everything the mod writes lives in a `mods/` folder beside the game exe (created on first launch):

```
zombies-arent-real.exe
winhttp.dll                          this mod (and the mod loader)
mods/
  configs/zar-more-players.ini       this mod's settings (created on first launch; an old
                                     zar_moreplayers.ini beside the exe is moved here once)
  configs/<mod>.ini                  each loaded mod's settings
  logs/zar-more-players-<pid>.log    this mod's diagnostic log (debug_log; newest 10 kept)
  logs/mod-loader.log                what the loader loaded or refused, every launch
  <mod>.dll                          other mods to load
scripts/
  <plugin>.asi                       Ultimate ASI Loader style plugins to load
```

The game cleans its own `logs/` folder at startup, so nothing of ours goes there.

## The Settings > MODS page
Open **Settings** (main menu or in game) and pick **MODS** under GAME FILES. The page uses the game's own buttons, toggles and colours.

- The row of buttons at the top lists every loaded mod: **MORE PLAYERS** and **CO-OP SAVES** first, then each file from `mods/` and `scripts/` (one that failed to load is listed with the reason, in red).
- **More Players** shows: max players, who can change builds (ownership), money mode, **Co-op bonus** (`+0%` to `+100%` in steps of 10), bonus per extra player, money each (fixed), money multiplier, what happens when players join or leave, how much of the host's solo savings the host keeps, and **My colour** (shown in that colour). Rows that do not apply to the chosen money mode are greyed out (for example, `When players join/leave` is greyed out in `PER PLAYER` mode). A note under the rows shows what each player gets (e.g. *Each player gets 75% of a solo stage's money*), plus a dollar estimate while in a stage (e.g. *about $4,917 each this stage*). `<` and `>` change a value; the change is written to `mods/configs/zar-more-players.ini` at once and applied:
  - outside co-op it is used by the next session you host;
  - while you host, it applies now and is sent to every guest;
  - as a guest the page shows the **host's** settings, read only (in co-op the host's settings count); **My colour** stays yours to change, and the others see the new colour at once. When another player already has your colour, a yellow line under the rows says which colour you show as instead.
- The notes under the rows end above the `[Esc] back  [Tab] next tab` keys line, wherever the game puts that line for the window's size and the monitor's scaling (the game draws its UI about 1.3x bigger on a 150% monitor); when they would not fit, the least needed note (where the ini is saved) is left out first. A long file path in a note breaks between folders.
- Only the changed line of the ini is rewritten: comments and other settings stay as they are.
- Settings not on the page (each slot's default colour `p1`..`p8`, network timeouts, `debug_log`, `allow_unknown_build`, `away_reprice_credit`) are still in the ini.

## Players, names and colours
Everything here is for show: none of it goes into the battle simulation, its commands or its state hash.

- **Names**: each player's Steam name (or the name a direct-TCP game sends in its Hello); a player with no name shows as `Host` or `Player N` (N = their slot, the host being 1).
- **Colours**: each slot has a default colour (`[colors] p1`..`p8`: blue, orange, green, purple, gold, cyan, pink, coral). A player can pick their own with **My colour** on the MODS page (`[colors] mine`, one of blue, orange, green, purple, gold, cyan, pink, coral, red, lime, white, brown; `auto` = the slot's colour). The host sends every player's colour to everyone, so all screens agree.
- **Two players with one colour**: the host settles it the same way every time. The host keeps its colour, then the guests in the order they joined; a guest whose colour is taken shows as the next free palette colour after it (one nobody else wants, if there is one). Nobody's saved pick is changed: it comes back when the colour is free again. The player who shows as another colour is told once, for example *CO-OP: ORANGE is Player 2's: you show as GREEN.*, and the same line is on their MODS page.
- **Cursors**: in planning, every other player's cursor is drawn the way the game draws its partner's (a dot with a name box), in that player's colour with that player's name. When cursors are close together, their name boxes stack downwards instead of covering each other. The game's own single partner cursor is not used in a modded session.
- **Who you play with**: the planning screen's *CO-OP with ...* line, the Owners view legend and the leave dialog list the other players' names. With long names they are all cut to the same length so the list stays within 60 letters.
- **Who built it**: where the game names "the partner" for one build, the mod names the player who built it: the *that belongs to ...* flash (Refund or a change on someone else's build), the delete-zone confirm, and the stats panel's *Owned by ...* row. The host sends guests who built each build (a hash of the build line and a player id), so guests can name the host and other guests.
- **Pings** (Alt+click): each ping is drawn in the colour of the player who sent it, on every screen. In a game with a player who has no More Players, pings keep the game's two colours.
- **Owners view (Shift+V)**: a safe zone is shaded, and a building holding a player's unit is tinted, in its builder's colour. The legend shows **YOU** in your colour, the other players' swatch in stripes of their colours and, with three or more players, each name in its own colour. Right after a guest's build, another guest can see it in the game's colour for a moment, until the host's list of builders arrives (the map is coloured again then).
- **Stats panel**: the *Owned by ...* row is written in the builder's colour.
- **Main menu**: with three or more players the co-op button says `3P  CONNECTED` (the game cuts the names to 16 letters there, which made the button run over QUIT in a small window).
- Notices: when a player without the mod joins, the host's notice fits a small window: *CO-OP: Player 2 has no More Players: 2P game.* The game shows these on the menus' status line, not during planning.
- Network: three mod messages (`PLAYER_COLORS`, `CURSORS`, `OWNER_MAP`); an older version of the mod ignores them. Since v0.1.2 `PLAYER_COLORS` from the host carries the colour each player shows as, and `OWNER_MAP` lists the host's own builds too (the game writes a stage's new builds as `p ...` lines for everyone, the host's included).

## Co-op saves
The game itself saves a co-op campaign for two players: the host, and one partner whose builds and money are kept as one block. With three or more players that block mixed every guest together. Since v0.1.3 the host's mod also writes a record of who is who.

**Where.** `mods/saves/progress/<campaign>.coop.ini` beside the game's own `steam_cloud/progress/<campaign>.progress` (only the host writes or reads it). It lists each player's slot: their IDs, name, colour, money (`cash`, and `carry` for money carried from the last won stage) and their builds. It also holds a fingerprint of the game's save, so a record that no longer matches it (the save was played on without the mod, or replaced) is not used.

**Player IDs.** Players are matched to their own builds and money by ID, not by the order they join in:
- over Steam: the player's Steam ID, taken from the connection (an ID a player states is ignored);
- over direct IP (`--coop-host` / `--coop-join`): a random 128-bit ID made on first launch, kept in `[identity] player_id` and sent when joining. Delete that line to become a new player.

A player who takes over a slot keeps the slot's old IDs and adds their own (written at the next save), so the next continue finds them by either.

**Continuing a co-op save.** The host decides when CONTINUE is pressed, for everyone in the lobby then:
- **A known player** gets their own builds and money back, whatever order they join in.
- **A player whose ID is not in the save** (`unknown_players`): `take_over` (default) gives them the builds and money of a saved player who is not here (the lowest slot first) and tells everyone (*Sam took over Player 3's builds*); `fresh` starts them with the normal stage money for the player count.
- **Two players with one ID** (a copied ini): the first in join order keeps the slot; the other counts as unknown.
- **Saved players who are not here** (`absent_builds` and `absent_money`):
  - `absent_builds = host_controls` (default): the **host** can upgrade, move and sell an away player's builds (guests cannot). Upgraded or moved builds stay owned by the away player (the host pays for upgrades as usual) so every unsold build, including upgraded or moved ones, is theirs again when they come back. Selling an away player's build splits the refund equally among the players present (host and present guests). With `absent_builds = locked` (alias `keep`), away players' builds stay on the map locked for everyone. Either way, they keep the *Owned by Player 4 (away)* label so everyone can see whose build it is.
  - `absent_money = wait` (default): their saved money waits in the save unchanged until they come back. With `absent_money = share_with_team` (alias `refund_to_team`), their saved money is shared equally among the players present.
- **Player count changed:** under the default `money_mode = per_player`, nobody else's money is rescaled on a continue or when players join or leave (every player's share is fixed). Under `scaled` or `equal_split`, a mid-planning save's money follows `money_rescale` (`recompute` rescales to the new count; `keep` leaves it as saved), and a stage-start save gives everyone this stage's money for the new count on top of their own carried money.

**Joining after CONTINUE.** A saved player who joins later gets their builds and money back at once. A new ID that joins later takes over an absent slot only provisionally: if the slot's owner arrives before the next battle starts, the owner gets it back (with the money it holds then) and the newcomer moves to another free slot or starts fresh (*Player 4 is back and has their builds again; Sam moved on*). At battle start every provisional takeover becomes final. A player who leaves while planning keeps their slot: their builds stay locked and their money waits for them.

**Saved without a record.** A save with no matching record (made by an older version, or played on without the mod) is still continued: the guest builds are shared by all guests (any guest can change them; shown as *Owned by the guests (shared)*) and the saved guest money is split equally among the guests here.

**Checks.** Each step of a continue (assignment, takeover, absent players, refunds) is checked: no build may appear or vanish and no money may be created. A player whose step fails starts fresh instead, the host is told, and the log says why. The log (`debug_log`) has one `ASSIGN` line per player, `ABSENT` / `RESTORE` / `RECLAIM` / `CONFIRM` lines, and `INVARIANT FAIL` when a check fails.

### Without the mod
When the mod saves, it also writes the team's money into the game's own fields, so removing the mod never creates money:
- a mid-planning save gives the one vanilla guest all guests' money and builds; a solo continue's money is the team's savings without the extra players' stage grants;
- a results-screen (stage-start) save keeps every guest's leftover as the vanilla guest's carried money. `start_save_solo` chooses the host's carried money: `vanilla_2p` (default) its own leftover, so a solo continue loses the guests' leftovers; `fair` the whole team's, so a vanilla 2-player host then starts with more than its own share.

The game limits a player's planning money per stage (measured: $20,406.86 at Miami stage 4). With the mod removed, money above that limit is lost: a solo player or the one vanilla guest holding a big team's money is cut to it. In the same test the host kept its own $12,280.90 and the guest's $37,254.30 became $20,406.86.

### Settings (`[saves]`, the host's count; on the MODS page under CO-OP SAVES)
| Setting | Values (default first) |
|---|---|
| `player_ids` | `on` (match by ID) / `off` (match by join order) |
| `unknown_players` | `take_over` / `fresh` |
| `absent_builds` | `host_controls` (host can upgrade, move and sell) / `locked` (alias `keep`) |
| `absent_money` | `wait` / `share_with_team` (alias `refund_to_team`) |
| `start_save_solo` | `vanilla_2p` / `fair` |

### Limits
- The record stays on the host's PC: Steam Cloud does not sync `mods/`, and a new host continues without it (shared builds, money split).
- After the last stage of a campaign there is no save to continue, so a takeover confirmed in that battle is not written.
- Over direct IP the names are the ones each game sends (often *Player N*); the slots are still matched by ID.

## Mod loader
At startup, after its own hooks, `winhttp.dll` loads:

1. `mods/*.dll`, then
2. `scripts/*.asi`,

each folder in name order (subfolders are not searched). For each file it calls `InitializeASI()` if the file exports it (the Ultimate ASI Loader convention; not for a file that another loader already loaded into the game), then `zar_mod_info()` if exported (settings on the Mods page, below). Every load and every failure is written to `mods/logs/mod-loader.log`. A file that fails to load (missing dependency, not a 64-bit DLL, ...) is skipped and shown as failed on the Mods page; the game and More Players carry on. The loader runs on every game build: each mod checks the build itself. To switch a mod off, move it out of the folder or rename it (for example to `name.dll.off`).

When it runs: the game imports `winhttp.dll`, so Windows loads it before the game starts. Nothing may load another DLL at that moment, so the mod sends the game's entry point through itself first: on the game's main thread, before any of the game's own code, it installs its hooks and then loads the files above, the same moment Ultimate ASI Loader uses. With `early_start = false` in `[advanced]` (or when something loads `winhttp.dll` later on its own), it starts on a thread of its own instead, while the game is already starting: a plugin's `InitializeASI` then runs a little after the game's first frames, so a plugin that must patch the game before it starts may miss that moment.

Mods run native code in the game with your rights. Only install mods you trust.

### Putting a mod's settings on the Mods page
A mod DLL (or `.asi`) can export one function. Version 1, kept small on purpose:

```c
#include <stdint.h>
#define ZAR_MOD_ABI 1
enum { ZAR_SETTING_TOGGLE = 0, ZAR_SETTING_CHOICE = 1, ZAR_SETTING_NUMBER = 2 };

typedef struct {
    const char *section;        /* ini section, e.g. "main" */
    const char *key;            /* ini key */
    const char *label;          /* row label on the Mods page */
    uint32_t kind;              /* ZAR_SETTING_* */
    const char *choices;        /* CHOICE: "value=LABEL|value=LABEL" (a bare value shows in capitals) */
    const char *default_value;  /* used while the ini has no value */
    double min, max, step;      /* NUMBER */
    uint32_t decimals;          /* NUMBER: digits after the point written to the ini */
} ZarSetting;                   /*   (raised to what step, min and max need; at most 6) */

typedef struct {
    uint32_t abi;               /* ZAR_MOD_ABI */
    const char *name;           /* shown on the Mods page */
    const char *version;
    const char *description;    /* one short line, may be NULL */
    const ZarSetting *settings; /* may be NULL when setting_count is 0 */
    uint32_t setting_count;     /* at most 64; the page shows up to 10 rows */
    void (*settings_changed)(const char *ini_path); /* may be NULL */
} ZarModInfo;

__declspec(dllexport) const ZarModInfo *zar_mod_info(void);
```

- The loader calls `zar_mod_info` once, right after loading, and copies everything (strings only need to live until it returns).
- The page keeps the values in `mods/configs/<file name without extension>.ini` (`mods/my-mod.dll` → `mods/configs/my-mod.ini`), writing one `key = value` at a time; your mod reads that file.
- After each change the page calls `settings_changed` with the ini's full path, on the game's main thread.
- Toggles are written as `true` / `false`; choices as their `value`; numbers with `decimals` digits (more when `step`, `min` or `max` need them, so every step shows), stepped by `step` and kept within `min`..`max`.
- A row is skipped (and logged) when its section or key is empty or holds `[`, `]`, `=`, `#` or a line break, when a choice value holds `#`, `[`, `]` or a line break (it would not read back), or when its step is too small for 6 decimals.
- If the ini exists but can't be read (for example it is not UTF-8, or another program has it locked), the page shows the error, greys the rows out and saves nothing until it reads again. Saves go to a temporary file that then replaces the ini, so a failed save never leaves half a file.

## Configuration (`mods/configs/zar-more-players.ini`)
Created on first launch with comments for every setting. The main ones:

```ini
[coop]
max_players = 4
ownership_mode = per_player     # or shared

[colors]
mine = auto                     # or blue, orange, green, purple, gold, cyan, pink, coral, red, lime, white, brown
p1 = 70 170 255                 # each slot's default colour (R G B), p1..p8

[economy]
money_mode = per_player         # or scaled, equal_split, fixed_per_player
coop_bonus_percent = 50         # 0-100, used when money_mode = per_player (0 = 50%, 50 = 75%, 100 = 100%)
extra_player_bonus = 0.50       # used when money_mode = scaled
fixed_per_player_share = 0.50   # used when money_mode = fixed_per_player
money_multiplier = 1.00         # final per-player share is always capped at 1.0 (100% of a solo grant)
money_rescale = recompute       # or keep (ignored when money_mode = per_player)
carry_share = vanilla_half      # or one_over_n, keep_all (see below)

[saves]
player_ids = on                 # or off
unknown_players = take_over     # or fresh
absent_builds = host_controls   # or locked (alias: keep)
absent_money = wait             # or share_with_team (alias: refund_to_team)
start_save_solo = vanilla_2p    # or fair

[debug]
debug_log = true

[advanced]
early_start = true              # start before the game's own code (see Mod loader)
away_reprice_credit = false     # opt-in: move away units' reprice share off the host during zone rebuild / plot pick / guest batches (default false so Ctrl+Z / touch-guard undo cannot duplicate or destroy money; host keeps away reprice share as in v0.1.4)
```

`carry_share`: when the host starts a co-op stage with savings carried from solo play, the team gets those savings once. The host keeps a share and the guests split the rest equally:
- `vanilla_half`: the host keeps half, the guests split the other half (with 2 players this is vanilla);
- `one_over_n`: everyone gets 1/N;
- `keep_all`: the host keeps all of it, the guests get none.

The split is made for the players in the session when the stage starts; a player who joins that stage later gets what each guest got then. Money carried from a co-op stage is not changed by this setting: vanilla handles it.

In `scaled` / `equal_split` modes, money is rescaled for a player who joins or leaves (`money_rescale = recompute`) only while planning (in the default `per_player` mode nobody else's money is rescaled). After a won stage its money is final: the results screen's unspent money carries into the next stage, whose money is worked out for the players there. Every mode's final per-player share is capped at 1.0 (100% of a solo grant) so the game's per-frame planning money cap does not silently trim money above the solo grant total.

## Building From Source
Requires Rust (`x86_64-pc-windows-msvc`) and MSVC Build Tools:

```powershell
cargo test --lib
cargo build --release
```

Output DLL: `target/release/winhttp.dll`.

## License
MIT
