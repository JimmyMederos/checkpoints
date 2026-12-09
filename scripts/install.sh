#!/bin/sh
# Install ckpt on Linux or macOS from a GitHub release:
#
#   curl -fsSL https://github.com/JimmyMederos/checkpoints/releases/latest/download/install.sh | sh
#
# Settings, all optional, from the environment:
#   CKPT_VERSION      a release such as 0.1.0 (default: the latest release)
#   CKPT_INSTALL_DIR  where the commands go (default: ~/.local/bin)
#   CKPT_REPO         owner/name of the GitHub repository to download from
#   CKPT_ARCHIVE      install from this local archive instead of downloading
#                     (no checksum to compare against; for testing)
#
# It installs `ckpt` and `checkpoint-recover`, after checking the archive
# against the release's SHA256SUMS. Nothing outside CKPT_INSTALL_DIR is
# changed, and nothing needs root.
#
# Everything runs from main at the very end, so a download cut short runs
# nothing.

set -eu

say() { printf 'ckpt install: %s\n' "$*"; }
fail() { printf 'ckpt install: %s\n' "$*" >&2; exit 1; }

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) fail "no release build for the $arch processor; build from source (README, Install)" ;;
    esac
    case "$os" in
        Linux)
            if ldd --version 2>&1 | grep -qi musl; then
                fail "release builds need glibc 2.35 or later and this system uses musl; build from source (README, Install)"
            fi
            echo "$arch-unknown-linux-gnu"
            ;;
        Darwin)
            # A shell under Rosetta reports x86_64 on Apple silicon: take the
            # native build.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then
                arch=aarch64
            fi
            echo "$arch-apple-darwin"
            ;;
        *) fail "no release build for $os; on Windows use install.ps1 (README, Install)" ;;
    esac
}

fetch() { # url file
    if command -v curl > /dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fsSL "$1" -o "$2" || fail "could not download $1"
    elif command -v wget > /dev/null 2>&1; then
        wget -q --https-only -O "$2" "$1" || fail "could not download $1"
    else
        fail "neither curl nor wget is installed"
    fi
}

sha256_of() { # file
    if command -v sha256sum > /dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum > /dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        fail "neither sha256sum nor shasum is installed, so the download cannot be checked"
    fi
}

main() {
    repo=${CKPT_REPO:-JimmyMederos/checkpoints}
    dir=${CKPT_INSTALL_DIR:-"$HOME/.local/bin"}
    triple=$(detect_target)
    name="ckpt-$triple"

    tmp=$(mktemp -d 2> /dev/null || mktemp -d -t ckpt-install)
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' INT TERM

    if [ -n "${CKPT_ARCHIVE:-}" ]; then
        say "installing from $CKPT_ARCHIVE (local archive, not checked against a release)"
        cp "$CKPT_ARCHIVE" "$tmp/$name.tar.gz"
    else
        case "${CKPT_VERSION:-latest}" in
            latest) base="https://github.com/$repo/releases/latest/download" ;;
            v*) base="https://github.com/$repo/releases/download/$CKPT_VERSION" ;;
            *) base="https://github.com/$repo/releases/download/v$CKPT_VERSION" ;;
        esac
        say "downloading $name from $base"
        fetch "$base/$name.tar.gz" "$tmp/$name.tar.gz"
        fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS"
        want=$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
        [ -n "$want" ] || fail "SHA256SUMS does not list $name.tar.gz"
        got=$(sha256_of "$tmp/$name.tar.gz")
        [ "$want" = "$got" ] || fail "checksum mismatch for $name.tar.gz (expected $want, got $got); nothing was installed"
    fi

    tar -xzf "$tmp/$name.tar.gz" -C "$tmp" || fail "could not unpack $name.tar.gz"
    [ -f "$tmp/$name/ckpt" ] || fail "the archive has no ckpt in it"

    mkdir -p "$dir"
    for cmd in ckpt checkpoint-recover; do
        [ -f "$tmp/$name/$cmd" ] || continue
        # Copied beside the old one, then renamed over it: a running ckpt is
        # never half-replaced.
        cp "$tmp/$name/$cmd" "$dir/.$cmd.installing"
        chmod 755 "$dir/.$cmd.installing"
        mv -f "$dir/.$cmd.installing" "$dir/$cmd"
    done

    say "installed $("$dir/ckpt" --version) in $dir"
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) say "$dir is not on your PATH; add it, e.g. echo 'export PATH=\"$dir:\$PATH\"' >> ~/.profile" ;;
    esac
}

main "$@"
