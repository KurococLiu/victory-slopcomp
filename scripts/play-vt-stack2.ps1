# Launch with the active vt-base settings captured on 2026-11-27.
# Game files and all generated data must remain outside this repository.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidateSet('series-x', 'series-s')][string]$Console = 'series-x',
    [ValidateSet('release', 'diag')][string]$Build = 'release',
    [hashtable]$More = @{},
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
$settings = @{
    VICTORY_DISCORD = '0'
    VICTORY_TEXTURE_NO_WAIT = '1'
    VICTORY_RELAY = '2'
    VICTORY_WIDE_BACK = '1'
    VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'
    VICTORY_INDIRECT_WINDOW = '1'
    VICTORY_RELAY_COPY = '1'
    VICTORY_CARD_STEPS = '2'
    VICTORY_TITLE_PRIORITIES = '0'
    VICTORY_SHOW_AFTER = '1'
    VICTORY_AMBIENT = '0.8'
    VICTORY_D3D12_DRED = '0'
    VICTORY_WAVE_WIDE_ONLY = '6f225b641c5b0708,5dc3b25986622949,369cbe906ea72764,2cc4c197ee29e291'
    VICTORY_THIN_THREADS = '12'
    VICTORY_UNDER_THREADS = '8'
    VICTORY_LAND_THREADS = '8'
    VICTORY_MAP_THREADS = '1'
    VICTORY_PIPELINE_WORKERS = '12'
    VICTORY_CARD_RESERVE_BUDGETS = '1'
    VICTORY_CARD_BUFFERS_MIN_KB = '64'
    VICTORY_CARD_BUFFERS_MB = '1536'
    VICTORY_CARD_WINDOWS_MB = '1024'
    VICTORY_THIN = '1'
    VICTORY_JOIN_PARTS = '8'
    VICTORY_UPLOAD_AHEAD = '1'
    VICTORY_INDIRECT_BATCH = '2'
    VICTORY_SAMPLERS_MADE = '1'
    VICTORY_VIEW_CACHE = '1'
    VICTORY_LISTED_KEEP = '1'
    VICTORY_READ_BACK_POOL = '1'
    VICTORY_CARD_TOUCHED = '1'
    VICTORY_SKIP_PIPELINES = ''
    VICTORY_PAGE_FETCH = '1'
    VICTORY_WC_NO_BACK = '1'
    VICTORY_SPANS_ONCE = '1'
    VICTORY_FRESH_OPEN = '1'
    VICTORY_DOES_ROOM = '1'
    VICTORY_PORT_GUARD = '1'
    VICTORY_BATCH_KEPT = '1'
    VICTORY_PORT_JOURNAL = '1'
    VICTORY_SLOT_LASTING = '1'
    VICTORY_BURY_ASIDE = '1'
    VICTORY_SAMPLERS_PINNED = '1'
    VICTORY_FRAME_INTERVAL_MS = '16.667'
    VICTORY_MAP_ASIDE = '1'
}
foreach ($key in $More.Keys) {
    if ($key -notmatch '^VICTORY_[A-Z0-9_]+$') { throw "Invalid setting: $key" }
    $settings[$key] = [string]$More[$key]
}
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$victory = Join-Path $root "target\$Build\victory.exe"
if ($DryRun) {
    $settings.GetEnumerator() | Sort-Object Name | ForEach-Object { "{0}={1}" -f $_.Key, $_.Value }
    Write-Output "Command: $victory run $Exe --console $Console --execute"
    return
}
if (-not (Test-Path -LiteralPath $victory -PathType Leaf)) { throw "Build first: cargo build --release --locked -p victory (or use -Build diag). Missing $victory" }
$Exe = (Resolve-Path -LiteralPath $Exe).Path
if ($Exe.StartsWith($root + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Keep game files outside the repository.'
}
# Preserve local path configuration, but discard unrelated inherited tuning.
$paths = 'VICTORY_CONFIG', 'VICTORY_GAME_DIR', 'VICTORY_CACHE_DIR', 'VICTORY_DATA_DIR'
$saved = @{}
Get-ChildItem Env:VICTORY_* | ForEach-Object { $saved[$_.Name] = $_.Value }
Push-Location $root
try {
    Get-ChildItem Env:VICTORY_* | Where-Object Name -NotIn $paths | Remove-Item
    foreach ($key in $settings.Keys) { Set-Item -LiteralPath "Env:$key" -Value $settings[$key] }
    & $victory run $Exe --console $Console --execute
    $runExitCode = $LASTEXITCODE
} finally {
    Get-ChildItem Env:VICTORY_* | Remove-Item
    foreach ($key in $saved.Keys) { Set-Item -LiteralPath "Env:$key" -Value $saved[$key] }
    Pop-Location
}
exit $runExitCode
