#!/usr/bin/env sh
set -eu

case "${1:-}" in
    -h|--help) echo 'Prepare a local release with make release [VERSION=X.Y.Z[-alpha.N|-beta.N|-rc.N]].'; exit 0 ;;
esac
[ "$#" -eq 0 ] || { echo 'Use make release [VERSION=...]' >&2; exit 1; }
[ "$(git branch --show-current)" = main ] || { echo 'Release requires main' >&2; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo 'Release requires a clean checkout' >&2; exit 1; }
git fetch --no-tags origin refs/heads/main
[ "$(git rev-parse HEAD)" = "$(git rev-parse FETCH_HEAD)" ] || { echo 'Synchronize main with origin/main first' >&2; exit 1; }

target=${VERSION:-}
if [ -z "$target" ]; then
    [ -t 0 ] || { echo 'Set VERSION for a non-interactive release' >&2; exit 1; }
    printf 'Release version (X.Y.Z, optionally -alpha.N, -beta.N or -rc.N): '
    read -r target
fi
python3 - "$target" <<'PY'
from datetime import date
from pathlib import Path
import re
import subprocess
import sys

number = r"(0|[1-9][0-9]*)"
semver = re.compile(rf"{number}\.{number}\.{number}(?:-(alpha|beta|rc)\.{number})?")

def order(value):
    match = semver.fullmatch(value)
    if not match:
        raise SystemExit(f"Unsupported release version: {value}")
    major, minor, patch, channel, sequence = match.groups()
    rank = {"alpha": 0, "beta": 1, "rc": 2, None: 3}
    return (int(major), int(minor), int(patch), rank[channel], int(sequence or 0))

def replace_once(text, pattern, replacement):
    result, count = re.subn(pattern, replacement, text, flags=re.MULTILINE)
    if count != 1:
        raise SystemExit("Expected one matching release metadata entry")
    return result

target = sys.argv[1]
manifest, lock, notes = map(Path, ("Cargo.toml", "Cargo.lock", "CHANGELOG.md"))
old = {path: path.read_bytes() for path in (manifest, lock, notes)}
manifest_text = old[manifest].decode()
package = re.search(r"^\[package\]\n(.*?)(?=^\[|\Z)", manifest_text, re.M | re.S)
if not package:
    raise SystemExit("Missing Cargo package metadata")
name = re.search(r'^name = "([^"]+)"$', package[1], re.M)[1]
current = re.search(r'^version = "([^"]+)"$', package[1], re.M)[1]
if order(target) <= order(current):
    raise SystemExit(f"Version must be greater than {current}")
tag = f"v{target}"
ref = f"refs/tags/{tag}"
if subprocess.run(["git", "show-ref", "--verify", "--quiet", ref]).returncode == 0:
    raise SystemExit(f"Tag {tag} already exists")
remote_tag = subprocess.run(["git", "ls-remote", "--exit-code", "--refs", "--tags", "origin", ref])
if remote_tag.returncode != 2:
    raise SystemExit(f"Tag {tag} already exists on origin" if remote_tag.returncode == 0
                     else f"Could not verify tag {tag} is absent from origin")

notes_text = old[notes].decode()
section = re.search(r"^## \[Unreleased\][ \t]*\n(.*?)(?=^## |\Z)", notes_text, re.M | re.S)
first_heading = re.search(r"^## .+", notes_text, re.M)
if not section or not first_heading or section.start() != first_heading.start():
    raise SystemExit("CHANGELOG.md must begin its release sections with [Unreleased]")
changes = re.sub(r"<!--.*?-->", "", section[1], flags=re.S)
if not any(line.strip() and not line.lstrip().startswith("#")
           and not re.match(r"^\s*\[[^]]+\]:", line) for line in changes.splitlines()):
    raise SystemExit("CHANGELOG.md needs an Unreleased entry")
if re.search(rf"^## \[{re.escape(target)}\]", notes_text, re.M):
    raise SystemExit(f"CHANGELOG.md already has {target}")

version_line = f'version = "{target}"'
metadata = replace_once(package[1], rf'^version = "{re.escape(current)}"$', version_line)
manifest_out = manifest_text[:package.start(1)] + metadata + manifest_text[package.end(1):]
lock_out = replace_once(old[lock].decode(),
    rf'^(\[\[package\]\]\nname = "{re.escape(name)}"\n)version = "{re.escape(current)}"$',
    r"\g<1>" + version_line)
notes_out = notes_text[:section.start(1)] + f"\n## [{target}] - {date.today().isoformat()}\n" + notes_text[section.start(1):]
new = {manifest: manifest_out.encode(), lock: lock_out.encode(), notes: notes_out.encode()}
for path, data in new.items():
    path.write_bytes(data)
subprocess.run(["make", "check"], check=True)
PY
git add -- Cargo.toml Cargo.lock CHANGELOG.md
git diff --cached --check
git commit -m "chore(release): v$target" -- Cargo.toml Cargo.lock CHANGELOG.md
git tag -a "v$target" -m "Release $target"
printf 'Prepared v%s. After review, run make release-push.\n' "$target"
