"""Build an opt-in replacement pack from local VODKA v0.5.5 sources.

See README.md. The diagnostic pair follows saka-at/vicity#74. The extra
sites are other instances of the same getter pattern in the pinned pack.
"""

import argparse
import hashlib
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

REV = "8c65543e1b02bdb7c3c84e28a6f285f5685c7121"
MANIFEST = Path(__file__).with_name("shader-pack.sha256")
# Program hash and number of blocks reading hit fields after CommittedRayT.
PAIR = {"3592426e3e9142d8": 7, "b58eb3ca6ee46427": 7}
EXTRA = {
    "02737aba304c298a": 1,
    "306e8053bb5c7b83": 3,
    "36f04a4ed0ad1d9b": 3,
    "3adb6fc86da11a5b": 1,
    "3d121c93c7f9a057": 1,
    "9ac4b1d124bf5473": 1,
    "a1b20bc47e3c9597": 4,
    "a74a0746279f960d": 2,
    "aeb93e0888250bd3": 2,
    "be59cd593738e557": 3,
    "f22a76fcb967ee59": 3,
}


def guard(source, expected):
    """Keep status and RayT outside the branch. Zero only the hit fields."""
    lines = source.splitlines()
    sites = 0
    # Work backwards so a replacement does not move the earlier sites.
    for i in reversed(range(2, len(lines))):
        if (
            ".CommittedStatus()" not in lines[i - 2]
            or ".CommittedRayT()" not in lines[i - 1]
        ):
            continue
        if not re.search(r"\.Committed(?!Status|RayT)", lines[i]):
            continue
        indent = lines[i][: len(lines[i]) - len(lines[i].lstrip())]
        end = i
        while end < len(lines) and ".Committed" in lines[end]:
            end += 1
        reads = lines[i:end]
        status = lines[i - 2].strip()
        if status.startswith("uint "):
            # The decompiled form reads into temporaries, sets the hit flag
            # and distance, then copies the fields. Preserve that distance
            # and reuse the field defaults from the no-trace arm.
            n = len(reads)
            flag, distance = lines[end : end + 2]
            hit = flag.split()[0]
            if flag.strip() != f"{hit} = {status.split()[1]} == 1u;":
                raise ValueError("Unexpected hit flag")
            stores = lines[end + 2 : end + 2 + n]
            end += 2 + n
            if [s.strip() for s in lines[end : end + 3]] != ["}", "else", "{"]:
                raise ValueError("Missing no-trace arm")
            defaults = lines[end + 5 : end + 5 + n]
            if [s.split()[0] for s in stores] != [s.split()[0] for s in defaults]:
                raise ValueError("Unexpected field order")
            before = [flag.replace("== 1u", "== COMMITTED_TRIANGLE_HIT"), distance]
            reads += stores
        else:
            # The named form sets the flag and distance first. Some outputs
            # are shared by two queries, so explicitly reset them on a miss.
            hit = status.split()[0]
            if not status.endswith("== COMMITTED_TRIANGLE_HIT;"):
                raise ValueError("Unexpected status check")
            before = []
            defaults = [indent + s.split()[0] + " = 0;" for s in reads]
        lines[i:end] = [
            *before,
            indent + f"[branch] if ({hit})",
            indent + "{",
            *("    " + s for s in reads),
            indent + "}",
            indent + "else",
            indent + "{",
            *("    " + s for s in defaults),
            indent + "}",
        ]
        sites += 1
    if sites != expected:
        raise ValueError(f"Expected {expected} hit checks, found {sites}")
    return "\n".join(lines) + "\n"


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def compile_shader(dxc, src, out):
    subprocess.run(
        [
            dxc,
            "-nologo",
            "-T",
            "cs_6_6",
            "-E",
            "main",
            "-HV",
            "2021",
            "-O3",
            "-Qstrip_reflect",
            src,
            "-Fo",
            out,
        ],
        check=True,
    )


def verify_pair_shader(dxc, path):
    """Check the optimized code of the two reported shaders with DXC 1.8."""
    asm = subprocess.check_output([dxc, "-dumpbin", path], text=True)
    # In this DXC listing each group of seven reads must be reached only
    # from the true edge of a triangle test on that same query handle.
    parts = re.split(r"(?m)^; <label>:(\d+)\s*; preds = ", asm)
    blocks = dict(zip(parts[1::2], parts[2::2]))
    checked = 0
    for label, block in blocks.items():
        status = re.search(
            r"(%\d+) = call i32 .*i32 184, i32 (%\d+)\).*RayQuery_CommittedStatus",
            block,
        )
        if not status:
            continue
        cmp = re.search(rf"(%\d+) = icmp eq i32 {status[1]}, 1\b", block)
        if not cmp:
            continue
        edge = re.search(rf"br i1 {cmp[1]}, label %(\d+), label %(\d+)", block)
        if not edge or edge[1] == edge[2]:
            continue
        arm = blocks[edge[1]]
        if arm.splitlines()[0].strip() != "%" + label:
            continue
        reads = re.findall(
            r"i32 \d+, i32 (%\d+).*; RayQuery_Committed(?!RayT|Status)", arm
        )
        if reads == [status[2]] * 7:
            checked += 1
    total = len(re.findall(r"; RayQuery_Committed(?!RayT|Status)", asm))
    if checked != 7 or total != 49:
        raise ValueError(f"Could not verify the compiled hit checks for {path.name}")


def build(args):
    dest = args.destination.resolve()
    if dest.exists():
        raise FileExistsError(dest)
    programs = PAIR | EXTRA if args.all else PAIR
    files = {}
    with tempfile.TemporaryDirectory(dir=dest.parent) as temp:
        work = Path(temp)
        pack = work / "pack"
        pack.mkdir()
        for line in MANIFEST.read_text(encoding="ascii").splitlines():
            sha, name = line.split()
            if not re.fullmatch(
                r"[0-9a-f]{16}\.(compute|mesh|pixel|vertex)\.(dxil|views|interface)",
                name,
            ):
                raise ValueError(f"Unexpected manifest entry {name}")
            shutil.copyfile(args.stock / name, pack / name)
            if digest(pack / name) != sha:
                raise ValueError(f"Stock mismatch for {name}")
            files[name] = sha
        if len(files) != 163:
            raise ValueError("Expected the full VODKA v0.5.5 shader manifest")
        for key, sites in programs.items():
            src = work / f"{key}.compute.hlsl"
            name = f"{key}.compute.dxil"
            # Read the pinned object, independent of the working tree.
            original = subprocess.check_output(
                [
                    "git",
                    "-C",
                    args.vodka,
                    "cat-file",
                    "blob",
                    f"{REV}:shaders/replace/{src.name}",
                ]
            )
            src.write_bytes(original)
            baseline = work / "baseline.dxil"
            compile_shader(args.dxc, src, baseline)
            if digest(baseline) != files[name]:
                raise ValueError(f"DXC could not reproduce stock {name}")
            src.write_bytes(guard(original.decode("utf-8"), sites).encode("utf-8"))
            compile_shader(args.dxc, src, pack / name)
            if key in PAIR:
                verify_pair_shader(args.dxc, pack / name)
            if digest(pack / name) == files[name]:
                raise ValueError(f"No change in {name}")
        pack.rename(dest)
    print(f"Verified {len(files)} files, rebuilt {len(programs)} programs in {dest}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--vodka", type=Path, required=True, help="local VODKA v0.5.5 Git checkout"
    )
    parser.add_argument(
        "--stock", type=Path, required=True, help="installed shader-replace folder"
    )
    parser.add_argument(
        "--destination", type=Path, required=True, help="new output folder"
    )
    parser.add_argument("--dxc", default="dxc.exe")
    parser.add_argument(
        "--all",
        action="store_true",
        help="include eleven other programs with the same pattern",
    )
    build(parser.parse_args())
