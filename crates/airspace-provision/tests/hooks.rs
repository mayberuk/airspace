use std::collections::BTreeMap;
use std::time::Duration;

use airspace_model::JobId;
use airspace_provision::{Hook, HookError, HookOutput, Pools, parse_hook_output};

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn key_value_lines_come_back_in_order() {
    let env = parse_hook_output("DB_URL=mysql://h/db\nDB_NAME=app_1\n").unwrap();
    assert_eq!(
        env,
        pairs(&[("DB_URL", "mysql://h/db"), ("DB_NAME", "app_1")])
    );
}

#[test]
fn empty_output_is_no_env() {
    assert_eq!(parse_hook_output("").unwrap(), pairs(&[]));
}

#[test]
fn blank_and_comment_lines_are_ignored() {
    let env =
        parse_hook_output("\n# created by hook\nA=1\n   \n  # indented comment\nB=2\n").unwrap();
    assert_eq!(env, pairs(&[("A", "1"), ("B", "2")]));
}

#[test]
fn only_the_first_equals_splits_and_the_value_is_kept_verbatim() {
    let env = parse_hook_output("DSN=user:pw@h/db?a=b\nEMPTY=\nSPACED= x y \n").unwrap();
    assert_eq!(
        env,
        pairs(&[
            ("DSN", "user:pw@h/db?a=b"),
            ("EMPTY", ""),
            ("SPACED", " x y ")
        ])
    );
}

#[test]
fn crlf_line_endings_do_not_leak_into_values() {
    let env = parse_hook_output("A=1\r\nB=2\r\n").unwrap();
    assert_eq!(env, pairs(&[("A", "1"), ("B", "2")]));
}

#[test]
fn a_line_without_equals_is_an_error_naming_its_line() {
    let error = parse_hook_output("A=1\n\nnot a pair\nB=2\n").unwrap_err();
    assert_eq!(error, HookError::MissingEquals { line: 3 });
}

#[test]
fn a_key_starting_airspace_underscore_is_an_error() {
    let error = parse_hook_output("A=1\nAIRSPACE_PORT_BASE=1\n").unwrap_err();
    assert_eq!(
        error,
        HookError::ReservedKey {
            line: 2,
            key: "AIRSPACE_PORT_BASE".into()
        }
    );
}

#[test]
fn the_reserved_prefix_is_exactly_airspace_underscore() {
    let env =
        parse_hook_output("AIRSPACE=1\nAIRSPACED_X=2\nairspace_y=3\nMY_AIRSPACE_Z=4\n").unwrap();
    assert_eq!(
        env,
        pairs(&[
            ("AIRSPACE", "1"),
            ("AIRSPACED_X", "2"),
            ("airspace_y", "3"),
            ("MY_AIRSPACE_Z", "4"),
        ])
    );
}

#[test]
fn an_indented_reserved_key_is_not_a_comment_and_not_reserved_but_a_plain_key() {
    let env = parse_hook_output(" AIRSPACE_X=1\n").unwrap();
    assert_eq!(env, pairs(&[(" AIRSPACE_X", "1")]));
}

#[test]
fn a_reserved_key_inside_a_comment_is_ignored() {
    assert_eq!(parse_hook_output("# AIRSPACE_X=1\n").unwrap(), pairs(&[]));
}

#[test]
fn an_empty_key_is_an_error() {
    assert_eq!(
        parse_hook_output("=value\n").unwrap_err(),
        HookError::EmptyKey { line: 1 }
    );
}

#[test]
fn the_first_bad_line_wins() {
    let error = parse_hook_output("oops\nAIRSPACE_X=1\n").unwrap_err();
    assert_eq!(error, HookError::MissingEquals { line: 1 });
}

#[test]
fn the_bytes_a_setup_left_in_its_slot_are_read_as_its_exports() {
    for (exit_code, stdout, expected) in [
        (
            Some(0),
            &b"DB_URL=mysql://h/db\nDB_NAME=app_1\n"[..],
            Ok(pairs(&[("DB_URL", "mysql://h/db"), ("DB_NAME", "app_1")])),
        ),
        (Some(0), b"", Ok(pairs(&[]))),
        (Some(0), b"A=\xff\n", Err(HookError::Unreadable)),
        (
            Some(3),
            b"A=1\n",
            Err(HookError::Failed { exit_code: Some(3) }),
        ),
        (None, b"A=1\n", Err(HookError::Failed { exit_code: None })),
    ] {
        let output = HookOutput {
            exit_code,
            stdout: stdout.to_vec(),
        };
        assert_eq!(output.into_env(), expected);
    }
}

#[test]
fn a_hook_that_names_the_gate_folder_is_refused() {
    for (setup, teardown) in [
        ("create.sh {gatedir}", "drop.sh {name}"),
        ("create.sh {name}", "drop.sh {gatedir}"),
    ] {
        let mut pools = Pools::new(Duration::from_secs(600));
        let hook = Hook {
            setup: setup.into(),
            teardown: Some(teardown.into()),
            pool: 1,
        };
        let error = pools
            .acquire(
                "/work/app",
                "mysql",
                &hook,
                &JobId("j-1".into()),
                &BTreeMap::new(),
            )
            .unwrap_err();
        assert_eq!(
            error,
            HookError::Template {
                message: "resource mysql: gatedir: {gatedir} is only available to gate steps"
                    .into()
            }
        );
        assert_eq!(pools.records(), []);
    }
}
