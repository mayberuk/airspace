use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

const CATALOG: &str = "catalog fixture.json";
const ENTRIES: [(&str, Option<&str>); 14] = [
    ("dp-only-1", None),
    ("dp-only-2", None),
    ("dp-only-3", None),
    ("dp-only-4", None),
    ("dp-only-5", None),
    ("dp-only-6", None),
    ("dp-only-7", None),
    ("dp-only-8", None),
    ("real-delay", Some("sleep-sync")),
    ("fixed-port", Some("fixed-port")),
    ("fixed-tmp-path", Some("fixed-tmp-path")),
    ("shared-db-name", Some("shared-db-name")),
    ("global-env-mutation", Some("global-env-mutation")),
    ("global-chdir", Some("global-chdir")),
];

fn catalog(version: u32, remove: &[&str], extra: &[(&str, Option<&str>)]) -> String {
    let rules = ENTRIES
        .iter()
        .filter(|(id, _)| !remove.contains(id))
        .chain(extra)
        .map(|(id, airspace)| {
            let airspace = airspace.map_or_else(|| "null".to_owned(), |id| format!("\"{id}\""));
            format!(
                r#"{{"id":"{id}","severity":"warning","languages":["go"],"engine":"fixture","airspace":{airspace}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"version":{version},"rules":[{rules}]}}"#)
}

fn drift_command(dir: &Path) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("catalog-drift.sh"))
        .current_dir(dir)
        .env("AIRSPACE_STATE_DIR", dir.join("state"))
        .env("AIRSPACE_SOCKET", dir.join("airspace.sock"))
        .env("AIRSPACE_CONFIG", dir.join("machine.toml"));
    command
}

fn check_catalog(input: &str) -> Output {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join(CATALOG), input).unwrap();
    drift_command(dir.path()).arg(CATALOG).output().unwrap()
}

fn assert_verdict(output: Output, code: i32, expected: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}

fn assert_check_error(output: Output, cause: &str) {
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(cause), "expected {cause:?} in {stderr:?}");
}

#[test]
fn matching_catalog_reports_the_rule_count_from_another_directory() {
    assert_verdict(
        check_catalog(&catalog(1, &[], &[])),
        0,
        "6 rule ids match the catalog\n",
    );
}

#[test]
fn each_kind_of_drift_names_the_affected_ids() {
    type DriftCase<'a> = (&'a [&'a str], &'a [(&'a str, Option<&'a str>)], &'a str);
    let cases: &[DriftCase<'_>] = &[
        (&["fixed-port"], &[], "missing: fixed-port\n"),
        (
            &[],
            &[("another-chdir", Some("global-chdir"))],
            "duplicate: global-chdir (dp ids: global-chdir, another-chdir)\n",
        ),
        (
            &[],
            &[("new-dp-rule", Some("new-rule"))],
            "unknown: new-rule (dp id: new-dp-rule)\n",
        ),
        (
            &["fixed-port", "fixed-tmp-path"],
            &[
                ("a-chdir", Some("global-chdir")),
                ("z-chdir", Some("global-chdir")),
                ("z-dp-rule", Some("z-rule")),
                ("a-dp-rule", Some("a-rule")),
            ],
            concat!(
                "duplicate: global-chdir (dp ids: global-chdir, a-chdir, z-chdir)\n",
                "missing: fixed-port\n",
                "missing: fixed-tmp-path\n",
                "unknown: a-rule (dp id: a-dp-rule)\n",
                "unknown: z-rule (dp id: z-dp-rule)\n",
            ),
        ),
    ];
    for (remove, extra, expected) in cases {
        assert_verdict(check_catalog(&catalog(1, remove, extra)), 1, expected);
    }
}

#[test]
fn invalid_catalogs_fail_without_a_verdict() {
    for (input, cause) in [
        (catalog(2, &[], &[]), "catalog version must be 1"),
        (r#"{"rules":[]}"#.to_owned(), "catalog version must be 1"),
        (
            r#"{"version":1}"#.to_owned(),
            "catalog rules must be an array",
        ),
        (
            r#"{"version":1,"rules":{}}"#.to_owned(),
            "catalog rules must be an array",
        ),
        ("not JSON".to_owned(), "parse error"),
        (String::new(), "expected one JSON object"),
        (
            format!("{}\n{}", catalog(1, &[], &[]), catalog(1, &[], &[])),
            "expected one JSON object",
        ),
    ] {
        assert_check_error(check_catalog(&input), cause);
    }
}

#[test]
fn unusable_catalog_paths_fail_without_a_verdict() {
    let dir = TempDir::new().unwrap();
    for path in ["missing.json", "."] {
        let output = drift_command(dir.path()).arg(path).output().unwrap();
        assert_check_error(output, &format!("not a readable regular file: {path}"));
    }

    let path = dir.path().join(CATALOG);
    fs::write(&path, catalog(1, &[], &[])).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if let Err(error) = fs::File::open(&path) {
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let output = drift_command(dir.path()).arg(CATALOG).output().unwrap();
        assert_check_error(output, &format!("not a readable regular file: {CATALOG}"));
    }
}

#[test]
fn wrong_argument_count_fails_without_a_verdict() {
    let dir = TempDir::new().unwrap();
    for args in [&[][..], &[CATALOG, "extra.json"][..]] {
        let output = drift_command(dir.path()).args(args).output().unwrap();
        assert_check_error(output, "usage: catalog-drift.sh <catalog.json>");
    }
}

#[test]
fn missing_jq_fails_even_with_no_other_tools_on_path() {
    let dir = TempDir::new().unwrap();
    let empty_path = dir.path().join("empty-path");
    fs::create_dir(&empty_path).unwrap();
    fs::write(dir.path().join(CATALOG), catalog(1, &[], &[])).unwrap();
    let output = drift_command(dir.path())
        .arg(CATALOG)
        .env("PATH", empty_path)
        .output()
        .unwrap();
    assert_check_error(output, "jq is required");
}
