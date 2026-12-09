import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SEMVER = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?"
    r"(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$"
)
RELEASE_FILES = ("Cargo.toml", "Cargo.lock")


def is_semver(value: str) -> bool:
    return bool(SEMVER.match(value))


def workspace_version(toml: str) -> str:
    sec = re.search(r"^\[workspace\.package\]\n((?:(?!\[).*\n?)*)", toml, re.M)
    match = re.search(r'^version = "([^"]+)"', sec.group(1), re.M) if sec else None
    if not match:
        raise ValueError("no [workspace.package] version in Cargo.toml")
    return match.group(1)


def bump(toml: str, ver: str) -> str:
    workspace_version(toml)
    out = re.sub(
        r'^(\[workspace\.package\]\n(?:(?!\[).*\n)*?version = ")[^"]+(")',
        lambda m: f"{m.group(1)}{ver}{m.group(2)}",
        toml,
        count=1,
        flags=re.M,
    )
    return re.sub(
        r'^([\w-]+ = \{ path = "crates/[^"]+", version = ")[^"]+(")',
        lambda m: f"{m.group(1)}{ver}{m.group(2)}",
        out,
        flags=re.M,
    )


def check_tag(tag: str, workspace_ver: str) -> list[str]:
    expected = f"v{workspace_ver}"
    if tag != expected:
        return [f"tag {tag} does not match workspace version {workspace_ver} (expected {expected})"]
    return []


def run_cmd(cmd: list[str]) -> None:
    subprocess.run(cmd, cwd=ROOT, check=True)


def main(args: list[str]) -> int:
    manifest = ROOT / "Cargo.toml"
    cur = workspace_version(manifest.read_text(encoding="utf-8"))
    if args and args[0] == "--current":
        print(cur)
        return 0
    if args and args[0] == "--check-tag":
        tag = args[1] if len(args) > 1 else ""
        errors = check_tag(tag, cur)
        if not errors:
            return 0
        for error in errors:
            print(error, file=sys.stderr)
        return 1
    ver = args[0] if args else ""
    if not ver or not is_semver(ver):
        print("usage: release-prepare.py <X.Y.Z> | --current | --check-tag <tag>", file=sys.stderr)
        return 1
    if ver == cur:
        print(f"workspace version is already {cur}", file=sys.stderr)
        return 1
    dirty = subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT, text=True)
    if dirty.strip():
        print("working tree is dirty", file=sys.stderr)
        return 1
    manifest.write_text(bump(manifest.read_text(encoding="utf-8"), ver), encoding="utf-8")
    run_cmd(["cargo", "update", "--workspace"])
    run_cmd(["git", "add", *RELEASE_FILES])
    run_cmd(["git", "commit", "-m", f"chore(release): prepare {ver}"])
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
