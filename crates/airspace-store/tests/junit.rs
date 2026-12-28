use std::collections::BTreeMap;
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use airspace_store::{StoreError, read_junit};

const DIR: &str = "/work/repo";

fn read(report: &str, units: &[&str]) -> Result<BTreeMap<String, Duration>, StoreError> {
    let units: Vec<String> = units.iter().map(|&unit| unit.to_owned()).collect();
    // A tiny buffer, so that every tag arrives in pieces.
    read_junit(
        BufReader::with_capacity(7, report.as_bytes()),
        &units,
        Path::new(DIR),
    )
}

fn times(expected: &[(&str, u64)]) -> BTreeMap<String, Duration> {
    expected
        .iter()
        .map(|&(unit, ms)| (unit.to_owned(), Duration::from_millis(ms)))
        .collect()
}

const PYTEST: &str = r#"<?xml version="1.0" encoding="utf-8"?><testsuites name="pytest tests"><testsuite name="pytest" errors="0" failures="1" skipped="0" tests="4" time="40.000" timestamp="2026-12-27T10:00:00" hostname="h"><testcase classname="testing.test_debugging" name="test_one" time="30.000"><failure message="assert 1 == 2">def test_one():
&gt;       assert 1 == 2 &amp;&#10;</failure></testcase><testcase classname="testing.test_debugging.TestPDB" name="test_two" time="5.500" /><testcase classname="testing.test_debugging.TestPDB" name="test_three" time="0.500"><system-out><![CDATA[<not a tag>]]></system-out></testcase><testcase classname="testing.test_assertion" name="test_four" time="4.000" /></testsuite></testsuites>"#;

const JEST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="jest tests" tests="3" failures="0" errors="0" time="1.75">
  <testsuite name="sum" errors="0" failures="0" skipped="0" timestamp="2026-12-27T10:00:00" time="1.5" tests="2">
    <testcase classname="sum adds numbers" name="sum adds numbers" time="1.25" file="src/sum.test.js">
    </testcase>
    <testcase classname="sum adds zero" name="sum adds zero" time="0.25" file="/work/repo/src/sum.test.js">
    </testcase>
  </testsuite>
  <testsuite name="product" errors="0" failures="0" skipped="0" time="0.25" tests="1" file="./src/product.test.js">
    <testcase classname="product multiplies" name="product multiplies" time="0.25">
    </testcase>
  </testsuite>
</testsuites>
"#;

const VITEST: &str = r#"<?xml version="1.0" encoding="UTF-8" ?>
<testsuites name="vitest tests" tests="3" failures="0" errors="0" time="0.9">
    <testsuite name="__tests__/first.test.ts" timestamp="2026-12-27T10:00:00.000Z" hostname="h" tests="2" failures="0" errors="0" skipped="0" time="0.6">
        <testcase classname="__tests__/first.test.ts" name="first &gt; 2 + 2 should equal 4" time="0.4">
        </testcase>
        <testcase classname="__tests__/first.test.ts" name="first &gt; 4 - 2 should equal 2" time="0.2">
        </testcase>
    </testsuite>
    <testsuite name="__tests__/second.test.ts" tests="1" failures="0" errors="0" skipped="0" time="0.3">
        <testcase classname="__tests__/second.test.ts" name="second &gt; 1 + 1" time="0.3">
        </testcase>
    </testsuite>
</testsuites>
"#;

const GO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2">
	<testsuite name="example.com/mod/calc" tests="2" failures="0" errors="0" id="0" hostname="h" time="1.750" timestamp="2026-12-27T10:00:00Z">
		<testcase name="TestAdd" classname="example.com/mod/calc" time="1.500"></testcase>
		<testcase name="TestSub" classname="example.com/mod/calc" time="0.250"></testcase>
	</testsuite>
</testsuites>
"#;

#[test]
fn each_runner_report_sums_the_time_of_every_named_unit() {
    type Row<'a> = (&'a str, &'a str, &'a [&'a str], &'a [(&'a str, u64)]);
    let rows: [Row; 6] = [
        (
            "pytest's dotted classname",
            PYTEST,
            &["testing/test_debugging.py"],
            &[("testing/test_debugging.py", 36_000)],
        ),
        (
            "jest-junit's file on the test or its suite, relative or absolute",
            JEST,
            &["src/sum.test.js", "src/product.test.js"],
            &[("src/sum.test.js", 1_500), ("src/product.test.js", 250)],
        ),
        (
            "vitest's suite name and classname",
            VITEST,
            &["__tests__/first.test.ts", "__tests__/second.test.ts"],
            &[
                ("__tests__/first.test.ts", 600),
                ("__tests__/second.test.ts", 300),
            ],
        ),
        (
            "go-junit-report's import path",
            GO,
            &["example.com/mod/calc"],
            &[("example.com/mod/calc", 1_750)],
        ),
        (
            "go-junit-report names no file",
            GO,
            &["calc/add_test.go", "./calc"],
            &[],
        ),
        (
            "no test matches",
            PYTEST,
            &["testing/test_other.py", "testing/test_debug.py"],
            &[],
        ),
    ];
    for (name, report, units, expected) in rows {
        assert_eq!(read(report, units).unwrap(), times(expected), "{name}");
    }
}

#[test]
fn the_three_places_a_report_names_a_file_reach_the_same_unit() {
    let rows = [
        r#"<testsuite><testcase file="tests/test_y.py" time="2"/></testsuite>"#,
        r#"<testsuite file="tests/test_y.py"><testcase time="2"/></testsuite>"#,
        r#"<testsuite name="tests/test_y.py"><testcase time="2"/></testsuite>"#,
        r#"<testsuite><testcase classname="tests/test_y.py" time="2"/></testsuite>"#,
        r#"<testsuite><testcase classname="tests.test_y" time="2"/></testsuite>"#,
        r#"<testsuite><testcase classname="tests.test_y.TestK" time="2"/></testsuite>"#,
    ];
    for report in rows {
        assert_eq!(
            read(report, &["tests/test_y.py"]).unwrap(),
            times(&[("tests/test_y.py", 2_000)]),
            "{report}"
        );
    }
}

#[test]
fn the_first_kind_of_match_and_then_the_longest_one_wins() {
    let units = ["a/x.py", "b/y.py", "tests.py", "tests/a.py", "tests/a/b.py"];
    let rows = [
        (
            r#"<testsuite name="b/y.py"><testcase file="a/x.py" classname="tests.a" time="1"/></testsuite>"#,
            "a/x.py",
        ),
        (
            r#"<testsuite name="a/x.py"><testcase classname="b.y" time="1"/></testsuite>"#,
            "a/x.py",
        ),
        (
            r#"<testsuite file="b/y.py"><testcase file="a/x.py" time="1"/></testsuite>"#,
            "a/x.py",
        ),
        (
            r#"<testsuite name="tests/a.py"><testcase classname="tests/a/b.py" time="1"/></testsuite>"#,
            "tests/a/b.py",
        ),
        (
            r#"<testsuite><testcase classname="tests.a.b.TestK" time="1"/></testsuite>"#,
            "tests/a/b.py",
        ),
        (
            r#"<testsuite><testcase classname="tests.ab" time="1"/></testsuite>"#,
            "tests.py",
        ),
    ];
    for (report, unit) in rows {
        assert_eq!(
            read(report, &units).unwrap(),
            times(&[(unit, 1_000)]),
            "{report}"
        );
    }
}

#[test]
fn an_absolute_path_matches_through_a_symlinked_dir() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let real = real.canonicalize().unwrap();
    let report = format!(
        r#"<testsuite><testcase file="{}/a.py" time="1"/></testsuite>"#,
        real.display()
    );
    assert_eq!(
        read_junit(report.as_bytes(), &["a.py".to_owned()], &link).unwrap(),
        times(&[("a.py", 1_000)])
    );
}

#[test]
fn attribute_entities_are_read_and_a_test_without_a_time_adds_no_file() {
    let report =
        r#"<testsuite><testcase file="a&amp;b.py" time="1"/><testcase file="c.py"/></testsuite>"#;
    assert_eq!(
        read(report, &["a&b.py", "c.py"]).unwrap(),
        times(&[("a&b.py", 1_000)])
    );
}

#[test]
fn a_report_that_is_cut_off_or_is_not_xml_gives_an_error() {
    let whole =
        r#"<testsuites><testsuite><testcase classname="a" time="1"/></testsuite></testsuites>"#;
    assert_eq!(read(whole, &["a.py"]).unwrap(), times(&[("a.py", 1_000)]));
    for end in 0..whole.len() {
        assert!(
            matches!(read(&whole[..end], &["a.py"]), Err(StoreError::Report(_))),
            "cut at {end}: {}",
            &whole[..end]
        );
    }
    let rows = [
        "no tests ran",
        "<testsuite></testsuites>",
        "<testsuite/></testsuite>",
        "<testsuite/><testsuite/>",
        "<testsuite/>trailing",
        "<testsuite/><![CDATA[trailing]]>",
        "<testsuite>a & b</testsuite>",
        "<testsuite>&unknown;</testsuite>",
        r#"<testsuite name="&unknown;"/>"#,
        r"<testsuite><failure message=bare/></testsuite>",
        r#"<testsuite><testcase time="1" time="2"/></testsuite>"#,
        r#"<testsuite><testcase classname="a" time="soon"/></testsuite>"#,
        r#"<testsuite><testcase classname="a" time="-1"/></testsuite>"#,
        r#"<testsuite><testcase classname="a" time="NaN"/></testsuite>"#,
    ];
    for report in rows {
        assert!(
            matches!(read(report, &["a.py"]), Err(StoreError::Report(_))),
            "{report}"
        );
    }
}

#[test]
fn a_document_type_is_refused() {
    let rows = [
        r"<!DOCTYPE testsuite><testsuite/>",
        r"<!doctype testsuite><testsuite/>",
        r#"<?xml version="1.0"?><!DOCTYPE t [<!ENTITY x SYSTEM "file:///etc/hostname">]><testsuite><testcase classname="&x;" time="1"/></testsuite>"#,
    ];
    for report in rows {
        let error = read(report, &["a.py"]).unwrap_err();
        assert!(
            error.to_string().contains("document type"),
            "{report}: {error}"
        );
    }
}
