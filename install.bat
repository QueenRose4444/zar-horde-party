<# : batch part (this file is a batch file and a PowerShell script in one)
@echo off
setlocal
set "ZAR_DIR=%~dp0"
set "ZAR_MODE=%~1"
powershell -NoProfile -ExecutionPolicy Bypass -Command "iex (Get-Content -LiteralPath '%~f0' -Raw)"
set "ZAR_RC=%ERRORLEVEL%"
if not defined ZAR_NOPAUSE pause
exit /b %ZAR_RC%
#>

# More Players installer for Zombies Aren't Real.
#   install.bat              install or update the mod
#   install.bat uninstall    remove it (your settings in mods\ are kept)
# Set ZAR_GAME_DIR to the game folder to skip the search.

$ErrorActionPreference = 'Stop'
$exeName = 'zombies-arent-real.exe'
$folderName = 'Zombies-Arent-Real'
$mode = "$env:ZAR_MODE".Trim().ToLower()

function Say($text, $color = 'Gray') { Write-Host $text -ForegroundColor $color }
function Fail($text) { Say ''; Say "ERROR: $text" 'Red'; exit 1 }

function Test-OurDll($path) {
    # Our DLL carries its own name as text; another mod's winhttp.dll does not.
    try {
        $bytes = [IO.File]::ReadAllBytes($path)
        $text = [Text.Encoding]::ASCII.GetString($bytes)
        return $text.Contains('zar-more-players')
    } catch { return $false }
}

function Find-Game {
    if ($env:ZAR_GAME_DIR) {
        if (Test-Path -LiteralPath (Join-Path $env:ZAR_GAME_DIR $exeName)) { return $env:ZAR_GAME_DIR }
        Fail "ZAR_GAME_DIR is set to '$env:ZAR_GAME_DIR', but $exeName is not there."
    }
    $libs = New-Object System.Collections.Generic.List[string]
    $steam = $null
    foreach ($key in 'HKCU:\Software\Valve\Steam', 'HKLM:\SOFTWARE\WOW6432Node\Valve\Steam', 'HKLM:\SOFTWARE\Valve\Steam') {
        try {
            $p = Get-ItemProperty -Path $key -ErrorAction Stop
            if ($p.SteamPath) { $steam = $p.SteamPath; break }
            if ($p.InstallPath) { $steam = $p.InstallPath; break }
        } catch { }
    }
    if ($steam) {
        $steam = $steam -replace '/', '\'
        $libs.Add($steam)
        $vdf = Join-Path $steam 'steamapps\libraryfolders.vdf'
        if (Test-Path -LiteralPath $vdf) {
            foreach ($m in [regex]::Matches((Get-Content -LiteralPath $vdf -Raw), '"path"\s+"([^"]+)"')) {
                $libs.Add(($m.Groups[1].Value -replace '\\\\', '\'))
            }
        }
    }
    foreach ($lib in ($libs | Select-Object -Unique)) {
        $dir = Join-Path $lib "steamapps\common\$folderName"
        if (Test-Path -LiteralPath (Join-Path $dir $exeName)) { return $dir }
    }
    # The installer may also have been unzipped straight into the game folder.
    if (Test-Path -LiteralPath (Join-Path $env:ZAR_DIR $exeName)) { return $env:ZAR_DIR.TrimEnd('\') }
    Say "Couldn't find the game automatically." 'Yellow'
    Say "In Steam: right-click Zombies Aren't Real > Manage > Browse local files, then copy that folder's path."
    $typed = (Read-Host 'Paste the game folder here').Trim('" ')
    if ($typed -and (Test-Path -LiteralPath (Join-Path $typed $exeName))) { return $typed }
    Fail "$exeName is not in '$typed'."
}

Say "Zombies Aren't Real - More Players mod" 'Cyan'
$game = Find-Game
Say "Game folder: $game"
if ($env:ZAR_FIND_ONLY) { exit 0 }  # for testing the search only
$target = Join-Path $game 'winhttp.dll'

while (Get-Process -Name 'zombies-arent-real' -ErrorAction SilentlyContinue) {
    Say 'The game is running. Close it, then press Enter (or Ctrl+C to stop).' 'Yellow'
    [void](Read-Host)
}

if ($mode -eq 'uninstall') {
    if (-not (Test-Path -LiteralPath $target)) { Say 'The mod is not installed here. Nothing to do.' 'Green'; exit 0 }
    if (-not (Test-OurDll $target)) { Fail "The winhttp.dll in the game folder is not this mod's, so it was left alone." }
    Remove-Item -LiteralPath $target
    $bak = Join-Path $game 'winhttp.dll.before-more-players'
    if (Test-Path -LiteralPath $bak) {
        Rename-Item -LiteralPath $bak -NewName 'winhttp.dll'
        Say 'Put back the winhttp.dll that was there before the mod.'
    }
    Say 'Uninstalled. The game is back to normal. Your mod settings are still in the mods\ folder.' 'Green'
    exit 0
}

$source = Join-Path $env:ZAR_DIR 'winhttp.dll'
if (-not (Test-Path -LiteralPath $source)) { Fail "winhttp.dll is not next to install.bat. Unzip the whole download first, then run install.bat from that folder." }
if (-not (Test-OurDll $source)) { Fail "The winhttp.dll next to install.bat is not the More Players mod." }

if (Test-Path -LiteralPath $target) {
    if (Test-OurDll $target) {
        Say 'Updating the existing More Players mod.'
    } else {
        $bak = Join-Path $game 'winhttp.dll.before-more-players'
        Copy-Item -LiteralPath $target -Destination $bak -Force
        Say "Another mod's winhttp.dll was in the game folder. It was saved as winhttp.dll.before-more-players." 'Yellow'
        Say "Tip: More Players can load other mods. Put their .dll in the game's mods\ folder (see the README)." 'Yellow'
    }
}

Copy-Item -LiteralPath $source -Destination $target -Force
$a = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
$b = (Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash
if ($a -ne $b) { Fail 'The copy does not match the download. Try again, or copy winhttp.dll by hand.' }

Say ''
Say 'Installed! Start the game from Steam as usual.' 'Green'
Say 'Everyone in a 3+ player game needs the mod. Settings: Settings > MODS in the game.'
exit 0
