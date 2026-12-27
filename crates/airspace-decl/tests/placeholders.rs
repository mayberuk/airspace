use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use airspace_decl::{Substitution, render, shell_quote};
use proptest::prelude::*;

fn full() -> Substitution {
    Substitution {
        units: Some(vec!["a/x.test.ts".into(), "./pkg".into()]),
        shard: Some(3),
        shards: Some(7),
        threads: Some(4),
        port_base: Some(20_100),
        port_bases: BTreeMap::from([("db-ports".to_owned(), 21_000), ("web".to_owned(), 22_000)]),
        name: Some("airspace_g1_unit_3".into()),
        tmpdir: Some(PathBuf::from("/run/airspace/tmp/x")),
        gatedir: Some("/run/airspace/tmp/gate".into()),
        repo: Some(PathBuf::from("/home/me/repo")),
        seed: Some(u64::MAX),
    }
}

#[test]
fn every_placeholder_renders_its_value() {
    let rendered = render(
        "t {units} s={shard}/{shards} n={threads} p={port_base} d={port_base:db-ports} \
         w={port_base:web} name={name} tmp={tmpdir} gate={gatedir} repo={repo} seed={seed}",
        &full(),
    )
    .unwrap();
    assert_eq!(
        rendered,
        "t 'a/x.test.ts' './pkg' s=3/7 n=4 p=20100 d=21000 w=22000 name=airspace_g1_unit_3 \
         tmp=/run/airspace/tmp/x gate=/run/airspace/tmp/gate repo=/home/me/repo seed=18446744073709551615"
    );
}

#[test]
fn seed_renders_in_decimal() {
    let substitution = Substitution {
        seed: Some(0),
        ..Substitution::default()
    };
    assert_eq!(render("--seed={seed}", &substitution).unwrap(), "--seed=0");
    let substitution = Substitution {
        seed: Some(255),
        ..Substitution::default()
    };
    assert_eq!(render("{seed}", &substitution).unwrap(), "255");
}

#[test]
fn double_braces_are_literal() {
    let rendered = render("echo {{units}} {{{shard}}} }}{{", &full()).unwrap();
    assert_eq!(rendered, "echo {units} {3} }{");
}

#[test]
fn template_without_placeholders_is_unchanged() {
    assert_eq!(render("", &Substitution::default()).unwrap(), "");
    let text = "go test -run 'TestA$' ./...";
    assert_eq!(render(text, &Substitution::default()).unwrap(), text);
}

#[test]
fn units_are_quoted_one_word_each() {
    let substitution = Substitution {
        units: Some(vec![
            "it's here".into(),
            "$HOME".into(),
            String::new(),
            "a b".into(),
        ]),
        ..Substitution::default()
    };
    assert_eq!(
        render("{units}", &substitution).unwrap(),
        r"'it'\''s here' '$HOME' '' 'a b'"
    );
}

#[test]
fn empty_unit_list_renders_nothing() {
    let substitution = Substitution {
        units: Some(Vec::new()),
        ..Substitution::default()
    };
    assert_eq!(render("run {units}.", &substitution).unwrap(), "run .");
}

#[test]
fn shell_quote_escapes_single_quotes() {
    assert_eq!(shell_quote("plain"), "'plain'");
    assert_eq!(shell_quote("''"), r"''\'''\'''");
}

#[test]
fn unknown_placeholder_is_an_error() {
    let error = render("go test {unit}", &full()).unwrap_err();
    assert!(error.message.contains("{unit}"), "{error}");
    assert!(
        error.message.contains(
            "(known: units, shard, shards, threads, port_base, port_base:<resource>, name, \
             tmpdir, gatedir, repo, seed)"
        ),
        "{error}"
    );
    assert!(render("{port_base:}", &full()).is_err());
    assert!(render("{ units }", &full()).is_err());
}

#[test]
fn unbalanced_braces_are_errors() {
    assert!(render("echo {units", &full()).is_err());
    assert!(render("echo }", &full()).is_err());
    assert!(render("echo {a{units}", &full()).is_err());
}

#[test]
fn placeholder_without_a_value_names_it() {
    let error = render("go test {units}", &Substitution::default()).unwrap_err();
    assert_eq!(error.key, "units");
    let error = render("{port_base:other}", &full()).unwrap_err();
    assert_eq!(error.key, "port_base:other");
    for field in [
        "shard",
        "shards",
        "threads",
        "port_base",
        "name",
        "tmpdir",
        "repo",
        "seed",
    ] {
        let error = render(&format!("{{{field}}}"), &Substitution::default()).unwrap_err();
        assert_eq!(error.key, field);
    }
}

#[test]
fn a_gate_folder_outside_a_gate_step_is_refused_by_name() {
    let error = render("cp out {gatedir}/out", &Substitution::default()).unwrap_err();
    assert_eq!(error.key, "gatedir");
    assert_eq!(error.message, "{gatedir} is only available to gate steps");
}

// The words a real POSIX shell splits `{units}` into, one NUL-terminated argument each.
fn shell_words(units: &[String]) -> Vec<String> {
    let substitution = Substitution {
        units: Some(units.to_vec()),
        ..Substitution::default()
    };
    let script = render(r"printf '%s\0' {units}", &substitution).unwrap();
    let output = Command::new("/bin/sh")
        .args(["-c", &script])
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success(), "{script}");
    let mut words: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .split('\0')
        .map(str::to_owned)
        .collect();
    assert_eq!(words.pop().as_deref(), Some(""), "output ends with NUL");
    words
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn any_unit_name_is_exactly_one_shell_word(
        units in prop::collection::vec("[^\u{0}]{0,24}", 1..4),
    ) {
        prop_assert_eq!(shell_words(&units), units);
    }
}

#[test]
fn quoting_survives_shell_metacharacters() {
    let units: Vec<String> = [
        "'", "\\", "a'b'c", "$(id)", "`x`", "*", "\n", " ", "\"q\"", "!",
    ]
    .iter()
    .map(|&unit| unit.to_owned())
    .collect();
    assert_eq!(shell_words(&units), units);
}
