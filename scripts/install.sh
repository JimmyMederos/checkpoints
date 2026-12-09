#!/bin/sh
# Install ckpt on Linux or macOS from a GitHub release:
#
#   curl -fsSL https://github.com/JimmyMederos/checkpoints/releases/latest/download/install.sh | sh
#
# Settings, all optional, from the environment:
#   CKPT_VERSION      a release such as 0.1.0 (default: the latest release)
#   CKPT_INSTALL_DIR  where the commands go (default: ~/.local/bin)
#   CKPT_REPO         owner/name of the GitHub repository to download from
#   CKPT_ARCHIVE      install from this local archive instead of downloading;
#   CKPT_SHA256SUMS   it must come with this local SHA256SUMS file listing it
#
# The archive is always checked against a SHA256SUMS listing before anything
# is unpacked. The new commands are copied beside the old ones and run once
# (`ckpt --version`) before either is renamed over an installed command.
# If a rename fails, the installer rolls back the changes to both commands.
# Nothing outside CKPT_INSTALL_DIR is changed, and nothing needs root.
#
# Everything runs from main at the very end, so a download cut short runs
# nothing.

set -eu

say() { printf 'ckpt install: %s\n' "$*"; }
fail() { printf 'ckpt install: %s\n' "$*" >&2; exit 1; }

# The release builds link against glibc 2.34 at most (built on Ubuntu 22.04).
GLIBC_MAJOR=2
GLIBC_MINOR=34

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
            check_glibc
            echo "$arch-unknown-linux-gnu"
            ;;
        Darwin)
            # A shell under Rosetta reports x86_64 on Apple silicon: take the
            # native build.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2> /dev/null || echo 0)" = 1 ]; then
                arch=aarch64
            fi
            echo "$arch-apple-darwin"
            ;;
        *) fail "no release build for $os; on Windows use install.ps1 (README, Install)" ;;
    esac
}

check_glibc() {
    version=$(getconf GNU_LIBC_VERSION 2> /dev/null | awk '{ print $2 }') || version=""
    if [ -z "$version" ]; then
        if ldd --version 2>&1 | grep -qi musl; then
            fail "release builds need glibc $GLIBC_MAJOR.$GLIBC_MINOR or later and this system uses musl; build from source (README, Install)"
        fi
        # Unknown C library: the trial run of the new binary decides.
        return 0
    fi
    major=${version%%.*}
    minor=${version#*.}
    minor=${minor%%.*}
    case "$major$minor" in
        *[!0-9]* | "") return 0 ;;
    esac
    if [ "$major" -lt "$GLIBC_MAJOR" ] || { [ "$major" -eq "$GLIBC_MAJOR" ] && [ "$minor" -lt "$GLIBC_MINOR" ]; }; then
        fail "release builds need glibc $GLIBC_MAJOR.$GLIBC_MINOR or later and this system has $version; build from source (README, Install)"
    fi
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

verify_archive() { # archive sums name
    # Exactly one listing for the name, in sha256sum's text or binary form.
    want=$(awk -v f="$3" '$2 == f || $2 == "*" f { print $1 }' "$2")
    count=$(printf '%s\n' "$want" | grep -c . || true)
    [ "$count" -eq 1 ] || fail "SHA256SUMS lists $3 $count times, not once; nothing was installed"
    case "$want" in
        *[!0-9a-f]* | "") fail "SHA256SUMS has no valid digest for $3; nothing was installed" ;;
    esac
    [ "${#want}" -eq 64 ] || fail "SHA256SUMS has no valid digest for $3; nothing was installed"
    got=$(sha256_of "$1")
    [ "$want" = "$got" ] || fail "checksum mismatch for $3 (expected $want, got $got); nothing was installed"
}

cleanup() {
    trap '' HUP INT TERM
    for cmd in $commands; do
        part="$dir/.$cmd.installing.$suffix"
        backup="$part.old"
        final="$dir/$cmd"
        # A successful rename consumes the staged file. Check here as well
        # as on errors so an interrupt between renames rolls back the pair.
        if [ -n "$replacing" ] && [ ! -e "$part" ]; then
            if [ -e "$backup" ] || [ -L "$backup" ]; then
                if [ -d "$final" ] || ! mv -f "$backup" "$final"; then
                    printf 'ckpt install: could not restore %s; backup kept at %s\n' "$final" "$backup" >&2
                fi
            elif ! rm -f "$final"; then
                printf 'ckpt install: could not remove new command %s\n' "$final" >&2
            fi
        else
            rm -f "$part" "$backup" || :
        fi
    done
    if [ -n "$lock" ]; then rmdir "$lock" || :; fi
    rm -rf "$tmp"
}

main() {
    repo=${CKPT_REPO:-JimmyMederos/checkpoints}
    dir=${CKPT_INSTALL_DIR:-"$HOME/.local/bin"}
    triple=$(detect_target)
    name="ckpt-$triple"

    tmp=$(mktemp -d 2> /dev/null || mktemp -d -t ckpt-install)
    suffix=${tmp##*/}
    commands=""
    replacing=""
    lock=""
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM

    if [ -n "${CKPT_ARCHIVE:-}" ]; then
        [ -n "${CKPT_SHA256SUMS:-}" ] || fail "CKPT_ARCHIVE needs CKPT_SHA256SUMS, a SHA256SUMS file that lists it"
        say "installing from $CKPT_ARCHIVE"
        cp "$CKPT_ARCHIVE" "$tmp/$name.tar.gz"
        cp "$CKPT_SHA256SUMS" "$tmp/SHA256SUMS"
    else
        case "${CKPT_VERSION:-latest}" in
            latest) base="https://github.com/$repo/releases/latest/download" ;;
            v*) base="https://github.com/$repo/releases/download/$CKPT_VERSION" ;;
            *) base="https://github.com/$repo/releases/download/v$CKPT_VERSION" ;;
        esac
        say "downloading $name from $base"
        fetch "$base/$name.tar.gz" "$tmp/$name.tar.gz"
        fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS"
    fi
    verify_archive "$tmp/$name.tar.gz" "$tmp/SHA256SUMS" "$name.tar.gz"

    tar -xzf "$tmp/$name.tar.gz" -C "$tmp" || fail "could not unpack $name.tar.gz"
    for cmd in ckpt checkpoint-recover; do
        [ -f "$tmp/$name/$cmd" ] || fail "the archive has no $cmd in it; nothing was installed"
    done

    mkdir -p "$dir"
    # Stage every command beside its final name (same filesystem, so the
    # rename below is atomic), under a name no other run uses.
    for cmd in ckpt checkpoint-recover; do
        part="$dir/.$cmd.installing.$suffix"
        commands="$commands $cmd"
        cp "$tmp/$name/$cmd" "$part" || fail "could not write into $dir; nothing was installed"
        chmod 755 "$part"
    done

    # The new ckpt must run here before it replaces anything.
    if ! version=$("$dir/.ckpt.installing.$suffix" --version 2>&1); then
        fail "the downloaded ckpt does not run on this system ($version); nothing was installed"
    fi

    lock_path="$dir/.ckpt-install.lock"
    mkdir "$lock_path" || fail "could not acquire $lock_path; another installer may be running"
    lock="$lock_path"

    # Prepare all backups before the first rename. Preserve symbolic links
    # so that a rollback restores the original directory entries.
    for cmd in $commands; do
        final="$dir/$cmd"
        if [ -d "$final" ]; then
            fail "$final is a directory; move it away and run the installer again. Nothing was installed"
        fi
        if [ -e "$final" ] || [ -L "$final" ]; then
            cp -pPR "$final" "$dir/.$cmd.installing.$suffix.old" || fail "could not back up $final; nothing was installed"
        fi
    done
    replacing=yes
    for cmd in $commands; do
        mv -f "$dir/.$cmd.installing.$suffix" "$dir/$cmd" || fail "could not replace $dir/$cmd; rolling back installation"
    done
    replacing=""

    say "installed $version in $dir"
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) say "$dir is not on your PATH; add it, e.g. echo 'export PATH=\"$dir:\$PATH\"' >> ~/.profile" ;;
    esac
}

main "$@"
