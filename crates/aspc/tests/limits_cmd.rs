use std::process::{Command, Output};

fn aspc(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    Command::new(env!("CARGO_BIN_EXE_aspc"))
        .args(args)
        .current_dir(dir.path())
        .env("AIRSPACE_SOCKET", dir.path().join("sock"))
        .env("AIRSPACE_STATE_DIR", dir.path().join("state"))
        .env("AIRSPACE_CONFIG", dir.path().join("machine.toml"))
        .env_remove("AIRSPACE_JOB_ID")
        .output()
        .unwrap()
}

#[test]
fn invalid_limits_fail_before_connecting_or_starting_the_command() {
    for cmd in ["run", "gate"] {
        for value in ["0", "-1", "no", "NaN", "1e2", "25%"] {
            let tail = if cmd == "run" {
                &["--", "true"][..]
            } else {
                &["unit"]
            };
            let output = aspc(&[&[cmd, "--cpus", value][..], tail].concat());
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(output.status.code(), Some(64), "{stderr}");
            assert!(
                stderr.contains("--cpus") && stderr.contains("decimal above 0"),
                "{stderr}"
            );
            assert!(output.stdout.is_empty());
        }
    }

    for (verb, amount) in [("run", "0"), ("gate", "xyz")] {
        let tail = if verb == "run" {
            &["--", "true"][..]
        } else {
            &["unit"]
        };
        let output = aspc(&[&[verb, "--memory", amount][..], tail].concat());
        assert_eq!(output.status.code(), Some(64), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("--memory"));
    }
}

#[test]
fn limit_help_and_alias_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let case = dir.path().join("limits.trycmd");
    std::fs::write(
        &case,
        r#"```trycmd
$ aspc run --help
...
      --cpus <N>                  Limit the request to N CPUs (a decimal above 0)
      --memory <SIZE>             Limit the request's memory to SIZE (for example 2GiB)
      --mem <SIZE>                Another name for --memory
...
$ aspc gate --help
...
      --cpus <N>                  Limit the request to N CPUs (a decimal above 0)
...
      --memory <SIZE>             Limit the request's memory to SIZE (for example 2GiB)
...
$ aspc run --mem 1GiB --memory 2GiB -- true
? 64
error: the argument '--mem <SIZE>' cannot be used with '--memory <SIZE>'

Usage: aspc run --mem <SIZE> -- <CMD>...

For more information, try '--help'.
ERROR_CODE=usage

$ aspc run --memory 2GiB --mem 1GiB -- true
? 64
error: the argument '--memory <SIZE>' cannot be used with '--mem <SIZE>'

Usage: aspc run --memory <SIZE> -- <CMD>...

For more information, try '--help'.
ERROR_CODE=usage

```
"#,
    )
    .unwrap();
    let path = |name| dir.path().join(name).to_string_lossy().into_owned();
    trycmd::TestCases::new()
        .register_bin("aspc", trycmd::cargo::cargo_bin!("aspc"))
        .env("AIRSPACE_SOCKET", path("sock"))
        .env("AIRSPACE_STATE_DIR", path("state"))
        .env("AIRSPACE_CONFIG", path("machine.toml"))
        .env("NO_COLOR", "1")
        .case(case);
}

#[test]
fn help_names_the_limits_and_config_keys() {
    let output = aspc(&["profile", "use", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8(output.stdout).unwrap();
    for item in ["[NAME]", "--cpu <AMOUNT>", "--memory <AMOUNT>"] {
        assert!(help.contains(item), "{help}");
    }
    let output = aspc(&["config", "set", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8(output.stdout).unwrap();
    for key in [
        "profiles.gaming.cpu",
        "profiles.gaming.memory",
        "profiles.gaming.keep_free.cpu",
        "profiles.gaming.keep_free.memory",
    ] {
        assert!(help.contains(key), "{help}");
    }
}
