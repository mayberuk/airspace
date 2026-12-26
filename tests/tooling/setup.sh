#!/bin/sh
# usage: setup.sh [--check|--versions]
# Installs the missing cargo tools and components; system packages are only named.
set -eu

pins='just 1.58.0
cargo-nextest 0.9.145
cargo-deny 0.20.2
cargo-machete 0.9.2'

case $#:${1:-} in
    0:) install=yes ;;
    1:--check) install= ;;
    1:--versions)
        printf '%s\n' "$pins"
        exit 0
        ;;
    *)
        echo "setup: usage: setup.sh [--check|--versions]" >&2
        exit 64
        ;;
esac

has() {
    command -v "$1" >/dev/null 2>&1
}

# rust-toolchain.toml lists both components, so rustup would otherwise install them on a probe.
has_component() {
    RUSTUP_AUTO_INSTALL=0 cargo "$1" --version >/dev/null 2>&1
}

if has cargo-binstall; then
    cargo_install='binstall --no-confirm'
else
    cargo_install='install --locked'
fi

if [ -n "$install" ]; then
    while read -r tool version; do
        # A failed install is reported by the check below.
        # shellcheck disable=SC2086
        has "$tool" || cargo $cargo_install "$tool@$version" </dev/null || true
    done <<EOF
$pins
EOF
    has_component fmt || rustup component add rustfmt || true
    has_component clippy || rustup component add clippy || true
fi

missing=0
report() {
    printf 'setup: missing %s: %s\n' "$1" "$2" >&2
    missing=$((missing + 1))
}

rustup_first=
if ! has cargo || ! has rustup; then
    rustup_first='install rustup from https://rustup.rs, then '
fi
while read -r tool version; do
    has "$tool" || report "$tool" "${rustup_first}cargo $cargo_install $tool@$version"
done <<EOF
$pins
EOF
has_component fmt || report rustfmt "${rustup_first}rustup component add rustfmt"
has_component clippy || report clippy "${rustup_first}rustup component add clippy"

for tool in git jq python3 bwrap shellcheck sha256sum; do
    has "$tool" && continue
    case $tool in
        bwrap) dnf_package=bubblewrap apt_package=bubblewrap ;;
        shellcheck) dnf_package=ShellCheck apt_package=shellcheck ;;
        sha256sum) dnf_package=coreutils apt_package=coreutils ;;
        *) dnf_package=$tool apt_package=$tool ;;
    esac
    if has dnf; then
        report "$tool" "sudo dnf install $dnf_package"
    elif has apt-get; then
        report "$tool" "sudo apt-get install $apt_package"
    else
        report "$tool" "install $tool with this system's package manager"
    fi
done

if has bwrap && ! bwrap --ro-bind / / true >/dev/null 2>&1; then
    report bwrap "this system restricts user namespaces; the AppArmor profile from Ubuntu's apparmor package is needed"
fi

# The dashboard's browser test looks for Chrome this way and skips without it.
if has "${AIRSPACE_TEST_CHROME:-google-chrome}"; then
    echo "setup: optional: Chrome found"
else
    echo "setup: optional: Chrome not found"
fi

if [ "$missing" -ne 0 ]; then
    echo "setup: $missing tools missing" >&2
    exit 1
fi
echo "setup: ready"
