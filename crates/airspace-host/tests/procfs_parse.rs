use std::fs;
use std::path::{Path, PathBuf};

use airspace_host::{
    CpuTimes, HostError, HostProbe, LinuxHost, MemInfo, PsiLine, PsiReading, SessionUsage,
    ShimProgram, StartToken,
};
use airspace_model::CpuList;

const STAT: &str = "\
cpu  999 999 999 999 999 999 999 999 0 0
cpu0 10 1 20 300 4 5 6 7 0 0
cpu1 18446744073709551615 0 0 1 0 0 0 0 0 0
cpu3 100 200 300 400 500 600 700 800 900 1000
intr 12345 0 0
ctxt 987654
";

const MEMINFO: &str = "\
MemTotal:       62914560 kB
MemFree:         1000000 kB
MemAvailable:   41943040 kB
Buffers:          123456 kB
";

const GIB: u64 = 1 << 30;

const PSI_MEMORY: &str = "\
some avg10=1.25 avg60=0.50 avg300=0.10 total=123456789
full avg10=0.75 avg60=0.25 avg300=0.05 total=98765
";

const PSI_CPU_SOME_ONLY: &str = "some avg10=12.34 avg60=5.67 avg300=8.90 total=42\n";

struct Tree {
    _dir: tempfile::TempDir,
    proc_root: PathBuf,
    sys_root: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let sys_root = dir.path().join("sys");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&sys_root).unwrap();
        let tree = Self {
            _dir: dir,
            proc_root,
            sys_root,
        };
        tree.proc("stat", STAT);
        tree.proc("meminfo", MEMINFO);
        tree.proc(
            "sys/kernel/random/boot_id",
            "6f1c2a9e-0d3b-4f7a-9c1e-2b3d4e5f6a7b\n",
        );
        tree.proc("sys/kernel/hostname", "desk-01\n");
        tree
    }

    fn write(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn proc(&self, relative: &str, content: &str) {
        Self::write(&self.proc_root, relative, content);
    }

    fn sys(&self, relative: &str, content: &str) {
        Self::write(&self.sys_root, relative, content);
    }

    fn host(&self) -> LinuxHost {
        let shim = ShimProgram {
            program: PathBuf::from("/nonexistent"),
            args: Vec::new(),
        };
        LinuxHost::with_roots(&self.proc_root, &self.sys_root, shim)
    }
}

fn stat_line(pid: u32, comm: &str, pgrp: u32, session: u32, utime: u64, stime: u64) -> String {
    format!(
        "{pid} ({comm}) S 1 {pgrp} {session} 0 -1 4194560 100 0 0 0 {utime} {stime} 0 0 20 0 1 0 \
         8812345 10000000 250 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0\n"
    )
}

#[test]
fn per_cpu_times_are_returned_exactly_and_the_aggregate_line_is_skipped() {
    let tree = Tree::new();
    let times = tree.host().cpu_times().unwrap();
    assert_eq!(times.keys().copied().collect::<Vec<_>>(), vec![0, 1, 3]);
    assert_eq!(
        times[&0],
        CpuTimes {
            user: 10,
            nice: 1,
            system: 20,
            idle: 300,
            iowait: 4,
            irq: 5,
            softirq: 6,
            steal: 7,
        }
    );
    assert_eq!(times[&1].user, u64::MAX);
    assert_eq!(times[&1].idle, 1);
    assert_eq!(
        times[&3],
        CpuTimes {
            user: 100,
            nice: 200,
            system: 300,
            idle: 400,
            iowait: 500,
            irq: 600,
            softirq: 700,
            steal: 800,
        }
    );
}

#[test]
fn busy_fraction_counts_iowait_as_idle() {
    let earlier = CpuTimes::default();
    let later = CpuTimes {
        user: 30,
        system: 10,
        idle: 40,
        iowait: 20,
        ..CpuTimes::default()
    };
    assert!((later.busy_fraction_since(&earlier) - 0.4).abs() < 1e-12);
    assert!(later.busy_fraction_since(&later).abs() < f64::EPSILON);
}

#[test]
fn a_stat_file_without_per_cpu_lines_is_an_error() {
    let tree = Tree::new();
    tree.proc("stat", "cpu  1 2 3 4\nintr 0\n");
    assert!(matches!(
        tree.host().cpu_times(),
        Err(HostError::Parse { .. })
    ));
}

#[test]
fn a_missing_stat_file_is_an_error() {
    let tree = Tree::new();
    fs::remove_file(tree.proc_root.join("stat")).unwrap();
    assert!(matches!(tree.host().cpu_times(), Err(HostError::Io { .. })));
}

#[test]
fn meminfo_returns_total_and_available_in_bytes() {
    let tree = Tree::new();
    assert_eq!(
        tree.host().meminfo().unwrap(),
        MemInfo {
            total: 62_914_560 * 1024,
            available: 41_943_040 * 1024,
        }
    );
}

#[test]
fn meminfo_without_mem_available_is_an_error() {
    let tree = Tree::new();
    tree.proc("meminfo", "MemTotal:       62914560 kB\nMemFree:  1 kB\n");
    assert!(matches!(
        tree.host().meminfo(),
        Err(HostError::Parse { .. })
    ));
}

#[test]
fn pressure_averages_and_totals_are_returned_exactly() {
    let tree = Tree::new();
    tree.proc("pressure/memory", PSI_MEMORY);
    tree.proc("pressure/cpu", PSI_CPU_SOME_ONLY);
    let pressure = tree.host().pressure().unwrap();
    assert_eq!(
        pressure.memory.some,
        Some(PsiLine {
            avg10: 1.25,
            avg60: 0.50,
            avg300: 0.10,
            total_us: 123_456_789,
        })
    );
    assert_eq!(
        pressure.memory.full,
        Some(PsiLine {
            avg10: 0.75,
            avg60: 0.25,
            avg300: 0.05,
            total_us: 98_765,
        })
    );
    assert_eq!(
        pressure.cpu.some,
        Some(PsiLine {
            avg10: 12.34,
            avg60: 5.67,
            avg300: 8.90,
            total_us: 42,
        })
    );
    assert_eq!(pressure.cpu.full, None);

    let sample = pressure.memory.sample();
    assert_eq!(sample.some.unwrap().avg10, 1.25);
    assert_eq!(sample.full.unwrap().total_us, 98_765);
}

#[test]
fn absent_pressure_files_yield_no_reading_rather_than_an_error() {
    let tree = Tree::new();
    let pressure = tree.host().pressure().unwrap();
    assert_eq!(pressure.memory.some, None);
    assert_eq!(pressure.memory.full, None);
    assert_eq!(pressure.cpu.some, None);
    assert_eq!(pressure.cpu.full, None);
}

#[test]
fn blocked_tasks_and_disk_pressure_are_read_and_either_may_be_missing() {
    const PSI_IO: &str = "\
some avg10=3.50 avg60=2.00 avg300=1.00 total=777
full avg10=2.50 avg60=1.50 avg300=0.50 total=555
";
    let line = |avg10, avg60, avg300, total_us| {
        Some(PsiLine {
            avg10,
            avg60,
            avg300,
            total_us,
        })
    };
    let disk = PsiReading {
        some: line(3.5, 2.0, 1.0, 777),
        full: line(2.5, 1.5, 0.5, 555),
    };
    let none = PsiReading::default();
    for (stat_line, io_file, blocked, io) in [
        ("procs_blocked 3\n", Some(PSI_IO), Some(3), disk),
        ("procs_blocked 0\n", None, Some(0), none),
        ("", Some(PSI_IO), None, disk),
        ("procs_blocked many\n", Some("some avg10=1.0\n"), None, none),
    ] {
        let tree = Tree::new();
        tree.proc("stat", &format!("{STAT}{stat_line}"));
        tree.proc("pressure/memory", PSI_MEMORY);
        tree.proc("pressure/cpu", PSI_CPU_SOME_ONLY);
        if let Some(text) = io_file {
            tree.proc("pressure/io", text);
        }
        let pressure = tree.host().pressure().unwrap();
        assert_eq!(pressure.blocked_tasks, blocked, "{stat_line:?}");
        assert_eq!(pressure.io, io, "{io_file:?}");
        assert_eq!(pressure.memory.some.unwrap().total_us, 123_456_789);
        assert_eq!(pressure.cpu.some.unwrap().total_us, 42);
    }

    let tree = Tree::new();
    fs::remove_file(tree.proc_root.join("stat")).unwrap();
    assert_eq!(tree.host().pressure().unwrap().blocked_tasks, None);
}

#[test]
fn a_malformed_pressure_file_is_an_error() {
    let tree = Tree::new();
    tree.proc(
        "pressure/memory",
        "some avg10=1.0 avg60=oops avg300=0 total=1\n",
    );
    assert!(matches!(
        tree.host().pressure(),
        Err(HostError::Parse { .. })
    ));
}

#[test]
fn start_token_is_field_22_with_the_trimmed_boot_id() {
    let tree = Tree::new();
    tree.proc(
        "4242/stat",
        &stat_line(4242, "we (ird) name) x", 4242, 4242, 1, 2),
    );
    assert_eq!(
        tree.host().start_token(4242).unwrap(),
        Some(StartToken {
            boot_id: "6f1c2a9e-0d3b-4f7a-9c1e-2b3d4e5f6a7b".into(),
            starttime: 8_812_345,
        })
    );
    assert_eq!(
        tree.host().boot_id().unwrap(),
        "6f1c2a9e-0d3b-4f7a-9c1e-2b3d4e5f6a7b"
    );
}

#[test]
fn start_token_of_a_missing_process_is_none() {
    let tree = Tree::new();
    assert_eq!(tree.host().start_token(77).unwrap(), None);
}

#[test]
fn start_token_of_a_truncated_stat_line_is_an_error() {
    let tree = Tree::new();
    tree.proc("5/stat", "5 (sh) S 1 5 5 0 -1\n");
    assert!(matches!(
        tree.host().start_token(5),
        Err(HostError::Parse { .. })
    ));
}

#[test]
fn facts_read_hostname_cpu_count_memory_and_l3_sharing() {
    let tree = Tree::new();
    let cache = "devices/system/cpu/cpu0/cache";
    tree.sys(&format!("{cache}/index0/level"), "1\n");
    tree.sys(&format!("{cache}/index0/shared_cpu_list"), "0,16\n");
    tree.sys(&format!("{cache}/index2/level"), "2\n");
    tree.sys(&format!("{cache}/index2/shared_cpu_list"), "0,16\n");
    tree.sys(&format!("{cache}/index3/level"), "3\n");
    tree.sys(&format!("{cache}/index3/shared_cpu_list"), "0-7,16-23\n");
    let facts = tree.host().facts().unwrap();
    assert_eq!(facts.name, "desk-01");
    assert_eq!(facts.threads, 3);
    assert_eq!(facts.mem_total, 62_914_560 * 1024);
    assert_eq!(facts.l3_cpu0, CpuList::parse("0-7,16-23").unwrap());
}

#[test]
fn facts_without_a_cache_description_report_an_empty_l3_list() {
    let tree = Tree::new();
    assert_eq!(tree.host().facts().unwrap().l3_cpu0.count(), 0);
}

#[test]
fn session_usage_sums_only_processes_of_that_session() {
    let tree = Tree::new();
    tree.proc("100/stat", &stat_line(100, "shim", 100, 100, 3, 4));
    tree.proc(
        "100/status",
        "Name:\tshim\nVmHWM:\t 900 kB\nVmRSS:\t    1000 kB\n",
    );
    tree.proc("101/stat", &stat_line(101, "sh", 101, 100, 50, 25));
    tree.proc("101/status", "Name:\tsh\nVmRSS:\t    2048 kB\n");
    tree.proc("102/stat", &stat_line(102, "kworker", 0, 100, 0, 0));
    tree.proc("102/status", "Name:\tkworker\n");
    tree.proc("200/stat", &stat_line(200, "other", 200, 200, 1000, 1000));
    tree.proc("200/status", "VmRSS:\t 999999 kB\n");
    tree.proc("self/stat", &stat_line(1, "init", 1, 100, 1, 1));

    let usage = tree.host().session_usage(100).unwrap();
    assert_eq!(
        usage,
        SessionUsage {
            processes: 3,
            rss_bytes: (1000 + 2048) * 1024,
            cpu_usec: (3 + 4 + 50 + 25) * 10_000,
        }
    );
    assert_eq!(
        tree.host().session_usage(9).unwrap(),
        SessionUsage::default()
    );
}

#[test]
fn the_processor_time_of_several_sessions_is_read_together() {
    let tree = Tree::new();
    tree.proc("100/stat", &stat_line(100, "shim", 100, 100, 3, 4));
    tree.proc("101/stat", &stat_line(101, "sh", 101, 100, 50, 25));
    tree.proc("200/stat", &stat_line(200, "other", 200, 200, 1000, 1000));
    tree.proc("300/stat", &stat_line(300, "shim", 300, 300, 1, 1));
    let used = tree.host().sessions_cpu(&[9, 100, 300].into()).unwrap();
    assert_eq!(used, [(100, 82 * 10_000), (300, 2 * 10_000)].into());
}

fn set_waited_for(line: &str, user: u64, kernel: u64) -> String {
    let fields = " 0 0 20 0 1 0 ";
    assert!(line.contains(fields));
    line.replace(fields, &format!(" {user} {kernel} 20 0 1 0 "))
}

#[test]
fn session_usage_does_not_fall_when_a_waited_for_child_leaves() {
    let tree = Tree::new();
    let parent = stat_line(100, "sh", 100, 100, 3, 4);
    let child = stat_line(101, "cc", 100, 100, 50, 20);
    tree.proc("100/stat", &parent);
    tree.proc("101/stat", &set_waited_for(&child, 6, 2));
    let cpu_usec = || tree.host().session_usage(100).unwrap().cpu_usec;
    // The child's own 70 ticks and the 8 of a grandchild it waited for, plus the parent's 7.
    assert_eq!(cpu_usec(), 85 * 10_000);

    fs::remove_dir_all(tree.proc_root.join("101")).unwrap();
    tree.proc("100/stat", &set_waited_for(&parent, 56, 22));
    assert_eq!(cpu_usec(), 85 * 10_000);
}

fn limited_group(folder: &Path, max: &str, high: &str, current: u64, cache: u64) {
    fs::create_dir_all(folder).unwrap();
    let stat = format!(
        "anon 1\ninactive_file {}\nactive_file {}\nfile 9\n",
        cache / 3,
        cache - cache / 3
    );
    for (file, text) in [
        ("memory.max", max),
        ("memory.high", high),
        ("memory.current", &current.to_string()),
        ("memory.stat", &stat),
    ] {
        fs::write(folder.join(file), format!("{}\n", text.trim_end())).unwrap();
    }
}

#[test]
fn the_tightest_limit_around_a_group_is_read_without_its_page_cache() {
    let tree = Tree::new();
    let mount = tree.sys_root.join("fs/cgroup");
    let high = (12 * GIB).to_string();
    let max = (16 * GIB).to_string();
    limited_group(&mount.join("user"), &max, &high, 11 * GIB, 3 * GIB);
    limited_group(&mount.join("user/jobs"), &max, "max", 2 * GIB, 0);
    limited_group(&mount.join("user/jobs/one"), "max", "max", 2 * GIB, 0);
    limited_group(&mount.join("other"), &GIB.to_string(), "max", GIB, 0);
    tree.proc("self/cgroup", "0::/other\n");
    let host = tree.host();

    let around = |group| host.group_meminfo(group).map(|m| (m.total, m.available));
    assert_eq!(around(Some("/user/jobs/one")), Some((12 * GIB, 4 * GIB)));
    assert_eq!(around(Some("/none")), None);
    assert_eq!(around(None), Some((GIB, 0)));
}
