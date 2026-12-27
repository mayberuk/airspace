build:
    cargo build --workspace --locked

fmt:
    cargo fmt --all

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    @command -v cargo-deny >/dev/null 2>&1 || { echo "cargo-deny is not installed: cargo install cargo-deny --locked" >&2; exit 1; }
    cargo deny check
    @command -v cargo-machete >/dev/null 2>&1 || { echo "cargo-machete is not installed: cargo install cargo-machete --locked" >&2; exit 1; }
    cargo machete
    sh tests/tooling/comments-gate.sh

test:
    cargo nextest run --workspace --locked
    cargo test --workspace --doc --locked

packaging-test:
    cargo build --locked -p aspc -p airspaced
    bash packaging/tests/install-dry-run.sh
    bash packaging/tests/bootstrap.sh
    bash packaging/tests/bundle.sh
    bash packaging/tests/rehearse-upgrade-self-test.sh
    bash packaging/tests/setup.sh
    bash packaging/tests/clean-machine-self-test.sh
    sh tests/tooling/docs-check-test.sh "${CARGO_TARGET_DIR:-target}/debug/aspc"
    sh tests/tooling/docs-check.sh "${CARGO_TARGET_DIR:-target}/debug/aspc"

check: lint test packaging-test

shellcheck:
    git ls-files -z -- '*.sh' | xargs -0 -r shellcheck

setup:
    sh tests/tooling/setup.sh

docs-check:
    cargo build --locked -p aspc
    sh tests/tooling/docs-check.sh "${CARGO_TARGET_DIR:-target}/debug/aspc"

secrets:
    sh tests/tooling/with-tool.sh gitleaks git --no-banner --redact --log-opts=HEAD --gitleaks-ignore-path .config/gitleaksignore .

# docs-check-test.sh needs a built aspc, so packaging-test runs it.
tooling: shellcheck
    sh tests/tooling/comments-gate.sh
    sh tests/identity/icons-test.sh
    for test in tests/tooling/*-test.sh; do [ "$test" = tests/tooling/docs-check-test.sh ] || sh "$test" || exit 1; done
    sh tests/tooling/with-tool.sh actionlint
