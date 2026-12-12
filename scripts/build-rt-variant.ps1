#Requires -Version 5.1
<#
.SYNOPSIS
Build a separate RT lighting pack for an opt-in device-hang comparison.
.DESCRIPTION
Reads two pinned Git objects and the verified stock shader pack. The
installed pack and both working trees stay unchanged. The script does
not configure the launcher or update the stock manifest.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$VodkaSource,
    [Parameter(Mandatory)][string]$LarpAmdSource,
    [Parameter(Mandatory)][string]$StockPack,
    [Parameter(Mandatory)][string]$Destination,
    [string]$Dxc = 'dxc.exe',
    [switch]$LimitOnly
)
$ErrorActionPreference = 'Stop'
$vodka = '8c65543e1b02bdb7c3c84e28a6f285f5685c7121' # skuza-oss/vodka v0.5.5
$limits = 'ce81c4a4fc68130995e9aa017e16858e87f5f9aa' # shadow9owo, iceboerg00/larp-amd#873
# The eleven programs selected by alexander-zolkin in larpcity/larp#3813.
# Two contact-shadow queries retain CULL_NON_OPAQUE.
$opaqueQueries = @{
    '17829ac71aab4e8d'=2; '3592426e3e9142d8'=8; '36f04a4ed0ad1d9b'=4
    '41d9434155880e8a'=3; '6d7fe7745ab9c6d8'=7; '9ac4b1d124bf5473'=3
    'a1b20bc47e3c9597'=4; 'afeea48bbb9913ad'=2; 'b58eb3ca6ee46427'=8
    'e8c962358d862e3f'=4; 'f22a76fcb967ee59'=5
}

function Set-OpaqueQueries([string]$Text, [int]$Expected) {
    # TraceRayInline combines the static and runtime flags. Clear
    # FORCE_NON_OPAQUE (2) before setting FORCE_OPAQUE (1) in both.
    $patterns = @(
        '(?m)^([ \t]*(?:static )?RayQuery<)([^>\r\n]+)(>.*)$'
        '(?m)^([ \t]*\w+\.TraceRayInline\([^,]+, )([^,\r\n]+)(, .*)$'
    )
    foreach ($pattern in $patterns) {
        $sites = @([regex]::Matches($Text, $pattern) | Where-Object {
            $_.Groups[2].Value -notmatch 'RAY_FLAG_CULL_NON_OPAQUE'
        })
        if ($sites.Count -ne $Expected) { throw "Expected $Expected eligible queries, found $($sites.Count)." }
        $Text = [regex]::Replace($Text, $pattern, {
            param($m)
            $flags = $m.Groups[2].Value
            if ($flags -match 'RAY_FLAG_CULL_NON_OPAQUE') { return $m.Value }
            $m.Groups[1].Value + '((' + $flags + ') & ~2u) | 1u' + $m.Groups[3].Value
        })
    }
    $Text
}

function Build-Compute([string]$Source, [string]$Target) {
    & $compiler -nologo -T cs_6_6 -E main -HV 2021 -O3 -Qstrip_reflect $Source -Fo $Target
    if ($LASTEXITCODE -ne 0) { throw "DXC failed for $Source" }
}

$dest = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
if (Test-Path -LiteralPath $dest) { throw 'Choose a new output directory.' }
$parent = (Resolve-Path -LiteralPath (Split-Path -Parent $dest)).Path
$compiler = (Get-Command -Name $Dxc -CommandType Application | Select-Object -First 1).Source
$manifest = Join-Path $PSScriptRoot 'shader-pack.sha256'
$files = @{}
foreach ($line in Get-Content -LiteralPath $manifest) {
    if ($line -notmatch '^([0-9a-f]{64})\s+\*?([0-9a-f]{16}\.(?:compute|mesh|vertex|pixel)\.(?:dxil|views|interface))\s*$') {
        throw 'Unexpected stock manifest entry.'
    }
    $files.Add($Matches[2], $Matches[1])
}
$stage = Join-Path $parent ('vodka-rt-' + [guid]::NewGuid().ToString('N'))
$pack = Join-Path $stage 'pack'
$null = New-Item -ItemType Directory -Path $stage
try {
    $null = New-Item -ItemType Directory -Path $pack
    foreach ($name in $files.Keys) {
        $file = Join-Path $pack $name
        Copy-Item -LiteralPath (Join-Path $StockPack $name) -Destination $file
        if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $files[$name]) {
            throw "Stock hash mismatch for $name."
        }
    }

    # Use the exact tracked sources, even when either working tree is dirty.
    $zip = Join-Path $stage 'sources.zip'
    $source = Join-Path $stage 'source'
    $patch = Join-Path $stage 'limits.patch'
    & git -C $VodkaSource archive --format=zip "--output=$zip" $vodka -- shaders/replace
    if ($LASTEXITCODE) { throw "Missing VODKA source commit $vodka." }
    Expand-Archive -LiteralPath $zip -DestinationPath $source
    $changed = @(& git -C $LarpAmdSource diff --name-only "$limits~1" $limits -- shaders/replace)
    if ($LASTEXITCODE -or $changed.Count -ne 20) { throw 'Expected the 20 candidate-limit shaders.' }
    & git -C $LarpAmdSource diff --no-textconv --no-ext-diff "--output=$patch" "$limits~1" $limits -- shaders/replace
    if ($LASTEXITCODE) { throw "Could not read the lighting changes from $limits." }

    $ids = foreach ($path in $changed) {
        if ($path -notmatch '^shaders/replace/([0-9a-f]{16})\.compute\.hlsl$') { throw "Unexpected path $path." }
        $Matches[1]
    }
    if (!$LimitOnly) { $ids = @($ids + $opaqueQueries.Keys | Sort-Object -Unique) }
    $baseline = Join-Path $stage 'baseline.dxil'
    foreach ($id in $ids) {
        $name = "$id.compute.dxil"
        Build-Compute (Join-Path $source "shaders/replace/$id.compute.hlsl") $baseline
        if ((Get-FileHash -LiteralPath $baseline -Algorithm SHA256).Hash -ne $files[$name]) {
            throw "DXC cannot reproduce the pinned stock build of $name. Check the compiler version."
        }
    }

    # Keep git apply independent of any checkout containing the output directory.
    & git -C $source init -q
    if ($LASTEXITCODE) { throw 'Cannot initialize the scratch repository.' }
    & git -C $source apply --ignore-space-change $patch
    if ($LASTEXITCODE) { throw 'Cannot apply the pinned loop limits.' }
    $stops = 0
    foreach ($id in $ids) {
        $file = Join-Path $source "shaders/replace/$id.compute.hlsl"
        $text = [IO.File]::ReadAllText($file)
        $stops += [regex]::Matches($text, '>= 4095u').Count
        if (!$LimitOnly -and $opaqueQueries.ContainsKey($id)) {
            $text = Set-OpaqueQueries $text $opaqueQueries[$id]
            [IO.File]::WriteAllText($file, $text, [Text.UTF8Encoding]::new($false))
        }
        $dxil = Join-Path $pack "$id.compute.dxil"
        Build-Compute $file $dxil
        if ((Get-FileHash -LiteralPath $dxil -Algorithm SHA256).Hash -eq $files["$id.compute.dxil"]) {
            throw "No change in $id."
        }
    }
    if ($stops -ne 90) { throw "Expected 90 loop limits, found $stops." }
    [IO.Directory]::Move($pack, $dest)
    Write-Host "Verified $($files.Count) inputs and rebuilt $($ids.Count) programs in $dest."
} finally {
    $resolved = (Resolve-Path -LiteralPath $stage).Path
    if ($resolved -eq $stage -and (Split-Path -Parent $resolved) -eq $parent -and
        (Split-Path -Leaf $resolved) -match '^vodka-rt-[0-9a-f]{32}$') {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
