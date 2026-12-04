#!/bin/sh
set -eu

install_dir="${GTD_INSTALL_DIR:-$HOME/.gtd}"
version=latest
archive_path=
update_path=1
fail() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dir|--install-dir) install_dir="${2:?missing install directory}"; shift 2 ;;
        --version) version="${2:?missing version}"; shift 2 ;;
        --archive) archive_path="${2:?missing archive}"; shift 2 ;;
        --no-path-update) update_path=0; shift ;;
        -h|--help)
            echo 'Usage: gtd-install.sh [--dir PATH] [--version VERSION|latest] [--archive PATH] [--no-path-update]'
            exit 0 ;;
        *) fail "Unknown option: $1" ;;
    esac
done

[ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] || fail 'Release installation requires Apple Silicon macOS'
bin_dir="$install_dir/bin"
config="$install_dir/config.toml"
if [ -n "${XDG_CONFIG_HOME:-}" ]; then config="$XDG_CONFIG_HOME/gtd/config.toml"; fi
config="${GTD_CONFIG:-$config}"
version="${version#v}"
stable='(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
supported="^$stable(-(alpha|beta|rc)\.(0|[1-9][0-9]*))?$"
if [ "$version" != latest ]; then
    printf '%s\n' "$version" | grep -Eq "$supported" || fail 'Invalid version'
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/gtd-install.XXXXXX")"
staged=
trap 'rm -rf "$work"; if [ -n "$staged" ]; then rm -f "$staged"; fi' EXIT HUP INT TERM
archive="$work/gtd-macos-aarch64.tar.gz"
base=https://github.com/RoTorEx/gtd/releases
if [ -n "$archive_path" ]; then
    cp "$archive_path" "$archive"
    if [ -f "$archive_path.sha256" ]; then cp "$archive_path.sha256" "$archive.sha256"; fi
else
    if [ "$version" = latest ]; then
        latest="$(curl -fsSL --output /dev/null --write-out '%{url_effective}' "$base/latest")"
        version="${latest#"$base/tag/v"}"
        printf '%s\n' "$version" | grep -Eq "^$stable$" || fail 'Could not resolve the stable release'
    fi
    url="$base/download/v$version/${archive##*/}"
    curl -fsSL --output "$archive" "$url"
    curl -fsSL --output "$archive.sha256" "$url.sha256"
fi
if [ -f "$archive.sha256" ]; then
    actual="$(shasum -a 256 "$archive" | awk 'NR == 1 {print $1}')"
    expected="$(awk 'NR == 1 {print $1}' "$archive.sha256")"
    [ "$actual" = "$expected" ] || fail 'Archive checksum mismatch'
fi

tar -xzf "$archive" -C "$work" gtd
[ -f "$work/gtd" ] && [ ! -L "$work/gtd" ] && [ -x "$work/gtd" ] ||
    fail 'Archive does not contain a regular executable gtd'
candidate="$(GTD_CONFIG="$work/probe/config.toml" "$work/gtd" -V)"
printf '%s\n' "$candidate" | grep -Eq "^gtd ${supported#^}" || fail 'Invalid binary version'
if [ "$version" != latest ]; then
    [ "$candidate" = "gtd $version" ] || fail 'Candidate version does not match the release'
fi

tar -tzf "$archive" > "$work/entries"
if grep -Fqx config.example.toml "$work/entries"; then
    tar -xzf "$archive" -C "$work" config.example.toml
    [ -f "$work/config.example.toml" ] && [ ! -L "$work/config.example.toml" ] || fail 'Invalid configuration template'
fi
config_input="$work/config.example.toml"
if [ -e "$config" ] || [ -L "$config" ]; then
    [ -f "$config" ] || fail "Could not read configuration at $config"
    config_input="$config"
fi
if [ -f "$config_input" ]; then
    mkdir -p "$work/probe"
    cp "$config_input" "$work/probe/config.toml"
    GTD_CONFIG="$work/probe/config.toml" "$work/gtd" themes >/dev/null ||
        fail 'Candidate could not read the theme configuration'
fi

umask 077
mkdir -p "$bin_dir"
staged="$(mktemp "$bin_dir/.gtd-install.XXXXXX")"
cp "$work/gtd" "$staged"
chmod 0755 "$staged"
if [ "$config_input" != "$config" ] && [ -f "$config_input" ]; then
    mkdir -p "$(dirname "$config")"
    (set -C; cat "$config_input" > "$config") || [ -f "$config" ]
fi

marker="$install_dir/.gtd-install"
[ ! -L "$marker" ] || fail "Expected a regular marker at $marker"
if [ ! -e "$marker" ]; then (set -C; : > "$marker") || [ -f "$marker" ]; fi
[ -f "$marker" ] || fail "Expected a regular marker at $marker"
[ ! -d "$bin_dir/gtd" ] || fail 'Executable path is a directory'

if [ "$update_path" -eq 1 ]; then
    case "${SHELL:-}" in */bash) profile="$HOME/.bashrc" ;; *) profile="$HOME/.zshrc" ;; esac
    escaped="$(printf '%s' "$bin_dir" | sed 's/[\\"$`]/\\&/g')"
    line="export PATH=\"$escaped:\$PATH\""
    touch "$profile"
    grep -Fqx "$line" "$profile" || printf '\n# x-cli-gtd\n%s\n# /x-cli-gtd\n' "$line" >> "$profile"
fi

mv -f "$staged" "$bin_dir/gtd"
staged=
printf 'Installed %s at %s\n' "$candidate" "$bin_dir/gtd"
