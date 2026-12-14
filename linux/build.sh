#!/usr/bin/env bash
# Cross-build the Windows CLI and shader replacements from a Linux checkout.
# Based on XiRIseven's #204 and LarpCity's Linux scripts.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

case ${1:-} in
    ''|--check-deps) ;;
    -h|--help) echo 'Usage: bash linux/build.sh [--check-deps]'; exit 0 ;;
    *) echo 'Usage: bash linux/build.sh [--check-deps]' >&2; exit 2 ;;
esac
[[ $# -le 1 ]] || { echo 'Pass only one build option.' >&2; exit 2; }
target=x86_64-pc-windows-msvc
channel=${RUSTUP_TOOLCHAIN:-$(sed -n 's/^channel = "\([^"]*\)".*/\1/p' rust-toolchain.toml)}
export RUSTUP_AUTO_INSTALL=0 RUSTUP_TOOLCHAIN="$channel"
for tool in rustup cargo cargo-xwin clang-cl llvm-lib lld-link "${DXC:-dxc}"; do
    if ! type -P "$tool" >/dev/null; then
        echo "Missing $tool. See the source build instructions in linux/README.md." >&2
        exit 1
    fi
done
# A compiler on PATH can still fail to load on an older distribution.
export DXC
DXC=$(realpath -- "$(type -P "${DXC:-dxc}")")
if ! "$DXC" --version >/dev/null; then
    echo 'Cannot run DXC. Choose a Linux build compatible with your glibc and set DXC to its executable.' >&2
    exit 1
fi
if ! rustup target list --installed --toolchain "$channel" | grep -Fx "$target" >/dev/null; then
    echo "Install the Rust target with: rustup toolchain install $channel --profile minimal --target $target" >&2
    exit 1
fi
if [[ ${1:-} == --check-deps ]]; then
    echo "Build tools found for Rust $channel ($target)."
    exit 0
fi

export RUSTFLAGS=${RUSTFLAGS:--C target-cpu=x86-64-v3}
if ! cargo xwin build --locked --release --target "$target" -p larp; then
    # The Windows SDK contains intsafe.h in lowercase. Opus includes the same
    # SDK header as Intsafe.h, which works on Windows' case-insensitive file
    # system but fails on the Linux cross-build host. Add the spelling Opus
    # requests to cargo-xwin's local SDK cache, then retry the cached build.
    sdk_cache=${CARGO_HOME:-"$HOME/.cargo"}/.cache/cargo-xwin/xwin/sdk
    fixed=0
    while IFS= read -r -d '' header; do
        alias=${header%/*}/Intsafe.h
        if [[ ! -e $alias ]]; then
            ln -s "${header##*/}" "$alias"
            fixed=1
        fi
    done < <(find "$sdk_cache" -type f -iname intsafe.h -print0 2>/dev/null)
    if (( fixed )); then
        cargo xwin build --locked --release --target "$target" -p larp
    else
        echo 'Cross-build failed and no case-insensitive Windows SDK Intsafe.h header was found to repair.' >&2
        exit 1
    fi
fi
printf 'Built %s/%s/release/vodka.exe and target/shader-replace/\n' "${CARGO_TARGET_DIR:-target}" "$target"
