use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Output, Stdio};

use proptest::prelude::*;
use serde_json::{Value, json};

fn hook_with(input: &str, configure: impl FnOnce(&mut Command)) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
    command
        .args(["hook", "pre-tool-use"])
        .env("AIRSPACE_CONFIG", dir.path().join("machine.toml"))
        .env("AIRSPACE_STATE_DIR", dir.path().join("state"))
        .env("AIRSPACE_SOCKET", dir.path().join("missing.sock"))
        .env_remove("AIRSPACE_NO_ROUTE")
        .env_remove("AIRSPACE_JOB_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure(&mut command);
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(input.as_bytes());
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn hook(input: &str) -> Output {
    hook_with(input, |_| {})
}

fn bash(tool_input: &Value) -> String {
    json!({
        "session_id": "s",
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": tool_input,
    })
    .to_string()
}

fn rewritten(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(0));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_silent(output: &Output) {
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
}

#[test]
fn rewrites_cargo_test_inside_a_cd_chain() {
    let output = hook(&bash(&json!({"command": "cd crates/x && cargo test -p x"})));
    assert_eq!(
        rewritten(&output),
        json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "updatedInput": {"command": "cd crates/x && aspc run -- cargo test -p x"}
            }
        })
    );
}

#[test]
fn keeps_pipes_and_routes_only_the_heavy_side() {
    let output = hook(&bash(
        &json!({"command": "go test ./... 2>&1 | grep -v ok | head"}),
    ));
    assert_eq!(
        rewritten(&output)["hookSpecificOutput"]["updatedInput"]["command"],
        "aspc run -- go test ./... 2>&1 | grep -v ok | head"
    );
}

/// `make` stands for a client that reads all of its input, and writes down what it got.
fn run_rewritten(shell: &str, command: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in [
        ("aspc", "shift 2; exec \"$@\""),
        ("make", "echo \"$1:$(cat)\" >>ran"),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(dir.path().join("tests.txt"), "a\nb\nc\n").unwrap();
    let output = hook(&bash(&json!({"command": command})));
    let rewritten = rewritten(&output);
    let command = rewritten["hookSpecificOutput"]["updatedInput"]["command"]
        .as_str()
        .unwrap();
    let status = Command::new(shell)
        .args(["-c", command])
        .current_dir(dir.path())
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{shell}: {command}");
    fs::read_to_string(dir.path().join("ran")).unwrap()
}

#[test]
fn a_rewritten_loop_runs_for_every_line_and_keeps_the_input_given_in_its_body() {
    for shell in ["sh", "bash"] {
        for (command, ran) in [
            (
                "while read -r t; do make \"$t\"; done < tests.txt",
                "a:\nb:\nc:\n",
            ),
            (
                "cat tests.txt | while read -r t\ndo\n  if true; then make \"$t\" # each\n  fi\ndone",
                "a:\nb:\nc:\n",
            ),
            (
                "while read -r t; do echo \"$t\" | make 1; { make 2; } <tests.txt; done < tests.txt",
                "1:a\n2:a\nb\nc\n1:b\n2:a\nb\nc\n1:c\n2:a\nb\nc\n",
            ),
            ("cat tests.txt | make 3", "3:a\nb\nc\n"),
        ] {
            assert_eq!(run_rewritten(shell, command), ran, "{shell}: {command}");
        }
    }
}

#[test]
fn preserves_every_other_tool_input_field() {
    let output = hook(&bash(&json!({
        "command": "make -j8",
        "description": "Build everything",
        "timeout": 600_000,
        "run_in_background": false
    })));
    let value = rewritten(&output);
    assert_eq!(
        value["hookSpecificOutput"]["updatedInput"],
        json!({
            "command": "aspc run -- make -j8",
            "description": "Build everything",
            "timeout": 600_000,
            "run_in_background": false
        })
    );
    assert_eq!(value.as_object().unwrap().len(), 1);
    assert!(
        value["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none()
    );
}

#[test]
fn passes_through_background_heredoc_substitution_and_routed_commands() {
    for command in [
        "cargo test &",
        "nohup make all",
        "cat <<'EOF' | cargo test\nx\nEOF",
        "cargo test $(git diff --name-only)",
        "cargo test `cat args`",
        "aspc run -- cargo test",
        "AIRSPACE_NO_ROUTE=1 cargo test",
        "cargo build --help",
        "cargo test 'unbalanced",
        "ls -la",
    ] {
        let output = hook(&bash(&json!({"command": command})));
        assert_silent(&output);
    }
}

#[test]
fn environment_switches_turn_routing_off() {
    let input = bash(&json!({"command": "cargo test"}));
    assert_silent(&hook_with(&input, |command| {
        command.env("AIRSPACE_NO_ROUTE", "1");
    }));
    assert_silent(&hook_with(&input, |command| {
        command.env("AIRSPACE_JOB_ID", "j-0001");
    }));
    let routed = hook_with(&input, |command| {
        command.env("AIRSPACE_NO_ROUTE", "0");
    });
    assert_eq!(
        rewritten(&routed)["hookSpecificOutput"]["updatedInput"]["command"],
        "aspc run -- cargo test"
    );
}

fn with_config(text: &str, input: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("machine.toml");
    std::fs::write(&config, text).unwrap();
    hook_with(input, |command| {
        command.env("AIRSPACE_CONFIG", &config);
    })
}

#[test]
fn route_config_disables_or_replaces_the_heavy_list() {
    let input = bash(&json!({"command": "cargo test && just ci"}));
    assert_silent(&with_config("[route]\nenabled = false\n", &input));
    let output = with_config("[route]\nheavy = [\"just ci\"]\n", &input);
    assert_eq!(
        rewritten(&output)["hookSpecificOutput"]["updatedInput"]["command"],
        "cargo test && aspc run -- just ci"
    );
}

fn routed_command(config: &str, command: &str) -> Option<String> {
    let output = with_config(config, &bash(&json!({"command": command})));
    assert_eq!(output.status.code(), Some(0));
    if output.stdout.is_empty() {
        return None;
    }
    rewritten(&output)["hookSpecificOutput"]["updatedInput"]["command"]
        .as_str()
        .map(str::to_owned)
}

#[test]
fn the_hook_adds_route_extra_and_lets_skip_win_over_every_list() {
    let extra = "[route]\nextra = [\"terraform plan\", \"ci\"]\n";
    let both = "[route]\nheavy = [\"just ci\"]\nextra = [\"mytool\"]\n";
    let skip = "[route]\nskip = [\"cargo check\"]\n";
    let skip_all =
        "[route]\nheavy = [\"make\"]\nextra = [\"mytool\"]\nskip = [\"make\", \"mytool\"]\n";
    for (config, command, expected) in [
        (
            extra,
            "terraform plan -out x && ./scripts/ci && cargo test",
            Some(
                "aspc run -- terraform plan -out x && aspc run -- ./scripts/ci && aspc run -- cargo test",
            ),
        ),
        (extra, "terraform fmt", None),
        (
            both,
            "mytool && just ci && cargo test",
            Some("aspc run -- mytool && aspc run -- just ci && cargo test"),
        ),
        (
            skip,
            "cargo check && cargo test",
            Some("cargo check && aspc run -- cargo test"),
        ),
        (skip_all, "make -j8 && mytool run", None),
        (
            "[route]\nskip = [\"cargo check\"]\n",
            "cargo check --workspace && cargo test",
            Some("cargo check --workspace && aspc run -- cargo test"),
        ),
        (
            "[route]\nheavy = [\"make\"]\nextra = [\"make\"]\nskip = [\"make\"]\n",
            "make -j8",
            None,
        ),
        (
            "[route]\nextra = [\"terraform workspace select\"]\n",
            "terraform workspace select staging && terraform workspace list",
            Some("aspc run -- terraform workspace select staging && terraform workspace list"),
        ),
        (
            "[route]\nextra = [\"./tools/verify full\"]\n",
            "verify full && verify quick",
            Some("aspc run -- verify full && verify quick"),
        ),
    ] {
        assert_eq!(
            routed_command(config, command).as_deref(),
            expected,
            "{config}{command}"
        );
    }
    let all_skipped = with_config(skip_all, &bash(&json!({"command": "make && mytool"})));
    assert_silent(&all_skipped);
}

#[test]
fn the_hook_built_in_list_covers_each_family() {
    for command in [
        "yarn build",
        "yarn test",
        "yarn lint",
        "pnpm build",
        "pnpm test",
        "pnpm lint",
        "bun build ./index.ts",
        "bun test",
        "bun lint",
        "deno test",
        "deno check main.ts",
        "dotnet build",
        "dotnet test",
        "swift build",
        "swift test",
        "zig build",
        "mix test",
        "mix compile",
        "rake",
        "rspec spec",
        "./mvnw verify",
        "./gradlew assemble",
        "just test",
        "just check",
        "just build",
        "task test",
        "task check",
        "task build",
        "yarn build:prod",
        "task test:unit",
    ] {
        assert_eq!(
            routed_command("", command),
            Some(format!("aspc run -- {command}")),
            "{command}"
        );
    }
    for command in [
        "yarn --version",
        "npm build",
        "npm lint",
        "pnpm install",
        "bun run dev",
        "deno fmt",
        "dotnet --info",
        "swift package describe",
        "zig fmt .",
        "mix format",
        "rake --version",
        "rspec --version",
        "./mvnw --version",
        "./gradlew --version",
        "just --list",
        "task --list",
    ] {
        assert_eq!(routed_command("", command), None, "{command}");
    }
}

#[test]
fn malformed_or_foreign_input_prints_nothing() {
    for input in [
        String::new(),
        "not json".to_owned(),
        "[1,2]".to_owned(),
        json!({"tool_name": "Bash"}).to_string(),
        json!({"tool_name": "Bash", "tool_input": {"command": 3}}).to_string(),
        json!({"tool_name": "Edit", "tool_input": {"command": "cargo test"}}).to_string(),
    ] {
        assert_silent(&hook(&input));
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_commands_never_fail_the_hook(command in "\\PC{0,120}") {
        let output = hook(&bash(&json!({"command": command, "description": "d"})));
        prop_assert_eq!(output.status.code(), Some(0));
        let text = String::from_utf8_lossy(&output.stdout);
        prop_assert!(!text.contains("permissionDecision"));
        if !text.is_empty() {
            let value: Value = serde_json::from_str(&text).unwrap();
            prop_assert_eq!(&value["hookSpecificOutput"]["hookEventName"], "PreToolUse");
            prop_assert_eq!(&value["hookSpecificOutput"]["updatedInput"]["description"], "d");
        }
    }
}
