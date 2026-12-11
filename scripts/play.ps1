<#
.SYNOPSIS
Starts the game with vodka-rdna on an AMD Radeon card.
.DESCRIPTION
Run it from the folder vodka.exe is in (the extracted release). On the first start it
downloads Microsoft's Direct3D 12 runtime and AMD FidelityFX with get-runtimes.ps1, which
checks each file against a pinned SHA-256. Then it starts the game.
.PARAMETER Game
Your copy of the game: its folder, or game_scarlett_master.exe in it. Asked for once and
remembered in play.txt beside vodka.exe.
.PARAMETER Console
series-x (default) or series-s. Series S needs less card memory.
.PARAMETER Resolution
The output size, such as 1920x1080 or 2560x1440. Default: the game's own (4K on Series X).
.PARAMETER FrameRate
The frame rate cap. Default 60 (the game's own is 30).
.EXAMPLE
.\play.ps1 -Game 'D:\Games\MyGame'
#>
[CmdletBinding()]
param(
    [string]$Game,
    [ValidateSet('series-x', 'series-s')] [string]$Console = 'series-x',
    [string]$Resolution,
    [ValidateRange(20, 240)] [int]$FrameRate = 60
)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$exe = Join-Path $here 'vodka.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "vodka.exe is not beside this script ($here)." }

$note = Join-Path $here 'play.txt'
if (-not $Game -and (Test-Path -LiteralPath $note)) { $Game = (Get-Content -LiteralPath $note -TotalCount 1).Trim() }
if (-not $Game) { $Game = (Read-Host 'The folder of your copy of the game').Trim('"', ' ') }
if (Test-Path -LiteralPath $Game -PathType Container) { $Game = Join-Path $Game 'game_scarlett_master.exe' }
if (-not (Test-Path -LiteralPath $Game -PathType Leaf)) { throw "No game at '$Game'. Give the folder that holds game_scarlett_master.exe." }
Set-Content -LiteralPath $note -Value $Game -Encoding utf8

$need = @()
if (-not (Test-Path -LiteralPath (Join-Path $here 'D3D12\D3D12Core.dll'))) { $need += 'D3D12' }
if (-not (Test-Path -LiteralPath (Join-Path $here 'fsr\amd_fidelityfx_loader_dx12.dll'))) { $need += 'FSR' }
if ($need) {
    Write-Host "Downloading the runtimes ($($need -join ', ')) from their publishers..."
    & (Join-Path $here 'scripts\get-runtimes.ps1') -Destination $here -Components $need
}

if (-not $env:LARP_FSR_PATH) { $env:LARP_FSR_PATH = Join-Path $here 'fsr' }
if ($Resolution) { $env:LARP_RESOLUTION = $Resolution }
if (-not $env:LARP_FRAME_RATE) { $env:LARP_FRAME_RATE = "$FrameRate" }
Write-Host 'Starting. The first start compiles shaders and pipelines: 10 to 25 minutes at the start screen.'
Write-Host 'If the game closes during that first start, run this again: what was compiled is kept.'
& $exe run $Game --execute --console $Console
exit $LASTEXITCODE
