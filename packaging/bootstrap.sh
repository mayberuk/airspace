#!/bin/sh

main() {
    fail() {
        printf 'install.sh: %s\n' "$1" >&2
        exit 1
    }

    info() {
        printf 'install.sh: %s\n' "$1"
    }

    require() {
        command -v "$1" >/dev/null 2>&1 ||
            fail "$1 is needed; install it and run this again"
    }

    version='@VERSION@'
    sha256_x86_64='@SHA256_X86_64@'
    sha256_aarch64='@SHA256_AARCH64@'
    case $version in
        @*) fail 'this is the template; use the install.sh of a release' ;;
    esac

    [ "$(uname -s)" = Linux ] || fail 'airspace runs on Linux only'
    machine=$(uname -m)
    case $machine in
        x86_64 | amd64) target=x86_64; expected=$sha256_x86_64 ;;
        aarch64 | arm64) target=aarch64; expected=$sha256_aarch64 ;;
        *) fail "there is no airspace build for $machine; releases cover x86_64 and aarch64" ;;
    esac
    if [ "$(id -u)" = 0 ] && [ "${SUDO_USER+x}" = x ]; then
        fail 'run this without sudo, as the account that will use airspace'
    fi

    systemd=$(LC_ALL=C systemctl --version 2>/dev/null) ||
        fail 'airspace needs systemd 254 or newer, and systemctl was not found'
    systemd=${systemd#systemd }
    systemd=${systemd%%[!0-9]*}
    [ "${systemd:-0}" -ge 254 ] ||
        fail "airspace needs systemd 254 or newer; this machine has ${systemd:-an unknown version}. Ubuntu 24.04, Debian 13 and Fedora 40 have it."

    glibc_error='airspace needs glibc 2.39 or newer, and this system does not use glibc'
    libc=$(LC_ALL=C getconf GNU_LIBC_VERSION 2>/dev/null) || fail "$glibc_error"
    glibc=${libc#glibc }
    major=${glibc%%.*}
    minor=${glibc#*.}
    minor=${minor%%.*}
    if [ "$glibc" = "$libc" ] || [ "$major" = "$glibc" ] || [ -z "$major" ] || [ -z "$minor" ]; then
        fail "$glibc_error"
    fi
    case $major$minor in
        *[!0-9]*) fail "$glibc_error" ;;
    esac
    if ! { [ "$major" -gt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -ge 39 ]; }; } 2>/dev/null; then
        fail "airspace needs glibc 2.39 or newer; this machine has $glibc"
    fi

    if command -v curl >/dev/null 2>&1; then
        downloader=curl
    elif command -v wget >/dev/null 2>&1; then
        downloader=wget
    else
        fail 'curl or wget is needed; install it and run this again'
    fi
    require sha256sum
    require tar
    require gzip

    umask 077
    work=$(mktemp -d 2>/dev/null) || fail 'could not create a temporary folder'
    trap 'rm -rf -- "$work"' EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM

    archive=airspace-$version-$target-unknown-linux-gnu.tar.gz
    url=https://github.com/mayberuk/airspace/releases/download/v$version/$archive
    file=$work/$archive
    info "downloading $url"
    case $downloader in
        curl)
            curl -q --proto '=https' --proto-redir '=https' --tlsv1.2 -fL --retry 3 \
                --user-agent '' -o "$file" "$url" 2>/dev/null || fail "could not download $url" ;;
        wget)
            wget --no-config --https-only --user-agent='' -O "$file" "$url" 2>/dev/null ||
                fail "could not download $url" ;;
    esac

    info 'checking the download'
    found=$(sha256sum 2>/dev/null <"$file") || fail 'could not calculate the checksum of the download'
    found=${found%% *}
    if [ "$found" != "$expected" ]; then
        printf 'install.sh: the download does not match its checksum, so nothing was run\n' >&2
        printf '  expected: %s\n  found:    %s\n' "$expected" "$found" >&2
        exit 1
    fi
    if ! command -v gh >/dev/null 2>&1; then
        printf '%s\n' 'install.sh: gh was not found; using the checksum to verify the download' >&2
    elif ! gh release verify-asset --help >/dev/null 2>&1; then
        printf '%s\n' 'install.sh: gh does not support release verify-asset; using the checksum to verify the download' >&2
    elif ! gh auth status --hostname github.com >/dev/null 2>&1; then
        printf '%s\n' 'install.sh: gh is signed out of github.com; using the checksum to verify the download' >&2
    elif ! gh release verify-asset "v$version" "$file" -R mayberuk/airspace >/dev/null 2>&1; then
        fail "GitHub could not confirm that this file belongs to release v$version, so nothing was run"
    fi

    dir=$work/unpacked
    if ! mkdir "$dir" 2>/dev/null || ! tar -xzf "$file" -C "$dir" --no-same-owner 2>/dev/null; then
        fail 'could not unpack the download'
    fi
    layout_error='the archive root must contain exactly the bundle and licenses directories'
    for entry in "$dir"/bundle "$dir"/licenses; do
        [ -d "$entry" ] && [ ! -L "$entry" ] || fail "$layout_error"
    done
    for entry in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
        case ${entry##*/} in
            bundle | licenses) ;;
            *) if [ -e "$entry" ] || [ -L "$entry" ]; then fail "$layout_error"; fi ;;
        esac
    done
    aspc=$dir/bundle/bin/aspc
    [ -f "$aspc" ] || fail 'the archive has no executable bundle/bin/aspc'
    # A noexec mount makes -x false even when the executable mode is intact.
    if [ ! -x "$aspc" ] && [ -z "$(find -L "$aspc" -perm /111 -print)" ]; then
        fail 'the archive has no executable bundle/bin/aspc'
    fi

    info 'running aspc setup'
    status=0
    # In a pipe, sh has the script on stdin. Give setup the terminal for its questions.
    if [ ! -t 0 ] && [ -t 1 ] && ( : </dev/tty ) 2>/dev/null; then
        "$aspc" setup "$@" </dev/tty || status=$?
    else
        "$aspc" setup "$@" || status=$?
    fi
    if [ "$status" -eq 126 ]; then
        printf 'install.sh: programs cannot run from %s; set TMPDIR to a folder that allows it\n' "$dir" >&2
    fi
    exit "$status"
}

main "$@"
