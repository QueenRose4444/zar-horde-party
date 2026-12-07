# How it works

This page explains what the mod does under the hood. You do not need it to play.

[Back to the README](../README.md)

## The mod is one DLL

The mod is a drop-in, native `winhttp.dll`. The game loads it at startup, because the game imports `winhttp.dll`. It leaves `zombies-arent-real.exe`, `steam_api64.dll` and `config.ini` untouched. Delete `winhttp.dll` and you have the normal game again. The same DLL is also the [mod loader](mod-loader.md).

**Build check.** The mod only patches the game build it was made for (**v0.45.1-5-ge8c1348dd**). After a game update it switches itself off, and the game runs normally, until the mod is updated. See `allow_unknown_build` in [Settings](settings.md#advanced).

## Joining: the normal way

Players join with the game's normal Steam Invite / Join Friend flow, or with `--coop-host` / `--coop-join` over direct TCP. No special launcher or other networking is used.

If a full lobby is joined, the player is told *Lobby is full*, and goes back to the menu. Mid-session guest disconnects do not kick the remaining players. Players who join in the middle of a battle wait for the next stage or retry without stalling lockstep.

## Host relay (star topology)

Guests connect to the host as usual. The host relays everything the others need to every player:

- lockstep battle commands,
- seals,
- state hashes,
- loadouts,
- pings,
- stage, rule and plan updates.

Planning cursors are batched. The host sends each guest the other guests' cursors in one message, at most about 15 times a second, and only when one moved.

## Lockstep battles and per-player loadouts

Battles run in lockstep: every player's game runs the same battle from the same commands, and compares state hashes to catch a desync. The mod extends the game's per-player battle stock (`PlayerStock[0..N-1]`) so all players keep independent battle abilities, SP and recharge timers, and runs them deterministically.

Everything about names and colours is for show only and is not part of the simulation, its commands or its state hash. See [Players, names and colours](players-and-colours.md).

## Money

The game gives a solo player a stage grant. In co-op, the mod decides what share of that grant each player gets. The default is `money_mode = per_player`:

```
share = 50% * (1 + coop_bonus_percent / 100)
```

| `coop_bonus_percent` | Share for each player |
|---|---|
| 0 | 50% (exactly the normal 2-player share) |
| 50 (default) | 75% |
| 100 | 100% (the full solo stage grant) |

Because the share is the same at any player count, a player joining or leaving never changes anyone else's money. A joiner simply receives their own share.

The other modes are `scaled`, `equal_split` (`100% / N`) and `fixed_per_player`, plus the `extra_player_bonus`, `fixed_per_player_share` and `money_multiplier` settings. All of them are described in [Settings](settings.md#economy).

### The 100% cap

Every mode's final per-player share (after `money_multiplier`) is capped at **100%** (`1.0`) of a solo stage grant. The reason: the game clamps each player's planning money every frame to the sum of the solo stage grants so far, so any share above 1.0 would be cut by the game.

### Planning money

- Players who joined in the menu no longer get the game's one-time "over budget" hint at the start of planning. The money is rescaled once the stage's cash exists.
- With `ownership_mode = shared`, selling another player's build in the same change as a partner's owed build still refunds its builder.
- In `scaled` and `equal_split` modes, money is rescaled for a player who joins or leaves only while planning (see `money_rescale` in [Settings](settings.md#economy)). After a won stage its money is final.

### Builds that change the value of other builds

A build's price depends on what is around it: a garrison outside a safe zone costs 20% more, for example. When one player's edit changes the value of someone else's builds, the game charges or credits that build's owner, and the mod does the same with 3 or more players. With shared ownership the guest who made the edit pays. For away players (`absent_builds = locked`) the change goes to their saved money, waiting for when they come back.

With `absent_builds = host_controls`, a value change to an away player's builds goes to the host by default. `away_reprice_credit` (see [Settings](settings.md#advanced)) is an opt-in that moves it to the away player instead.

## Network messages

The mod adds three messages. A version of the mod that does not know them ignores them.

| Message | What it carries |
|---|---|
| `PLAYER_COLORS` | The host's list of the colour each player shows as. |
| `CURSORS` | The host's batch of the other guests' planning cursors, for each guest. |
| `OWNER_MAP` | Who built each build: the host sends guests a hash of the build line and a player id. It lists the host's own builds too, because the game writes a stage's new builds as `p ...` lines for everyone, the host's included. |

Host settings are also sent to every guest when they change, so the host's settings count for the whole session.

## Co-op saves

The save record, the player IDs and the checks are in [Co-op saves](co-op-saves.md).
