# Comparing RT lighting variants on Windows

Use this for a repeatable GPU hang near an indirect RT lighting dispatch. It is a diagnostic experiment. A DRED marker only records how far the GPU got and cannot identify every earlier invalid read. See [Microsoft's DRED guide](https://learn.microsoft.com/en-us/windows/win32/direct3d12/use-dred).

## What changes

The script starts from the stock VODKA v0.5.5 shader pack. It builds local variants from the matching Git objects. No shader source or binary is distributed here.

- **Limit only** applies [shadow9owo's candidate loop limits](https://github.com/iceboerg00/larp-amd/pull/873) in 20 compute programs, at 90 sites. A ray can stop after 4,095 candidates, which may change very long intersections.
- **Full variant** also adapts [alexander-zolkin's opaque-ray experiment](https://github.com/larpcity/larp/pull/3813) to 50 queries in 11 lighting programs. Seven programs overlap the first group, so the full pack changes 24 DXIL files. It preserves the two contact queries that cull non-opaque geometry. Transparent surfaces, glass, vegetation, shadows and indirect light may look different. The upstream change originally targeted NVIDIA. This is an opt-in experiment on Radeon.

The script checks the stock files against `shader-pack.sha256` and recompiles each affected program before making any changes. If its stock output does not match the pinned hash, stop and check the compiler version. The tested compiler was DXC 1.8.2502.11 from Windows SDK 10.0.26100.0.

## Build

Use PowerShell from this repository. Start with a verified stock installation, Git, and a matching x64 `dxc.exe` on PATH or pass its path with `-Dxc`. Use fresh directories outside the installation and the source checkout.

```powershell
$lab = Join-Path $env:LOCALAPPDATA 'vodka-rt-tests'
New-Item -ItemType Directory -Path $lab -Force | Out-Null
git clone --depth 1 --branch v0.5.5 https://github.com/skuza-oss/vodka.git "$lab\vodka"
git init "$lab\larp-amd"
git -C "$lab\larp-amd" fetch --depth 4 https://github.com/iceboerg00/larp-amd.git refs/pull/873/head
$build = @{
    VodkaSource = "$lab\vodka"
    LarpAmdSource = "$lab\larp-amd"
    StockPack = 'D:\vodka-rdna\shader-replace'
}
.\scripts\build-rt-variant.ps1 @build -Destination "$lab\limit" -LimitOnly
.\scripts\build-rt-variant.ps1 @build -Destination "$lab\full"
```

The source commit is `8c65543e1b02bdb7c3c84e28a6f285f5685c7121`. The script uses only commit `ce81c4a4fc68130995e9aa017e16858e87f5f9aa` and its parent from the second repository. If the PR advances, fetch those objects explicitly. Uncommitted edits in either checkout do not affect the build.

## Run and roll back

Use a copy of the same save and start the runtime from PowerShell. Compare the stock pack, then each variant, with identical graphics settings. Keep the runtime executable and driver fixed. Use a separate cache directory per variant or let each run finish rebuilding its own pipelines.

```powershell
$env:LARP_D3D12_DRED = '1'
$env:LARP_SHADER_REPLACE = "$lab\full"
& 'D:\vodka-rdna\play.ps1' -Game 'D:\Games\MyTitle'
```

Check the shader folder and refused-file count in the log. Record the first incomplete command list and any page fault. Compare the same camera movement, particularly around windows and foliage. Save work in other GPU applications before trying to reproduce a driver timeout.

Close this PowerShell session to discard the overrides. The launcher and installed shader pack were never changed.
