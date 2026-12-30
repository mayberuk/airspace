use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_decl::{
    DeclError, LintGate, REPO_FILE, RepoDecl, ResourceDecl, Shards, UnitPattern, load_repo,
};
use airspace_model::{Amounts, Guard, ThreadRange};
use tempfile::TempDir;

const EXAMPLE: &str = r#"version = 1                       # required

[defaults]                        # optional, repo-specific values only
timeout = "30m"                   # per shard attempt
threads = 1                       # number or "A..B"
shard_target = "60s"
guard = "write"                   # write | report | off

[resources.mysql]                 # name: [a-z0-9][a-z0-9-]{0,31}
setup    = "scripts/airspace/mysql-create.sh {name}"   # prints KEY=VALUE lines
teardown = "scripts/airspace/mysql-drop.sh {name}"
pool     = 4                      # most instances alive at once; default 1

[resources.e2e-ports]
ports = 20                        # a block of N free TCP ports per lease

[resources.shared-db]
capacity = 2                      # fallback: at most N concurrent users, no isolation; 1 = exclusive

[steps.install]
run = "bun install"

[steps.vet]
run = "go vet ./..."

[steps.typecheck]
run = "bun run typecheck"
needs = ["install"]

[steps.integration]
run = "go test {units}"
units = ["go:./..."]
uses = ["shared-db"]
shards = 4

[steps.e2e]
run = "bun run e2e --shard {shard}/{shards}"
uses = ["e2e-ports"]
shards = "2..8"

[steps.unit]                      # id: [a-z0-9][a-z0-9_-]{0,63}
run     = "bun test --timeout 30000 {units}"   # required; run by /bin/sh -c in dir
needs   = ["install"]
units   = ["scripts/**/*.test.ts", "go:./plugins/dispatch/dp/..."]
uses    = ["mysql", "e2e-ports"]
threads = "2..6"                  # per shard; the scheduler picks from measured idle
mem     = "2GiB"                  # optional prior for the memory estimate
env     = { WEBAPP_E2E_PORT_BASE = "{port_base}" }
dir     = "."                     # relative to the repo root
timeout = "20m"
shards  = "auto"                  # "auto", N, or "A..B"
rerunnable = true                 # may be stopped and re-run under pressure

[gates]
unit  = ["vet", "unit"]
final = ["typecheck", "unit", "integration", "e2e"]

[lint]
gate  = "report"                  # report | fail
allow = ["fixed-tmp-path"]        # rules switched off for this repo
"#;

fn write_repo(text: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(REPO_FILE), text).unwrap();
    dir
}

fn load(text: &str) -> (TempDir, Result<RepoDecl, DeclError>) {
    let dir = write_repo(text);
    let result = load_repo(dir.path()).map(|decl| decl.expect("airspace.toml was written"));
    (dir, result)
}

fn parsed(text: &str) -> RepoDecl {
    load(text).1.unwrap()
}

fn line_of(text: &str, needle: &str) -> usize {
    text.lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not in fixture"))
        + 1
}

fn expect_error(text: &str, line_needle: &str, key: &str) -> DeclError {
    let (dir, result) = load(text);
    let error = result.expect_err("declaration must be rejected");
    assert_eq!(error.file, dir.path().join(REPO_FILE), "{error}");
    assert_eq!(error.line, Some(line_of(text, line_needle)), "{error}");
    assert_eq!(error.key, key, "{error}");
    error
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|&item| item.to_owned()).collect()
}

#[test]
fn contracts_example_parses_every_declared_setting() {
    let decl = parsed(EXAMPLE);

    assert_eq!(decl.defaults.timeout, Some(Duration::from_secs(30 * 60)));
    assert_eq!(decl.defaults.threads, Some(ThreadRange { min: 1, max: 1 }));
    assert_eq!(decl.defaults.shard_target, Some(Duration::from_secs(60)));
    assert_eq!(decl.defaults.guard, Some(Guard::Write));

    let expected_resources: BTreeMap<String, ResourceDecl> = [
        (
            "mysql".to_owned(),
            ResourceDecl::Hooked {
                setup: "scripts/airspace/mysql-create.sh {name}".into(),
                teardown: Some("scripts/airspace/mysql-drop.sh {name}".into()),
                pool: 4,
            },
        ),
        ("e2e-ports".to_owned(), ResourceDecl::Ports { count: 20 }),
        ("shared-db".to_owned(), ResourceDecl::Capacity { limit: 2 }),
    ]
    .into();
    assert_eq!(decl.resources, expected_resources);

    let unit = &decl.steps["unit"];
    assert_eq!(unit.id, "unit");
    assert_eq!(unit.run, "bun test --timeout 30000 {units}");
    assert_eq!(unit.needs, strings(&["install"]));
    assert_eq!(
        unit.units,
        vec![
            UnitPattern {
                pattern: "scripts/**/*.test.ts".into(),
                line: line_of(EXAMPLE, "units   = ["),
            },
            UnitPattern {
                pattern: "go:./plugins/dispatch/dp/...".into(),
                line: line_of(EXAMPLE, "units   = ["),
            },
        ]
    );
    assert_eq!(unit.uses, strings(&["mysql", "e2e-ports"]));
    assert_eq!(unit.threads, Some(ThreadRange { min: 2, max: 6 }));
    assert_eq!(unit.mem, Some(2 * 1024 * 1024 * 1024));
    assert_eq!(
        (unit.request, unit.limit),
        (
            Amounts {
                cpu: None,
                memory: Some(2 * 1024 * 1024 * 1024)
            },
            Amounts::default()
        )
    );
    assert_eq!(
        unit.env,
        BTreeMap::from([("WEBAPP_E2E_PORT_BASE".to_owned(), "{port_base}".to_owned())])
    );
    assert_eq!(unit.dir, PathBuf::from("."));
    assert_eq!(unit.timeout, Some(Duration::from_secs(20 * 60)));
    assert_eq!(unit.shards, Shards::Auto);
    assert!(unit.rerunnable);

    assert_eq!(
        decl.steps["integration"].shards,
        Shards::Range { min: 4, max: 4 }
    );
    assert_eq!(decl.steps["e2e"].shards, Shards::Range { min: 2, max: 8 });
    let install = &decl.steps["install"];
    assert_eq!(install.dir, PathBuf::from("."));
    assert_eq!(install.shards, Shards::Auto);
    assert!(!install.rerunnable);
    assert!(install.units.is_empty() && install.needs.is_empty() && install.env.is_empty());
    assert_eq!(install.threads, None);

    assert_eq!(
        decl.gates,
        BTreeMap::from([
            ("unit".to_owned(), strings(&["vet", "unit"])),
            (
                "final".to_owned(),
                strings(&["typecheck", "unit", "integration", "e2e"])
            ),
        ])
    );
    assert_eq!(decl.lint.gate, LintGate::Report);
    assert_eq!(decl.lint.allow, strings(&["fixed-tmp-path"]));
}

#[test]
fn absent_declaration_loads_as_none() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(load_repo(dir.path()).unwrap(), None);
}

#[test]
fn minimal_declaration_takes_defaults() {
    let decl = parsed("version = 1\n");
    assert!(decl.steps.is_empty() && decl.resources.is_empty() && decl.gates.is_empty());
    assert_eq!(decl.defaults.guard, None);
    assert_eq!(decl.lint.gate, LintGate::Report);
}

#[test]
fn threads_and_sizes_accept_each_documented_form() {
    let decl = parsed(
        "version = 1\n[defaults]\nthreads = \"3..5\"\nguard = \"off\"\n\
         [steps.a]\nrun = \"x\"\nthreads = 4\nmem = 1024\n\
         [steps.b]\nrun = \"x\"\nthreads = \"2\"\nmem = \"1.5GiB\"\n\
         [lint]\ngate = \"fail\"\n",
    );
    assert_eq!(decl.defaults.threads, Some(ThreadRange { min: 3, max: 5 }));
    assert_eq!(decl.defaults.guard, Some(Guard::Off));
    assert_eq!(
        decl.steps["a"].threads,
        Some(ThreadRange { min: 4, max: 4 })
    );
    assert_eq!(decl.steps["a"].mem, Some(1024));
    assert_eq!(decl.steps["a"].request.memory, Some(1024));
    assert_eq!(
        decl.steps["b"].threads,
        Some(ThreadRange { min: 2, max: 2 })
    );
    assert_eq!(decl.steps["b"].mem, Some(1_610_612_736));
    assert_eq!(decl.steps["b"].request.memory, Some(1_610_612_736));
    assert_eq!(decl.lint.gate, LintGate::Fail);
}

#[test]
fn a_step_states_what_it_normally_uses_and_the_most_it_may_use() {
    const MIB: u64 = 1 << 20;
    let amounts = |cpu, memory| Amounts { cpu, memory };
    for (lines, request, limit) in [
        (
            "request = { cpu = 0.5, memory = \"400MiB\" }\nlimit = { cpu = 4, memory = \"2Gi\" }",
            amounts(Some(0.5), Some(400 * MIB)),
            amounts(Some(4.0), Some(2048 * MIB)),
        ),
        (
            "mem = \"1GiB\"\nrequest = { cpu = 2 }\nlimit = { cpu = 2, memory = \"1GiB\" }",
            amounts(Some(2.0), Some(1024 * MIB)),
            amounts(Some(2.0), Some(1024 * MIB)),
        ),
        (
            "limit = { memory = 1048576 }",
            Amounts::default(),
            amounts(None, Some(MIB)),
        ),
        ("request = {}", Amounts::default(), Amounts::default()),
    ] {
        let decl = parsed(&format!("version = 1\n[steps.a]\nrun = \"x\"\n{lines}\n"));
        let step = &decl.steps["a"];
        assert_eq!((step.request, step.limit), (request, limit), "{lines}");
    }
}

#[test]
fn a_step_that_contradicts_itself_is_refused_with_the_line_and_both_values() {
    for (lines, line, key, message) in [
        (
            "request = { memory = \"1GiB\" }\nmem = \"1GiB\"",
            "mem = \"1GiB\"",
            "mem",
            "mem and request.memory are the same setting; state only one of them",
        ),
        (
            "request = { cpu = 4 }\nlimit = { cpu = 3.5 }",
            "limit =",
            "limit.cpu",
            "the limit of 3.5 CPUs is below the request of 4 CPUs",
        ),
        (
            "request = { memory = \"2GiB\" }\nlimit = { memory = \"512MiB\" }",
            "limit =",
            "limit.memory",
            "the limit of 512MiB is below the request of 2GiB",
        ),
        (
            "mem = \"2GiB\"\nlimit = { memory = \"1GiB\" }",
            "limit =",
            "limit.memory",
            "the limit of 1GiB is below the request of 2GiB",
        ),
        (
            "limit = { memory = 0 }",
            "limit =",
            "limit.memory",
            "a memory limit must be above 0",
        ),
        (
            "request = { memory = \"400m\" }",
            "request =",
            "request.memory",
            "400m means 0.4 bytes in Kubernetes; write 400MiB",
        ),
        (
            "limit = { cpu = 0 }",
            "limit =",
            "limit.cpu",
            "cpu must be a number of CPUs above 0",
        ),
        (
            "request = { cpu = nan }",
            "request =",
            "request.cpu",
            "cpu must be a number of CPUs above 0",
        ),
    ] {
        let text = format!("version = 1\n[steps.a]\nrun = \"x\"\n{lines}\n");
        let found = text.lines().position(|row| row.starts_with(line)).unwrap() + 1;
        let error = load(&text).1.unwrap_err();
        assert_eq!(
            (error.line, error.key.as_str(), error.message.as_str()),
            (Some(found), format!("steps.a.{key}").as_str(), message)
        );
    }
}

#[test]
fn version_is_required_and_must_be_one() {
    let error = load("[steps.a]\nrun = \"x\"\n").1.unwrap_err();
    assert_eq!(error.key, "version");

    expect_error("version = 2\n", "version = 2", "version");
}

#[test]
fn threads_range_rejects_zero_and_reversed_bounds() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nthreads = \"6..2\"\n";
    expect_error(text, "threads =", "steps.a.threads");
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nthreads = 0\n";
    expect_error(text, "threads =", "steps.a.threads");
}

#[test]
fn shards_rejects_zero() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nshards = 0\n";
    expect_error(text, "shards =", "steps.a.shards");
}

#[test]
fn setup_with_ports_names_the_ports_key() {
    let text = "version = 1\n\n[resources.db]\nsetup = \"make-db {name}\"\nports = 3\n";
    let error = expect_error(text, "ports = 3", "resources.db.ports");
    assert!(error.message.contains("setup"), "{error}");
}

#[test]
fn setup_with_capacity_names_the_capacity_key() {
    let text = "version = 1\n[resources.db]\nsetup = \"s\"\nteardown = \"t\"\ncapacity = 1\n";
    expect_error(text, "capacity = 1", "resources.db.capacity");
}

#[test]
fn ports_with_capacity_names_the_capacity_key() {
    let text = "version = 1\n[resources.db]\nports = 2\ncapacity = 1\n";
    expect_error(text, "capacity = 1", "resources.db.capacity");
}

#[test]
fn pool_with_ports_counts_as_a_hooked_resource() {
    let text = "version = 1\n[resources.db]\npool = 2\nports = 2\n";
    expect_error(text, "ports = 2", "resources.db.ports");
}

#[test]
fn teardown_without_setup_is_rejected() {
    let text = "version = 1\n[resources.db]\nteardown = \"t\"\n";
    expect_error(text, "teardown =", "resources.db.teardown");
}

#[test]
fn resource_with_no_kind_is_rejected() {
    let text = "version = 1\n[resources.db]\n";
    expect_error(text, "[resources.db]", "resources.db");
}

#[test]
fn zero_pool_ports_and_capacity_are_rejected() {
    let text = "version = 1\n[resources.db]\nsetup = \"s\"\npool = 0\n";
    expect_error(text, "pool = 0", "resources.db.pool");
    let text = "version = 1\n[resources.db]\nports = 0\n";
    expect_error(text, "ports = 0", "resources.db.ports");
    let text = "version = 1\n[resources.db]\ncapacity = 0\n";
    expect_error(text, "capacity = 0", "resources.db.capacity");
}

#[test]
fn hooked_resource_pool_defaults_to_one() {
    let decl = parsed("version = 1\n[resources.db]\nsetup = \"s\"\n");
    assert_eq!(
        decl.resources["db"],
        ResourceDecl::Hooked {
            setup: "s".into(),
            teardown: None,
            pool: 1
        }
    );
}

#[test]
fn unknown_need_names_the_needs_key_and_its_line() {
    let text = "version = 1\n\n[steps.unit]\nrun = \"x\"\nneeds = [\n  \"install\",\n  \"missing\",\n]\n\n[steps.install]\nrun = \"y\"\n";
    let error = expect_error(text, "\"missing\"", "steps.unit.needs");
    assert!(error.message.contains("missing"), "{error}");
}

#[test]
fn self_need_is_a_cycle() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nneeds = [\"a\"]\n";
    let error = expect_error(text, "needs = [\"a\"]", "steps.a.needs");
    assert!(error.message.contains("cycle"), "{error}");
}

#[test]
fn two_step_cycle_is_rejected() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nneeds = [\"b\"]\n[steps.b]\nrun = \"x\"\nneeds = [\"a\"]\n";
    let error = expect_error(text, "needs = [\"a\"]", "steps.b.needs");
    assert!(error.message.contains("a -> b -> a"), "{error}");
}

#[test]
fn three_step_cycle_through_a_branch_is_rejected() {
    let text = "version = 1\n\
        [steps.a]\nrun = \"x\"\nneeds = [\"leaf\", \"b\"]\n\
        [steps.b]\nrun = \"x\"\nneeds = [\"c\"]\n\
        [steps.c]\nrun = \"x\"\nneeds = [\"a\"]\n\
        [steps.leaf]\nrun = \"x\"\n";
    let error = expect_error(text, "needs = [\"a\"]", "steps.c.needs");
    assert!(error.message.contains("a -> b -> c -> a"), "{error}");
}

#[test]
fn diamond_needs_are_not_a_cycle() {
    let decl = parsed(
        "version = 1\n\
         [steps.top]\nrun = \"x\"\nneeds = [\"left\", \"right\"]\n\
         [steps.left]\nrun = \"x\"\nneeds = [\"base\"]\n\
         [steps.right]\nrun = \"x\"\nneeds = [\"base\"]\n\
         [steps.base]\nrun = \"x\"\n",
    );
    assert_eq!(decl.steps.len(), 4);
}

#[test]
fn unknown_resource_in_uses_is_rejected() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nuses = [\"nope\"]\n";
    expect_error(text, "uses =", "steps.a.uses");
}

#[test]
fn gate_naming_an_unknown_step_is_rejected() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\n[gates]\nquick = [\"a\"]\nfull = [\"a\",\n  \"ghost\"]\n";
    expect_error(text, "\"ghost\"", "gates.full");
}

#[test]
fn unknown_keys_are_rejected_with_their_path() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nthread = 2\n";
    expect_error(text, "thread = 2", "steps.a.thread");
    let text = "version = 1\n[resources.db]\nports = 2\nshared = true\n";
    expect_error(text, "shared = true", "resources.db.shared");
    let text = "version = 1\nextra = 1\n";
    expect_error(text, "extra = 1", "extra");
}

#[test]
fn missing_run_names_the_run_key() {
    let text = "version = 1\n[steps.a]\nneeds = []\n";
    let (_dir, result) = load(text);
    assert_eq!(result.unwrap_err().key, "steps.a.run");
}

#[test]
fn unknown_placeholders_are_rejected_in_every_template() {
    let text = "version = 1\n[steps.a]\nrun = \"go test {unit}\"\n";
    let error = expect_error(text, "run =", "steps.a.run");
    assert!(error.message.contains("{unit}"), "{error}");

    let text = "version = 1\n[steps.a]\nrun = \"x\"\nenv = { A = \"{bogus}\" }\n";
    expect_error(text, "env =", "steps.a.env.A");

    let text = "version = 1\n[resources.db]\nsetup = \"mk {nam}\"\n";
    expect_error(text, "setup =", "resources.db.setup");

    let text = "version = 1\n[resources.db]\nsetup = \"mk {name}\"\nteardown = \"rm {seeds}\"\n";
    expect_error(text, "teardown =", "resources.db.teardown");
}

#[test]
fn units_placeholder_needs_declared_units() {
    let text = "version = 1\n[steps.a]\nrun = \"go test {units}\"\n";
    expect_error(text, "run =", "steps.a.run");
    parsed("version = 1\n[steps.a]\nrun = \"go test {units}\"\nunits = [\"*.go\"]\n");
}

#[test]
fn port_base_needs_a_ports_resource_in_uses() {
    let base = "version = 1\n[resources.p]\nports = 4\n[resources.q]\ncapacity = 1\n";
    let text = format!("{base}[steps.a]\nrun = \"serve {{port_base}}\"\nuses = [\"q\"]\n");
    expect_error(&text, "run =", "steps.a.run");
    let text = format!("{base}[steps.a]\nrun = \"serve {{port_base:q}}\"\nuses = [\"p\", \"q\"]\n");
    expect_error(&text, "run =", "steps.a.run");
    parsed(&format!(
        "{base}[steps.a]\nrun = \"serve {{port_base}} {{port_base:p}}\"\nuses = [\"q\", \"p\"]\n"
    ));
}

#[test]
fn unbalanced_braces_are_rejected() {
    let text = "version = 1\n[steps.a]\nrun = \"echo {name\"\n";
    expect_error(text, "run =", "steps.a.run");
    parsed("version = 1\n[steps.a]\nrun = \"echo {{literal}} {seed}\"\n");
}

#[test]
fn resource_names_follow_the_pattern() {
    let ok = format!("a{}", "b".repeat(31));
    parsed(&format!("version = 1\n[resources.{ok}]\nports = 1\n"));
    let long = format!("a{}", "b".repeat(32));
    let text = format!("version = 1\n[resources.{long}]\nports = 1\n");
    expect_error(&text, "[resources.", &format!("resources.{long}"));
    let text = "version = 1\n[resources.My_DB]\nports = 1\n";
    expect_error(text, "[resources.", "resources.My_DB");
    let text = "version = 1\n[resources.-db]\nports = 1\n";
    expect_error(text, "[resources.", "resources.-db");
}

#[test]
fn step_ids_follow_the_pattern() {
    let ok = format!("a{}", "_".repeat(63));
    parsed(&format!("version = 1\n[steps.{ok}]\nrun = \"x\"\n"));
    let long = format!("a{}", "b".repeat(64));
    let text = format!("version = 1\n[steps.{long}]\nrun = \"x\"\n");
    expect_error(&text, "[steps.", &format!("steps.{long}"));
    let text = "version = 1\n[steps._lint]\nrun = \"x\"\n";
    expect_error(text, "[steps.", "steps._lint");
}

#[test]
fn invalid_globs_and_empty_go_patterns_are_rejected() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nunits = [\"src/{a,b\"]\n";
    expect_error(text, "units =", "steps.a.units");
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nunits = [\"go:\"]\n";
    expect_error(text, "units =", "steps.a.units");
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nunits = [\"/etc/*.conf\"]\n";
    expect_error(text, "units =", "steps.a.units");
}

#[test]
fn report_is_a_step_template_inside_the_repository() {
    let step = "version = 1\n[steps.a]\nrun = 'test {units}'\nunits = ['*.case']\n";
    assert_eq!(parsed(step).steps["a"].report, None);
    let template = ".junit/{shard}-{shards}-{threads}-{seed}.xml";
    let decl = parsed(&format!("{step}report = '{template}'\n"));
    assert_eq!(decl.steps["a"].report.as_deref(), Some(template));
    for bad in [
        "",
        "../outside",
        "/outside",
        "a/../../escape",
        "{unknown}",
        "{port_base}",
    ] {
        expect_error(
            &format!("{step}report = '{bad}'\n"),
            "report =",
            "steps.a.report",
        );
    }
    expect_error(
        "version = 1\n[steps.a]\nrun = 'test'\nreport = '{units}'\n",
        "report =",
        "steps.a.report",
    );
}

#[test]
fn report_symlink_outside_the_repository_is_rejected_at_load() {
    let outside = tempfile::tempdir().unwrap();
    let report = outside.path().join("report.xml");
    std::fs::write(&report, "<testsuite/>").unwrap();
    for path in ["report.xml", "{repo}/tests/report.xml"] {
        let text =
            format!("version = 1\n[steps.a]\nrun = 'test'\ndir = 'tests'\nreport = '{path}'\n");
        let dir = write_repo(&text);
        let tests = dir.path().join("tests");
        std::fs::create_dir(&tests).unwrap();
        std::os::unix::fs::symlink(&report, tests.join("report.xml")).unwrap();
        let error = load_repo(dir.path()).expect_err("report points outside the repository");
        assert_eq!(error.key, "steps.a.report");
        assert_eq!(error.line, Some(line_of(&text, "report =")));
    }
}

#[test]
fn dir_must_stay_inside_the_repo() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\ndir = \"../elsewhere\"\n";
    expect_error(text, "dir =", "steps.a.dir");
    let text = "version = 1\n[steps.a]\nrun = \"x\"\ndir = \"/abs\"\n";
    expect_error(text, "dir =", "steps.a.dir");
    let decl = parsed("version = 1\n[steps.a]\nrun = \"x\"\ndir = \"web/app\"\n");
    assert_eq!(decl.steps["a"].dir, Path::new("web/app"));
}

#[test]
fn env_names_must_be_shell_names() {
    let text = "version = 1\n[steps.a]\nrun = \"x\"\nenv = { \"BAD-NAME\" = \"1\" }\n";
    expect_error(text, "env =", "steps.a.env.BAD-NAME");
}

#[test]
fn syntax_errors_carry_file_and_line() {
    let text = "version = 1\n[steps.a]\nrun = \"x\n";
    let (dir, result) = load(text);
    let error = result.unwrap_err();
    assert_eq!(error.file, dir.path().join(REPO_FILE));
    assert_eq!(error.line, Some(3), "{error}");
}

const GRAPH: &str = "version = 1\n\
    [steps.install]\nrun = \"i\"\n\
    [steps.codegen]\nrun = \"g\"\nneeds = [\"install\"]\n\
    [steps.vet]\nrun = \"v\"\n\
    [steps.unit]\nrun = \"u\"\nneeds = [\"codegen\"]\n\
    [steps.lint]\nrun = \"l\"\nneeds = [\"install\"]\n\
    [steps.e2e]\nrun = \"e\"\nneeds = [\"unit\", \"lint\"]\n\
    [gates]\nquick = [\"vet\", \"unit\"]\nfinal = [\"e2e\"]\ntwice = [\"vet\", \"vet\"]\n";

fn assert_needs_first(decl: &RepoDecl, order: &[String]) {
    for (index, step) in order.iter().enumerate() {
        for need in &decl.steps[step].needs {
            let at = order.iter().position(|id| id == need);
            assert!(
                at.is_some_and(|at| at < index),
                "{need} must precede {step} in {order:?}"
            );
        }
    }
}

#[test]
fn gate_includes_transitive_needs_before_their_dependents() {
    let decl = parsed(GRAPH);
    let order = decl.gate_steps("quick", &[]).unwrap();
    assert_eq!(order, strings(&["vet", "install", "codegen", "unit"]));
    assert_needs_first(&decl, &order);
}

#[test]
fn gate_runs_a_shared_need_once() {
    let decl = parsed(GRAPH);
    let order = decl.gate_steps("final", &[]).unwrap();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        strings(&["codegen", "e2e", "install", "lint", "unit"])
    );
    assert_needs_first(&decl, &order);
    assert_eq!(order.last().map(String::as_str), Some("e2e"));
}

#[test]
fn gate_listing_a_step_twice_runs_it_once() {
    let decl = parsed(GRAPH);
    assert_eq!(decl.gate_steps("twice", &[]).unwrap(), strings(&["vet"]));
}

#[test]
fn only_steps_narrow_to_those_steps_and_their_needs() {
    let decl = parsed(GRAPH);
    let order = decl.gate_steps("quick", &strings(&["unit"])).unwrap();
    assert_eq!(order, strings(&["install", "codegen", "unit"]));
    let order = decl.gate_steps("final", &strings(&["lint"])).unwrap();
    assert_eq!(order, strings(&["install", "lint"]));
}

#[test]
fn only_steps_outside_the_gate_are_rejected() {
    let decl = parsed(GRAPH);
    let error = decl.gate_steps("quick", &strings(&["e2e"])).unwrap_err();
    assert_eq!(error.key, "gates.quick");
    assert!(error.message.contains("e2e"), "{error}");
    let error = decl.gate_steps("quick", &strings(&["nope"])).unwrap_err();
    assert_eq!(error.key, "gates.quick");
}

#[test]
fn unknown_gate_is_rejected() {
    let decl = parsed(GRAPH);
    let error = decl.gate_steps("nightly", &[]).unwrap_err();
    assert_eq!(error.key, "gates.nightly");
    assert_eq!(error.file, decl.file);
}

#[test]
fn a_report_in_a_folder_outside_the_repository_is_refused() {
    for folder in ["{tmpdir}", "{gatedir}"] {
        let text = format!("version = 1\n[steps.a]\nrun = 'test'\nreport = '{folder}/r.xml'\n");
        expect_error(&text, "report =", "steps.a.report");
    }
}

#[test]
fn grow_needs_a_thread_range_and_the_threads_placeholder() {
    let step = |extra: &str| {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("version = 1\n[steps.unit]\ngrow = true\n{extra}\n");
        std::fs::write(dir.path().join("airspace.toml"), text).unwrap();
        airspace_decl::load_repo(dir.path()).map_err(|error| error.to_string())
    };
    for range in ["", "threads = 4", "threads = \"4..4\""] {
        let error = step(&format!("run = \"t {{threads}}\"\n{range}")).unwrap_err();
        assert!(error.contains("grow needs a thread range"), "{error}");
    }
    for run in ["t", "t {{threads}}"] {
        let error = step(&format!("run = \"{run}\"\nthreads = \"1..4\"")).unwrap_err();
        assert!(error.contains("grow needs {threads}"), "{error}");
    }
    for (run, env) in [("t {threads}", ""), ("t", "env = { N = \"{threads}\" }")] {
        let loaded = step(&format!("run = \"{run}\"\nthreads = \"1..4\"\n{env}"));
        assert!(loaded.unwrap().unwrap().steps["unit"].grow);
    }
}
