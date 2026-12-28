use airspace_proto::{
    EnforcementState, JobKind, NeedKind, QueueEntry, ResourceUse, RunningEntry, StatusDoc,
};

use crate::{
    Level, Line, Role, columns, duration, gibibytes, paint, repo_name, short_size, timestamp_ms,
};

pub fn render_board(status: &StatusDoc, width: usize, level: Level) -> String {
    let threads = status.host.threads;
    let headroom = if threads == 0 {
        0
    } else {
        (threads / 16).max(1)
    };
    render_board_with_headroom(status, width, level, headroom)
}

/// Use the configured headroom when it is available alongside the wire status.
pub fn render_board_with_headroom(
    status: &StatusDoc,
    width: usize,
    level: Level,
    headroom: u32,
) -> String {
    if width == 0 {
        return String::new();
    }

    let host = &status.host;
    let total = match gibibytes(host.mem_total) {
        (0, 0) => format!("{} B", host.mem_total),
        (whole, 0) => format!("{whole} GiB"),
        (whole, fraction) => format!("{whole}.{fraction} GiB"),
    };
    let enforcement = match status.enforcement.state {
        EnforcementState::Advisory => "advisory",
        EnforcementState::Cgroup => "cgroup",
    };

    let mut header = Line::new(level, width);
    header.styled(
        &format!(
            "airspace · {} · {} threads · {total} · {} · {enforcement}",
            host.name, host.threads, status.profile.name
        ),
        Role::Label,
    );
    let mut rows = vec![header.finish()];
    if let Some(cpu) = cpu_capacity(status, width, level) {
        rows.extend(cpu);
    } else {
        rows.push(cpu_row(status, width, level, headroom));
    }
    if let Some(memory) = memory_capacity(status, width, level) {
        rows.extend(memory);
    } else {
        rows.push(mem_row(status, width, level));
    }
    if status.facts.memory_rule.is_some() || status.facts.memory.is_some() {
        rows.push(heading(
            &format!("memory rule {}", memory_rule(status)),
            width,
            level,
        ));
    }
    rows.push(String::new());
    if status.facts.cpu.is_some() && status.running.is_empty() && status.queued.is_empty() {
        rows.push(heading("Nothing runs or waits", width, level));
    }
    let sampled_at = timestamp_ms(&status.sampled_at);
    rows.push(heading("running", width, level));
    rows.extend(
        status
            .running
            .iter()
            .map(|entry| running_row(entry, status, sampled_at, width, level)),
    );
    rows.extend(gate_progress_rows(status, width, level));
    rows.push(heading("queued", width, level));
    rows.extend(
        status
            .queued
            .iter()
            .map(|entry| queued_row(entry, status, width, level)),
    );

    let mut serial = Line::new(level, width);
    serial.styled("serial lane", Role::Label);
    serial.plain("  ");
    if status.serial.is_empty() {
        serial.plain("0 units");
    }
    for (index, entry) in status.serial.iter().enumerate() {
        if index > 0 {
            serial.plain(" · ");
        }
        let unit = if entry.entries == 1 { "unit" } else { "units" };
        serial.plain(&format!(
            "{} {} {unit}",
            repo_name(&entry.repo),
            entry.entries
        ));
    }
    rows.push(serial.finish());
    rows.join("\n")
}

fn heading(text: &str, width: usize, level: Level) -> String {
    let mut line = Line::new(level, width);
    line.styled(text, Role::Label);
    line.finish()
}

pub fn cpu_capacity(status: &StatusDoc, width: usize, level: Level) -> Option<[String; 2]> {
    Some(capacity(
        "cpu",
        &status.profile.name,
        status.facts.cpu?,
        cpu_number,
        width,
        level,
    ))
}

pub fn memory_capacity(status: &StatusDoc, width: usize, level: Level) -> Option<[String; 2]> {
    Some(capacity(
        "memory",
        &status.profile.name,
        status.facts.memory?,
        short_size,
        width,
        level,
    ))
}

fn capacity<T: Copy>(
    name: &str,
    profile: &str,
    amount: ResourceUse<T>,
    figure: impl Fn(T) -> String,
    width: usize,
    level: Level,
) -> [String; 2] {
    let width = width.min(80);
    let mut limit = Line::new(level, width);
    limit.styled(name, Role::Label);
    limit.plain(&format!(
        "  {} total · {} usable · {} limit ({profile})",
        figure(amount.total),
        figure(amount.usable),
        figure(amount.limit)
    ));
    let mut use_line = Line::new(level, width);
    use_line.plain(&format!(
        "  {} reserved · {} used · {} used elsewhere · {} free to start",
        figure(amount.reserved),
        figure(amount.used),
        figure(amount.used_elsewhere),
        figure(amount.free_to_start)
    ));
    [limit.finish(), use_line.finish()]
}

fn cpu_number(value: f64) -> String {
    format!("{value:.2}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .into()
}

pub fn running_cpu(status: &StatusDoc, entry: &RunningEntry) -> Option<String> {
    if let Some(&used) = status.facts.running_cpu.get(&entry.job) {
        return Some(format!("{} of {}", cpu_number(used), entry.threads));
    }
    status
        .facts
        .cpu
        .as_ref()
        .map(|_| format!("— of {}", entry.threads))
}

pub fn memory_rule(status: &StatusDoc) -> &str {
    status
        .facts
        .memory_rule
        .as_deref()
        .unwrap_or(status.memory_model.as_str())
}

pub fn gate_progress_rows(
    status: &StatusDoc,
    width: usize,
    level: Level,
) -> impl Iterator<Item = String> {
    status
        .facts
        .gate_progress
        .iter()
        .flat_map(move |(id, gate)| {
            let mut row = Line::new(level, width.min(80));
            row.styled(Role::Running.glyph(), Role::Running);
            let batches = if gate.running == 1 {
                "batch"
            } else {
                "batches"
            };
            row.plain(&format!(
                " {id} · {} {batches} running, 0 waiting",
                gate.running
            ));
            let progress = gate.remaining_ms.map_or_else(
                || "progress inside the command is not known".to_owned(),
                |ms| {
                    let seconds = ms.div_ceil(1000);
                    format!("the longest has {seconds} s left as planned")
                },
            );
            let mut detail = Line::new(level, width.min(80));
            detail.plain("  ");
            detail.plain(&progress);
            [row.finish(), detail.finish()]
        })
}

fn cpu_row(status: &StatusDoc, width: usize, level: Level, headroom: u32) -> String {
    let threads = status.host.threads;
    let measured = status.host.busy_threads;
    let busy = if measured.is_finite() {
        // The rounded sample is clamped to the representable thread count.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cells = measured.round().clamp(0.0, f64::from(threads)) as u32;
        cells
    } else {
        0
    };
    let mut line = Line::new(level, width);
    line.styled("cpu", Role::Label);
    line.plain("  ");
    line.cells('■', busy as usize, Some(Role::Running));
    line.cells('·', (threads - busy) as usize, Some(Role::Idle));
    line.plain(&format!(
        "  {busy}/{threads} busy · {} idle after {headroom} headroom",
        status.free_threads,
    ));
    line.finish()
}

fn mem_row(status: &StatusDoc, width: usize, level: Level) -> String {
    const CELLS: u8 = 30;

    let host = &status.host;
    let total = u128::from(host.mem_total);
    let scaled = |bytes: u64, round: bool| {
        let product = u128::from(bytes.min(host.mem_total)) * u128::from(CELLS);
        let half = if round { total / 2 } else { 0 };
        usize::try_from((product + half).checked_div(total).unwrap_or(0)).unwrap()
    };
    let cells = usize::from(CELLS);
    let used = scaled(host.mem_used, false);
    let mut line = Line::new(level, width);
    line.styled("mem", Role::Label);
    line.plain("  ");
    if status.margin_bytes == 0 || total == 0 {
        line.cells('█', used, Some(Role::Running));
        line.cells('░', cells - used, Some(Role::Idle));
    } else {
        let marker =
            scaled(host.mem_total.saturating_sub(status.margin_bytes), true).min(cells - 1);
        let before = used.min(marker);
        let after = used.saturating_sub(marker + 1);
        line.cells('█', before, Some(Role::Running));
        line.cells('░', marker - before, Some(Role::Idle));
        line.styled(Role::Cushion.glyph(), Role::Cushion);
        line.cells('█', after, Some(Role::Running));
        line.cells('░', cells - marker - 1 - after, Some(Role::Idle));
    }
    let psi = host
        .psi_mem_some_avg10
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map_or_else(|| "—".into(), |value| format!("{value:.1}%"));
    line.plain(&format!(
        "  {} used · {} avail · psi {psi}",
        short_size(host.mem_used),
        short_size(host.mem_available),
    ));
    line.finish()
}

fn job_fields(line: &mut Line, id: &str, repo: Option<&str>, gate: Option<&str>) {
    line.field(id, 8, 2);
    line.field(repo.map_or("", repo_name), 12, 2);
    line.field(gate.unwrap_or(""), 7, 2);
}

fn shard_fields(line: &mut Line, step: Option<&str>, shard: Option<u32>, of: Option<u32>) {
    let step = step.unwrap_or("");
    if let Some(shard) = shard {
        line.field(step, 8, 2);
        let shard = of.map_or_else(
            || format!("shard {shard}"),
            |of| format!("shard {shard}/{of}"),
        );
        line.field(&shard, 11, 2);
    } else {
        line.field(step, 19, 2);
    }
}

fn running_row(
    entry: &RunningEntry,
    status: &StatusDoc,
    sampled_at: Option<i64>,
    width: usize,
    level: Level,
) -> String {
    let measured = running_cpu(status, entry);
    let memory = short_size(entry.mem_current);
    let elapsed = sampled_at.zip(timestamp_ms(&entry.started_at)).map_or_else(
        || "—".into(),
        |(sampled, started)| duration(u64::try_from(sampled - started).unwrap_or_default()),
    );
    let mut line = Line::new(level, width);
    line.plain("  ");
    line.styled(Role::Running.glyph(), Role::Running);
    line.plain(" ");
    let gate = entry
        .gate
        .as_deref()
        .or((entry.kind == JobKind::Run).then_some("run"));
    let step = entry.step.as_deref().or(entry.label.as_deref());
    if let Some(ref cpu) = measured {
        let suffix_width =
            (columns(cpu) + 2).max(7) + (columns(&memory) + 2).max(6) + columns(&elapsed).max(5);
        let mut identity = Line::new(level, width.saturating_sub(6 + suffix_width));
        job_fields(&mut identity, &entry.id, entry.repo.as_deref(), gate);
        shard_fields(&mut identity, step, entry.shard, entry.of);
        line.plain(identity.finish().trim_end());
        line.plain("  ");
    } else {
        job_fields(&mut line, &entry.id, entry.repo.as_deref(), gate);
        shard_fields(&mut line, step, entry.shard, entry.of);
    }
    let cpu = measured.unwrap_or_else(|| format!("{} thr", entry.threads));
    line.field(&cpu, 7, 2);
    line.field(&memory, 6, 2);
    line.cells(' ', 5usize.saturating_sub(columns(&elapsed)), None);
    line.plain(&elapsed);
    line.finish()
}

fn queued_row(entry: &QueueEntry, status: &StatusDoc, width: usize, level: Level) -> String {
    let mut line = Line::new(level, width);
    line.plain("  ");
    line.styled(Role::Waiting.glyph(), Role::Waiting);
    line.plain(" ");
    let gate = entry
        .gate
        .as_deref()
        .or((entry.kind == JobKind::Run).then_some("run"));
    job_fields(&mut line, &entry.id, entry.repo.as_deref(), gate);
    shard_fields(
        &mut line,
        entry.step.as_deref(),
        entry.shard,
        queued_shard_total(entry, status),
    );
    line.styled(&wait_description(entry), Role::Waiting);
    line.finish()
}

fn queued_shard_total(entry: &QueueEntry, status: &StatusDoc) -> Option<u32> {
    entry.shard?;
    let step = entry.step.as_deref()?;
    status
        .gates
        .iter()
        .find(|gate| gate.id == entry.id)
        .and_then(|gate| gate.steps.iter().find(|item| item.step == step))
        .and_then(|step| {
            u32::try_from(step.shards.len())
                .ok()
                .filter(|count| *count > 0)
        })
        .or_else(|| {
            status
                .running
                .iter()
                .find(|active| {
                    active.id == entry.id
                        && active.step.as_deref() == Some(step)
                        && active.of.is_some()
                })
                .and_then(|active| active.of)
        })
}

fn wait_description(entry: &QueueEntry) -> String {
    let need = &entry.need;
    let reason = entry
        .reason
        .strip_prefix("resource:")
        .unwrap_or(&entry.reason);
    let details = match (need.kind, need.need, need.free, need.total) {
        (NeedKind::Resource, _, Some(free), Some(total)) => {
            format!("{}/{total} in use", total.saturating_sub(free))
        }
        (NeedKind::Memory, Some(wanted), Some(free), _) => {
            format!("needs {}, {} avail", short_size(wanted), short_size(free))
        }
        (NeedKind::Threads, Some(wanted), Some(free), _) => format!("needs {wanted}, {free} idle"),
        (_, Some(wanted), Some(free), _) => format!("needs {wanted}, {free} free"),
        (_, Some(wanted), None, _) => format!("needs {wanted}"),
        _ => entry.detail.clone(),
    };
    let mut text = format!("wait {reason}");
    if !details.is_empty() {
        text.push_str(": ");
        text.push_str(&details);
    }
    text
}

pub fn render_connecting(level: Level) -> String {
    paint("airspace · Connecting…", Role::Label, level)
}

pub fn render_offline(seconds: u64, last_reading: Option<&str>, level: Level) -> String {
    let mut line = Line::new(level, usize::MAX);
    line.styled(&format!("Offline · {seconds} s"), Role::Waiting);
    if let Some(reading) = last_reading.filter(|reading| !reading.is_empty()) {
        line.plain(" · ");
        line.styled(&format!("last reading {reading}"), Role::Label);
    }
    line.finish()
}
