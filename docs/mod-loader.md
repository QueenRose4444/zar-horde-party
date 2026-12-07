# Mod loader

This page is for people who want to use other mods beside More Players, and for modders who want their mod to show settings on the MODS page.

[Back to the README](../README.md)

## What it loads

At startup, after its own hooks, `winhttp.dll` loads:

1. `mods/*.dll`, then
2. `scripts/*.asi`,

each folder in name order (subfolders are not searched).

For each file it calls `InitializeASI()` if the file exports it (the Ultimate ASI Loader convention; not for a file that another loader already loaded into the game). Then it calls `zar_mod_info()` if the file exports it (see [Putting a mod's settings on the Mods page](#putting-a-mods-settings-on-the-mods-page)).

- Every load and every failure is written to `mods/logs/mod-loader.log`.
- A file that fails to load (missing dependency, not a 64-bit DLL, ...) is skipped and shown as failed on the MODS page. The game and More Players carry on.
- The loader runs on every game build: each mod checks the build itself.
- To switch a mod off, move it out of the folder or rename it (for example to `name.dll.off`).

Mods run native code in the game with your rights. Only install mods you trust.

If another mod also ships as `winhttp.dll`, `install.bat` keeps it as `winhttp.dll.before-more-players`. Take its real files (its `.dll` or `.asi`) and put them in `mods/` or `scripts/` instead, if it can be loaded that way.

## When it runs

The game imports `winhttp.dll`, so Windows loads it before the game starts. Nothing may load another DLL at that moment, so the mod sends the game's entry point through itself first. On the game's main thread, before any of the game's own code, it installs its hooks and then loads the files above. This is the same moment Ultimate ASI Loader uses.

With `early_start = false` in `[advanced]` (or when something loads `winhttp.dll` later on its own), it starts on a thread of its own instead, while the game is already starting. A plugin's `InitializeASI` then runs a little after the game's first frames, so a plugin that must patch the game before it starts may miss that moment.

## Putting a mod's settings on the Mods page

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
- The page keeps the values in `mods/configs/<file name without extension>.ini` (`mods/my-mod.dll` becomes `mods/configs/my-mod.ini`), writing one `key = value` at a time. Your mod reads that file.
- After each change the page calls `settings_changed` with the ini's full path, on the game's main thread.
- Toggles are written as `true` / `false`. Choices are written as their `value`. Numbers are written with `decimals` digits (more when `step`, `min` or `max` need them, so every step shows), stepped by `step` and kept within `min`..`max`.
- A row is skipped (and logged) when its section or key is empty or holds `[`, `]`, `=`, `#` or a line break, when a choice value holds `#`, `[`, `]` or a line break (it would not read back), or when its step is too small for 6 decimals.
- If the ini exists but can't be read (for example it is not UTF-8, or another program has it locked), the page shows the error, greys the rows out and saves nothing until it reads again. Saves go to a temporary file that then replaces the ini, so a failed save never leaves half a file.
