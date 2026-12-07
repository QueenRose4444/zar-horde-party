# Zombies Aren't Real: Horde Party

*(Called "More Players" up to v0.1.9.)*

Play **Zombies Aren't Real** co-op with **up to 8 players** instead of 2.

Money stays fair however many of you play, every player keeps their own builds in a co-op save, and friends join through the normal Steam invite. No special launcher.

## What you get

- **3 to 8 player co-op** (4 by default). Host and join the normal way: Steam invite, or `--coop-host` / `--coop-join` over a direct connection.
- **Fair co-op money.** Every player gets the same share of the stage money, so someone joining or leaving never changes what the others have.
- **Co-op saves for everyone.** Each player's builds and money are saved separately. Continue with the same, fewer, more or different players.
- **Your own colour and name** on every cursor, ping and build, so you can see who is doing what.
- **Separate battle abilities** for every player, with their own recharge times.
- **A MODS page** in the game's Settings. Change everything in game; no file editing needed.
- **Other mods work too.** The mod also loads other mods, so one `winhttp.dll` mod does not block another.
- **Nothing in the game is overwritten.** Delete one file to get the normal game back.

## Install

**Easy way**

1. Download the zip from [Releases](https://github.com/QueenRose4444/zar-horde-party/releases) and unzip it.
2. Double-click `install.bat`.

`install.bat` finds the game through Steam, copies `winhttp.dll` into the game folder and checks that the copy is exact. If another mod's `winhttp.dll` is already there, it keeps it as `winhttp.dll.before-more-players`. If it cannot find the game, it asks you to paste the game folder.

Windows may warn about a downloaded `.bat` file. Click **More info**, then **Run anyway**. The file is plain text: you can open it in Notepad and read it first.

**Manual way**

Copy `winhttp.dll` into the game folder, beside `zombies-arent-real.exe`. In Steam: right-click the game, then **Manage > Browse local files**.

**Everyone in a game with 3 or more players needs the mod, and the same version.**

## Update

Close the game, then run the new `install.bat` (or copy the new `winhttp.dll` over the old one). Your settings are kept.

## Uninstall

Run `uninstall.bat`. It removes the mod and puts back the `winhttp.dll` it saved at install time, if there was one. Or just delete `winhttp.dll` from the game folder. Your settings in the `mods` folder are kept, and the game never reads that folder.

## Playing

1. Start the game from Steam as usual.
2. Host a co-op game and invite friends the normal way.
3. Open **Settings > MODS** (under GAME FILES) to set the maximum number of players, the money rules, your colour and more. Changes apply at once. As a guest you see the host's settings; the host's settings decide.

A friend who does not have the mod can still join: you all play a normal 2-player game.

More: [Settings and the ini file](docs/settings.md), [Players, names and colours](docs/players-and-colours.md).

## Money, explained simply

Each player gets a share of what a solo player would get on a stage. The **Co-op bonus** setting picks the share:

| Co-op bonus | Money for each player |
|---|---|
| 0% | 50% of the solo money (the same as the normal 2-player game) |
| **50% (default)** | **75% of the solo money** |
| 100% | 100% of the solo money |

- The share is the same for 2, 3 or 8 players. A player joining never lowers anyone else's money. They just get their own share.
- Selling a build refunds its builder, even if someone else sells it (when builds are shared).
- Other money modes exist for people who want a different feel. See [Settings](docs/settings.md).

## Co-op saves in short

- **Continue with the same, fewer or more players.** Everyone gets their own builds and money back, in any join order.
- **Players who are not there** keep their builds and money waiting. By default the host can upgrade, move or sell an away player's builds, and the money waits until they come back.
- **A new player** can take over the place of a saved player who is not there. If the real owner shows up before the next battle, they get it back.
- **The host's settings decide** how all of this works.
- The save record lives on the host's PC, beside the game's own save.

Everything is explained in [Co-op saves](docs/co-op-saves.md), including what happens if you remove the mod in the middle of a campaign.

## FAQ and troubleshooting

**The game updated and the mod says it is off.**
The mod only runs on the game build it was made for. After a game update it switches itself off and the game runs normally. Wait for a mod update.

**A friend cannot join, or the game goes out of sync.**
Check that everyone in a 3+ player game has the mod, and the same version of it.

**Where are the settings and logs?**
In the `mods` folder beside the game exe. Settings: `mods/configs/zar-more-players.ini`. Logs: `mods/logs/`. See [Settings](docs/settings.md).

**Can I use other mods?**
Yes. Put them in the `mods` folder (`.dll`) or `scripts` folder (`.asi`). See the [mod loader](docs/mod-loader.md). Only install mods you trust: they run with your rights.

**Can I remove the mod in the middle of a campaign?**
Yes. The game can continue the save. The details, and one money limit to know about, are in [Co-op saves: without the mod](docs/co-op-saves.md#without-the-mod).

**Can I make a game with more than 8 players?**
No. The most is 8.

**What about skill points (SP)?**
They have their own co-op bonus, `sp_coop_bonus_percent` (default 25): each player gets about 62.5% of what a solo player would (rounded), and never less than the normal 2-player half. Set it to 0 for the normal 2-player split (half each). See [Settings](docs/settings.md).

**Does it work on the game's beta branch?**
No. The beta is a different game build, so the mod switches itself off there and the game runs normally. Stay on the normal branch to play with the mod.

## Compatibility

Made for the game build **v0.45.1-5-ge8c1348dd**. Windows.

## More detail

- [Settings and the ini file](docs/settings.md): the MODS page and every setting.
- [Co-op saves](docs/co-op-saves.md): how saves, away players and new players work.
- [Players, names and colours](docs/players-and-colours.md): what is shown for each player.
- [Mod loader](docs/mod-loader.md): for modders, with the C header to put settings on the MODS page.
- [How it works](docs/how-it-works.md): host relay, lockstep, money maths and network messages.

## Building from source

You need Rust (`x86_64-pc-windows-msvc`) and the MSVC Build Tools.

```powershell
cargo test --lib
cargo build --release
```

The DLL is `target/release/winhttp.dll`.

## License

MIT
