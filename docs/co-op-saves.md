# Co-op saves

[Back to the README](../README.md)

The game itself saves a co-op campaign for two players: the host, and one partner whose builds and money are kept as one block. With three or more players that block mixed every guest together. So the host's mod also writes a record of who is who.

## Where it is saved

`mods/saves/progress/<campaign>.coop.ini`, beside the game's own `steam_cloud/progress/<campaign>.progress`. Only the host writes or reads it.

It lists each player's slot: their IDs, name, colour, money (`cash`, and `carry` for money carried from the last won stage) and their builds. It also holds a fingerprint of the game's save, so a record that no longer matches it (the save was played on without the mod, or replaced) is not used.

The game's own campaign save (`steam_cloud/progress/*.progress`) is still written by the game, in its own format. When the host saves a co-op game, the mod fills in the team's money there, so a game without the mod can still continue it (see [Without the mod](#without-the-mod)).

## Player IDs

Players are matched to their own builds and money by ID, not by the order they join in:

- over Steam: the player's Steam ID, taken from the connection (an ID a player states is ignored);
- over direct IP (`--coop-host` / `--coop-join`): a random 128-bit ID made on first launch, kept in `[identity] player_id` and sent when joining. Delete that line to become a new player.

A player who takes over a slot keeps the slot's old IDs and adds their own (written at the next save), so the next continue finds them by either.

## Continuing a co-op save

The host decides when CONTINUE is pressed, for everyone in the lobby then:

- **A known player** gets their own builds and money back, whatever order they join in.
- **A player whose ID is not in the save** (`unknown_players`): `take_over` (default) gives them the builds and money of a saved player who is not here (the lowest slot first) and tells everyone (*Sam took over Player 3's builds*). `fresh` starts them with the normal stage money for the player count.
- **Two players with one ID** (a copied ini): the first in join order keeps the slot. The other counts as unknown.
- **Saved players who are not here** (`absent_builds` and `absent_money`):
  - `absent_builds = host_controls` (default): the **host** can upgrade, move and sell an away player's builds (guests cannot). Upgraded or moved builds stay owned by the away player (the host pays for upgrades as usual), so every unsold build, including upgraded or moved ones, is theirs again when they come back. Selling an away player's build splits the refund equally among the players present (host and present guests).
  - With `absent_builds = locked` (alias `keep`), away players' builds stay on the map, locked for everyone.
  - Either way, they keep the *Owned by Player 4 (away)* label so everyone can see whose build it is.
  - `absent_money = wait` (default): their saved money waits in the save unchanged until they come back.
  - With `absent_money = share_with_team` (alias `refund_to_team`), their saved money is shared equally among the players present.
- **Player count changed:** under the default `money_mode = per_player`, nobody else's money is rescaled on a continue or when players join or leave (every player's share is fixed). Under `scaled` or `equal_split`, a mid-planning save's money follows `money_rescale` (`recompute` rescales to the new count; `keep` leaves it as saved), and a stage-start save gives everyone this stage's money for the new count on top of their own carried money.

## Joining after CONTINUE

- A saved player who joins later gets their builds and money back at once.
- A new ID that joins later takes over an absent slot only provisionally. If the slot's owner arrives before the next battle starts, the owner gets it back (with the money it holds then) and the newcomer moves to another free slot or starts fresh (*Player 4 is back and has their builds again; Sam moved on*). At battle start every provisional takeover becomes final.
- A player who leaves while planning keeps their slot: their builds stay locked and their money waits for them.

## Saved without a record

A save with no matching record (made by an older version, or played on without the mod) is still continued. The guest builds are shared by all guests (any guest can change them; shown as *Owned by the guests (shared)*), and the saved guest money is split equally among the guests here.

## Checks

Each step of a continue (assignment, takeover, absent players, refunds) is checked: no build may appear or vanish, and no money may be created. A player whose step fails starts fresh instead, the host is told, and the log says why. Each player's saved money is also checked on load: if one player's money is not a sane number, only that player starts fresh and their builds go to the team. Everyone else loads as normal.

The log (`debug_log`) has one `ASSIGN` line per player, `ABSENT` / `RESTORE` / `RECLAIM` / `CONFIRM` lines, and `INVARIANT FAIL` when a check fails.

## Without the mod

When the mod saves, it also writes the team's money into the game's own fields, so removing the mod never creates money:

- a mid-planning save gives the one vanilla guest all guests' money and builds; a solo continue's money is the team's savings without the extra players' stage grants;
- a results-screen (stage-start) save keeps every guest's leftover as the vanilla guest's carried money. `start_save_solo` chooses the host's carried money: `vanilla_2p` (default) its own leftover, so a solo continue loses the guests' leftovers; `fair` the whole team's, so a normal 2-player host then starts with more than its own share.

The game limits a player's planning money per stage (measured: $20,406.86 at Miami stage 4). With the mod removed, money above that limit is lost: a solo player or the one vanilla guest holding a big team's money is cut to it. In the same test the host kept its own $12,280.90 and the guest's $37,254.30 became $20,406.86.

So a save made in a 3+ player game continues solo or as a normal 2-player game: all guest builds go to the one vanilla guest, and the game's own money limits apply.

## Settings

In the `[saves]` section of the ini. These are the host's settings and count for everyone. They are on the MODS page under CO-OP SAVES.

| Setting | Values (default first) |
|---|---|
| `player_ids` | `on` (match by ID) / `off` (match by join order: the first guest gets the first guest's builds, and so on) |
| `unknown_players` | `take_over` / `fresh` |
| `absent_builds` | `host_controls` (host can upgrade, move and sell) / `locked` (alias `keep`) |
| `absent_money` | `wait` / `share_with_team` (alias `refund_to_team`) |
| `start_save_solo` | `vanilla_2p` / `fair` |

## Limits

- The record stays on the host's PC: Steam Cloud does not sync `mods/`, and a new host continues without it (shared builds, money split).
- After the last stage of a campaign there is no save to continue, so a takeover confirmed in that battle is not written.
- Over direct IP the names are the ones each game sends (often *Player N*); the slots are still matched by ID.
