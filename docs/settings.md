# Settings

All settings can be changed in the game, on the **Settings > MODS** page. They are also in an ini file, which you can edit by hand.

[Back to the README](../README.md)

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
  saves/progress/<campaign>.coop.ini co-op save records (see co-op-saves.md)
  <mod>.dll                          other mods to load
scripts/
  <plugin>.asi                       Ultimate ASI Loader style plugins to load
```

The mod leaves `zombies-arent-real.exe`, `steam_api64.dll` and `config.ini` untouched. The game cleans its own `logs/` folder at startup, so nothing of ours goes there. The `mods/` folder can stay or go when you uninstall; the game never reads it.

## The Settings > MODS page

Open **Settings** (main menu or in game) and pick **MODS** under GAME FILES. The page uses the game's own buttons, toggles and colours.

- The row of buttons at the top lists every loaded mod: **MORE PLAYERS** and **CO-OP SAVES** first, then each file from `mods/` and `scripts/`. A file that failed to load is listed with the reason, in red.
- **More Players** shows: max players, who can change builds (ownership), money mode, **Co-op bonus** (`+0%` to `+100%` in steps of 10), bonus per extra player, money each (fixed), money multiplier, what happens when players join or leave, how much of the host's solo savings the host keeps, and **My colour** (shown in that colour).
- Rows that do not apply to the chosen money mode are greyed out. For example, `When players join/leave` is greyed out in `PER PLAYER` mode.
- A note under the rows shows what each player gets (for example *Each player gets 75% of a solo stage's money*). While you are in a stage it also shows a dollar estimate (for example *about $4,917 each this stage*). A second note shows the skill-point share (for example *Skill points each: 63% of solo (vanilla 50%)*, from `sp_coop_bonus_percent`).
- `<` and `>` change a value. The change is written to `mods/configs/zar-more-players.ini` at once and applied:
  - outside co-op it is used by the next session you host;
  - while you host, it applies now and is sent to every guest;
  - as a guest the page shows the **host's** settings, read only (in co-op the host's settings count). **My colour** stays yours to change, and the others see the new colour at once. When another player already has your colour, a yellow line under the rows says which colour you show as instead.
- The notes under the rows end above the `[Esc] back  [Tab] next tab` keys line, wherever the game puts that line for the window's size and the monitor's scaling (the game draws its UI about 1.3x bigger on a 150% monitor). When the notes would not fit, the least needed note (where the ini is saved) is left out first. A long file path in a note breaks between folders.
- Only the changed line of the ini is rewritten: comments and other settings stay as they are.
- Settings that are not on the page are still in the ini: `sp_coop_bonus_percent`, each slot's default colour (`p1`..`p8`), the network timeouts, `debug_log`, `allow_unknown_build` and `away_reprice_credit`.

**Live reload.** Editing the ini while the game runs also works (after about 1 second). In co-op the host sends the new settings to every guest.

## The ini file (`mods/configs/zar-more-players.ini`)

Created on first launch with a comment for every setting. The main ones:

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
sp_coop_bonus_percent = 25      # 0-100, skill points in every money mode (0 = vanilla half, 25 = 62.5%, 100 = 100%)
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
early_start = true              # start before the game's own code (see mod-loader.md)
away_reprice_credit = false     # see below
```

### `[coop]`

| Setting | Values (default first) |
|---|---|
| `max_players` | `4`; any number from 2 to 8 |
| `ownership_mode` | `per_player`: each player owns their own walls, zones and units (like the normal 2-player game). Only the builder can move or sell them, and each player's money is their own. `shared`: guests can also move or sell each other's builds. A sale's refund always goes back to the player who paid for it. |

### `[economy]`

How money works is explained in [How it works](how-it-works.md#money). The settings:

| Setting | Meaning |
|---|---|
| `money_mode` | `per_player` (default): every player gets a fixed share of the solo stage grant, `50% * (1 + coop_bonus_percent / 100)`. `scaled`: the team's total budget is `1.0 + extra_player_bonus * (N - 1)`, split evenly across N players. `equal_split`: strict `100% / N` each (50% each for 2 players, 33.3% for 3, 25% for 4). `fixed_per_player`: every player gets `fixed_per_player_share` of the stage budget. |
| `coop_bonus_percent` | `50`. Used when `money_mode = per_player`. 0 to 100: `0` is 50% each (exactly the normal 2-player share), `50` is 75% each, `100` is 100% each. |
| `sp_coop_bonus_percent` | `25`. The co-op bonus on skill points (SP), in every money mode. Each player gets `50% * (1 + sp_coop_bonus_percent / 100)` of a solo player's SP, rounded half up, and never less than in the normal 2-player game. `0` is exactly the normal 2-player split (half each: the host rounds up, guests round down), `25` is 62.5% each, `50` is 75% each, `100` is a solo player's SP each. For example, a stage worth 10 SP solo gives 6 each at `25` (5 each at `0`). The host's value counts. A guest with an older version of the mod keeps the normal half. Not on the MODS page as a row (the page is full): edit the ini. |
| `extra_player_bonus` | `0.50`. Used when `money_mode = scaled`. `0.50` is +50% stage budget per extra player (2 players: 75% each, 150% total; 3: 66.7% each, 200% total; 4: 62.5% each, 250% total). `0.25` is +25% per extra player (2: 62.5% each, 125% total; 3: 50% each, 150% total; 4: 43.75% each, 175% total). `0.00` is the same as `equal_split` (100% total). |
| `fixed_per_player_share` | `0.50`. Used when `money_mode = fixed_per_player` (`0.50` is half the stage budget, `1.00` is the full budget each). |
| `money_multiplier` | `1.00`. Applied on top of co-op stage money (`1.25` is +25% more). The final per-player share is always capped at 1.0 (100% of a solo grant) so it stays under the game's per-frame planning money cap. |
| `money_rescale` | `recompute` (default): when a player joins or leaves during planning, everyone's stage money is rescaled to the new player count (the team total always matches the formula; someone who already spent can go below zero). `keep`: players keep what they started with, and only the new player gets the new share. Ignored when `money_mode = per_player`. |
| `carry_share` | `vanilla_half` (default), `one_over_n`, `keep_all`. See below. |

**`carry_share`.** When the host starts a co-op stage with savings carried from solo play, the team gets those savings once. The host keeps a share and the guests split the rest equally:

- `vanilla_half`: the host keeps half, the guests split the other half (with 2 players this is the normal game);
- `one_over_n`: everyone gets 1/N;
- `keep_all`: the host keeps all of it, the guests get none.

The split is made for the players in the session when the stage starts. A player who joins that stage later gets what each guest got then. Money carried from a co-op stage is not changed by this setting: the game handles it.

**Rescaling.** In `scaled` and `equal_split` modes, money is rescaled for a player who joins or leaves (`money_rescale = recompute`) only while planning. In the default `per_player` mode nobody else's money is rescaled. After a won stage its money is final: the results screen's unspent money carries into the next stage, whose money is worked out for the players there.

### `[colors]`

| Setting | Meaning |
|---|---|
| `mine` | `auto` (default) is the default colour of your player slot. Or one of `blue`, `orange`, `green`, `purple`, `gold`, `cyan`, `pink`, `coral`, `red`, `lime`, `white`, `brown`. This is your cursor and name label on the other players' screens, and your builds in the Owners view (Shift+V). Also on the MODS page (**My colour**), which a guest can change too. |
| `p1` .. `p8` | Each slot's default colour, as `R G B` (0 to 255), for players who keep `auto`. Defaults: `70 170 255` (blue), `255 140 40` (orange), `80 220 120` (green), `200 110 255` (purple), `255 220 60` (gold), `60 230 230` (cyan), `255 110 180` (pink), `255 95 95` (coral). `p1` is the host, `p2` the first guest, and so on. |

More in [Players, names and colours](players-and-colours.md).

### `[network]`

Not on the MODS page. All times are in milliseconds.

| Setting | Meaning |
|---|---|
| `keepalive_idle_ms` | `5000`. TCP keepalive on direct (IP) co-op connections, so a player whose connection drops without closing (cable pulled, Wi-Fi lost) is treated as having left instead of freezing the battle. A dead connection is noticed after about `keepalive_idle_ms + 10 * keepalive_interval_ms`. `0` turns it off. |
| `keepalive_interval_ms` | `1000`. The keepalive probe interval. |
| `battle_stall_timeout_ms` | `30000`. During a battle, a player everyone is waiting on who has sent nothing for this long is treated as having left, so the others can play on (direct and Steam co-op). `0` turns it off. |
| `battle_load_timeout_ms` | `0`. A player still loading the battle (nothing of it sent yet) is waited for this long before they are treated as having left. `0` waits as long as it takes (a dropped connection still counts). |
| `hello_timeout_ms` | `120000`. Host: a connection that has not finished joining (no Hello from its game) after this long is dropped, so it does not keep a player slot. `0` never drops. |
| `steam_connect_timeout_ms` | `30000`. Steam co-op: how long a new connection may take to set up before it fails (Steam's own default is 10000). Joining over Steam has taken up to 7 seconds. `0` leaves Steam's value. |

### `[saves]`

The host's settings count. On the MODS page these are under CO-OP SAVES. What they do is explained in [Co-op saves](co-op-saves.md#settings).

### `[identity]`

`player_id` is this player's own ID for direct-IP co-op saves, made on first launch. Keep it to keep your builds in co-op saves; delete the line to become a new player. See [Co-op saves](co-op-saves.md#player-ids).

### `[debug]`

`debug_log = true` (default) writes a diagnostic log to `mods/logs/zar-more-players-<pid>.log`. The newest 10 are kept.

### `[advanced]`

| Setting | Meaning |
|---|---|
| `allow_unknown_build` | `false`. The mod only patches game builds it was made for, and after a game update it stays off until it is updated. `true` tries anyway on an unknown build if every code signature still matches (at your own risk). |
| `early_start` | `true`. Start the mod (its hooks, then `mods/*.dll` and `scripts/*.asi`) before the game's own code runs, like Ultimate ASI Loader does. `false` starts it on a thread of its own beside the game (so `.asi` plugins start while the game is already running). See [Mod loader](mod-loader.md#when-it-runs). |
| `away_reprice_credit` | `false`. Opt-in: move an away (parked) player's reprice share off the host's cash and into their parked money when a zone rebuild, plot pick or guest batch reprices away units under `absent_builds = host_controls`. It is off by default because the game's Ctrl+Z undo and its touch-guard undo restore the host's money from the game's own records without reversing a moved away share, which can create or destroy money. When `false`, the host keeps an away reprice share. |

### Older settings files

An ini made by an older version (one with no `coop_bonus_percent` line) that still has the old untouched defaults (`money_mode = scaled`, `extra_player_bonus = 0.50`, `money_multiplier = 1.00`) is switched once to `money_mode = per_player` with `coop_bonus_percent = 50`. If you changed any of those money settings, nothing is touched. A line is written to the log when this happens.
