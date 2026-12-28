use std::path::Path;

use airspace_decl::set_machine_key;
use airspace_model::{CpuList, HostFacts, MachineConfig, NewWork};

const GIB: u64 = 1 << 30;

const COMMENTED: &str = r#"# Machine settings for the desk.
[cpu]
headroom_threads = 2   # keep two for the desktop
window = "10s"

# Memory model
[memory]
mode = "shadow"        # shadow until a week of data

[profiles.desk]
max_threads = 28       # desk cap
"#;

fn host() -> HostFacts {
    HostFacts {
        name: "desk".into(),
        threads: 32,
        mem_total: 60 * GIB,
        l3_cpu0: CpuList::parse("0-7,16-23").unwrap(),
    }
}

fn set(text: Option<&str>, key: &str, value: &str) -> String {
    set_machine_key(text, key, value, &host()).unwrap()
}

fn resolved(text: &str) -> MachineConfig {
    MachineConfig::resolve(Some(text), host()).unwrap()
}

#[test]
fn profile_edits_use_the_spelling_already_present() {
    let modern =
        "[profiles.gaming]\ncpu = 7.5 # cpu\nkeep_free = { cpu = 1, memory = '3GiB' } # keep\n";
    let edited = set(Some(modern), "profiles.gaming.max_threads", "8");
    assert_eq!(edited, modern.replace("7.5", "8"));
    let changed = set(Some(&edited), "profiles.gaming.margin", "4GiB");
    assert_eq!(changed, edited.replace("'3GiB'", "\"4GiB\""));
    let legacy = "[profiles.gaming]\nmax_threads = 7\nmargin = 32 # keep\n";
    let changed = set(Some(legacy), "profiles.gaming.cpu", "25%");
    assert_eq!(changed, legacy.replace("= 7", "= \"25%\""));
    assert_eq!(
        set(Some(legacy), "profiles.gaming.keep_free.memory", "64"),
        legacy.replace("32", "64")
    );
    let edited = set(None, "profiles.work.keep_free.cpu", "4");
    let edited = set(Some(&edited), "profiles.work.keep_free.memory", "2GiB");
    let edited = set(Some(&edited), "profiles.work.memory", "50%");
    let edited = set(Some(&edited), "profiles.work.cpu", "7.5");
    let p = &resolved(&edited).profiles["work"];
    assert_eq!(
        (p.cpu, p.memory, p.keep_free_cpu, p.margin),
        (7.5, 30 * GIB, 4, 2 * GIB)
    );
}

#[test]
fn new_profile_key_creates_its_table_and_keeps_every_comment() {
    let edited = set(Some(COMMENTED), "profiles.gaming.max_threads", "12");
    assert_eq!(
        edited,
        format!("{COMMENTED}\n[profiles.gaming]\nmax_threads = 12\n")
    );
    assert!((resolved(&edited).profiles["gaming"].cpu - 12.0).abs() < f64::EPSILON);
}

#[test]
fn existing_value_changes_in_place_keeping_its_comment() {
    let edited = set(Some(COMMENTED), "cpu.headroom_threads", "4");
    assert_eq!(
        edited,
        COMMENTED.replace(
            "headroom_threads = 2   # keep two",
            "headroom_threads = 4   # keep two"
        )
    );
    assert_eq!(resolved(&edited).cpu.headroom_threads, 4);

    let edited = set(Some(COMMENTED), "profiles.desk.max_threads", "20");
    assert_eq!(
        edited,
        COMMENTED.replace("max_threads = 28 ", "max_threads = 20 ")
    );
}

#[test]
fn absent_file_starts_empty() {
    let edited = set(None, "profiles.gaming.max_threads", "12");
    assert_eq!(edited, "[profiles.gaming]\nmax_threads = 12\n");
    let edited = set(Some(""), "memory.mode", "enforce");
    assert_eq!(edited, "[memory]\nmode = \"enforce\"\n");
}

#[test]
fn bare_words_are_read_as_strings() {
    let edited = set(None, "profiles.gaming.new_work", "hold-heavy");
    assert_eq!(edited, "[profiles.gaming]\nnew_work = \"hold-heavy\"\n");
    let edited = set(Some(&edited), "profiles.gaming.keep_cpus", "0-7,16-23");
    let edited = set(Some(&edited), "profiles.gaming.margin", "8GiB");
    let edited = set(Some(&edited), "dashboard.listen", "127.0.0.1:7462");
    let config = resolved(&edited);
    let gaming = &config.profiles["gaming"];
    assert_eq!(gaming.new_work, NewWork::HoldHeavy);
    assert_eq!(gaming.keep_cpus, CpuList::parse("0-7,16-23").unwrap());
    assert_eq!(gaming.margin, 8 * GIB);
    assert_eq!(config.dashboard.listen.port(), 7462);
}

#[test]
fn toml_values_keep_their_type() {
    let edited = set(None, "profiles.gaming.max_threads", "\"auto\"");
    assert_eq!(edited, "[profiles.gaming]\nmax_threads = \"auto\"\n");
    let edited = set(None, "route.enabled", "false");
    assert_eq!(edited, "[route]\nenabled = false\n");
    let edited = set(None, "profiles.gaming.priority", "{ api = \"low\" }");
    assert_eq!(edited, "[profiles.gaming]\npriority = { api = \"low\" }\n");
    let edited = set(None, "route.heavy", " [\"make\"] ");
    assert_eq!(edited, "[route]\nheavy = [\"make\"]\n");
}

#[test]
fn dotted_and_inline_parents_keep_their_style() {
    let edited = set(
        Some("profiles.gaming.margin = \"8GiB\"\n"),
        "profiles.gaming.max_threads",
        "12",
    );
    assert_eq!(
        edited,
        "profiles.gaming.margin = \"8GiB\"\nprofiles.gaming.max_threads = 12\n"
    );

    let edited = set(
        Some("[profiles]\ngaming = { margin = \"8GiB\" }\n"),
        "profiles.gaming.max_threads",
        "12",
    );
    let lines: Vec<&str> = edited.lines().collect();
    assert_eq!(lines.len(), 2, "{edited}");
    assert_eq!(lines[0], "[profiles]");
    assert!(
        lines[1].starts_with("gaming = { margin = \"8GiB\""),
        "{edited}"
    );
    let gaming = &resolved(&edited).profiles["gaming"];
    assert_eq!((gaming.cpu, gaming.margin), (12.0, 8 * GIB));
}

#[test]
fn invalid_value_is_refused_naming_the_key_and_input_is_untouched() {
    let input = COMMENTED.to_owned();
    for value in ["\"lots\"", "lots", "-3"] {
        let error = set_machine_key(Some(&input), "profiles.gaming.max_threads", value, &host())
            .unwrap_err();
        assert_eq!(error.key, "profiles.gaming.max_threads", "{value}: {error}");
        assert_eq!(error.file, Path::new("machine.toml"));
        assert!(error.line.is_some(), "{error}");
    }
    assert_eq!(input, COMMENTED);
}

#[test]
fn unknown_keys_fail_validation() {
    let error = set_machine_key(Some(COMMENTED), "cpu.bogus", "1", &host()).unwrap_err();
    assert_eq!(error.key, "cpu.bogus");
    let error = set_machine_key(None, "profiles.gaming.speed", "1", &host()).unwrap_err();
    assert_eq!(error.key, "profiles.gaming.speed");
}

#[test]
fn whole_result_is_validated() {
    let error = set_machine_key(Some(COMMENTED), "profile.default", "quiet", &host()).unwrap_err();
    assert_eq!(error.key, "profile.default");
    let with_quiet = set(Some(COMMENTED), "profiles.quiet.max_threads", "12");
    let edited = set(Some(&with_quiet), "profile.default", "quiet");
    assert_eq!(resolved(&edited).profile.default, "quiet");
}

#[test]
fn malformed_keys_and_values_are_refused() {
    for key in ["", "profiles..max_threads", ".cpu", "cpu.", "cpu.head room"] {
        let error = set_machine_key(None, key, "1", &host()).unwrap_err();
        assert_eq!(error.key, key);
    }
    for value in ["[1,", "", "two words", "\"unterminated"] {
        let error = set_machine_key(None, "route.heavy", value, &host()).unwrap_err();
        assert_eq!(error.key, "route.heavy", "{value:?}");
    }
}

#[test]
fn value_under_a_non_table_or_over_a_table_is_refused() {
    let error = set_machine_key(Some(COMMENTED), "cpu.window.unit", "1", &host()).unwrap_err();
    assert_eq!(error.key, "cpu.window.unit");
    assert!(
        error.message.contains("cpu.window is not a table"),
        "{error}"
    );
    let error = set_machine_key(Some(COMMENTED), "profiles.desk", "1", &host()).unwrap_err();
    assert_eq!(error.key, "profiles.desk");
}

#[test]
fn unparsable_input_is_reported_with_its_line() {
    let error =
        set_machine_key(Some("[cpu]\nwindow = \n"), "cpu.window", "\"5s\"", &host()).unwrap_err();
    assert_eq!(error.line, Some(2), "{error}");
    assert_eq!(error.key, "cpu.window");
}
