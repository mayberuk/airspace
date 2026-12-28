use airspace_model::{ProfileSettings, format_size, parse_duration, parse_until};
use airspace_proto::{
    AskedLimits, ExitCode, Message, NewWork, ProfileDoc, ProfileSource, ProfilesDoc, Request,
    RequestOptions, Response,
};
use airspace_term::{Role, paint};
use jiff::ZonedDateTime;
use std::fmt::Write as _;

use crate::cli::ProfileCommand;
use crate::control_cmd;
use crate::{Ctx, Done, Failure, client, explain_limits_skew, limits_version, local, millis};

pub fn profile(ctx: &Ctx, command: Option<ProfileCommand>) -> Done {
    match command.unwrap_or(ProfileCommand::List) {
        ProfileCommand::List => {
            let doc = profiles(ctx)?;
            if ctx.json {
                ctx.print_json(&Response::Profiles(doc))?;
            } else {
                print!("{}", render_list(&doc, ctx));
            }
            Ok(ExitCode::Success)
        }
        ProfileCommand::Show { name } => {
            let doc = profiles(ctx)?;
            let name = name.unwrap_or_else(|| doc.active.name.clone());
            let profile = doc
                .profiles
                .iter()
                .find(|profile| profile.name == name)
                .ok_or_else(|| unknown(&name))?;
            if ctx.json {
                ctx.print_json(profile)?;
            } else {
                let settings = settings(ctx);
                print!(
                    "{}",
                    render_profile(profile, &doc, ctx, settings.percentages(&name))
                );
            }
            Ok(ExitCode::Success)
        }
        ProfileCommand::Use {
            name,
            cpu,
            memory,
            for_,
            until,
            reason,
        } => {
            if name.as_deref().is_none_or(str::is_empty) && cpu.is_none() && memory.is_none() {
                return Err(Failure::usage(
                    "choose a profile or give a limit, for example: aspc profile use --cpu 50%",
                ));
            }
            control_cmd::check(reason.as_deref())?;
            let for_ms = for_
                .as_deref()
                .map(|text| {
                    parse_duration(text)
                        .map(millis)
                        .map_err(|error| Failure::usage(format!("--for {text}: {error}")))
                })
                .transpose()?;
            let until = until
                .as_deref()
                .map(|text| {
                    parse_until(text, ZonedDateTime::now())
                        .map(|end| end.timestamp().to_string())
                        .map_err(|error| Failure::usage(format!("--until {text}: {error}")))
                })
                .transpose()?;
            let request = Request::ProfileUse {
                name: name.unwrap_or_default(),
                for_ms,
                until,
            };
            let custom = cpu.is_some() || memory.is_some();
            let response = if custom {
                let cpu_value = cpu.as_ref().map(|cpu| {
                    cpu.parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .map_or_else(
                            || serde_json::Value::String(cpu.clone()),
                            serde_json::Value::Number,
                        )
                });
                let limits = serde_json::from_value(
                    serde_json::json!({ "cpu": cpu_value, "memory": memory }),
                )
                .map_err(|error| Failure::usage(error.to_string()))?;
                use_limits(ctx, &request, limits, reason)
            } else {
                control_cmd::request_control(ctx, request, reason)
            }
            .map_err(with_builtins)?;
            if ctx.json {
                ctx.print_json(&response)?;
            } else if let Response::Applied { detail, .. } = &response {
                println!("{detail}");
                if custom {
                    show_custom(ctx, cpu.as_deref(), memory.as_deref());
                }
            }
            Ok(ExitCode::Success)
        }
    }
}

fn use_limits(
    ctx: &Ctx,
    request: &Request,
    limits: AskedLimits,
    reason: Option<String>,
) -> Result<Response, Failure> {
    let client::Connect::Ready(mut conn) = ctx
        .connect()
        .map_err(|error| explain_limits_skew(error, true))?
    else {
        return Err(ctx.unreachable("custom profile limits require a running daemon"));
    };
    if !conn.supports("limits") {
        return Err(Failure::usage(
            limits_version("the daemon does not support the limits option").message,
        ));
    }
    let reason = reason.filter(|_| {
        if conn.supports("reason") {
            true
        } else {
            eprintln!("aspc: this daemon cannot record a reason; it was not sent");
            false
        }
    });
    let options = RequestOptions {
        limits: Some(limits),
        reason,
        ..RequestOptions::default()
    };
    conn.send_request(request, &options)
        .map_err(|error| client::lost(&error))?;
    match conn.recv() {
        Ok(Some(Message::Response(response))) => client::check(response),
        Ok(_) => Err(Failure::new(
            ExitCode::OutcomeUnknown,
            "the daemon did not return a reply",
        )),
        Err(error) => Err(client::lost(&error)),
    }
}

fn profiles(ctx: &Ctx) -> Result<ProfilesDoc, Failure> {
    match ctx.request(Request::ProfileList {})? {
        Response::Profiles(doc) => Ok(doc),
        other => Err(Failure::new(
            ExitCode::Internal,
            format!("unexpected reply to profile_list: {other:?}"),
        )),
    }
}

fn unknown(name: &str) -> Failure {
    with_builtins(Failure::new(
        ExitCode::UnknownProfile,
        format!("machine.toml defines no profile {name:?}"),
    ))
}

fn with_builtins(mut failure: Failure) -> Failure {
    if failure.code == ExitCode::UnknownProfile {
        failure
            .message
            .push_str("; built-in profiles are desk, gaming, server");
    }
    failure
}

fn settings(ctx: &Ctx) -> ProfileSettings {
    local::read_config_text(&ctx.paths.config)
        .ok()
        .flatten()
        .as_deref()
        .and_then(ProfileSettings::from_toml)
        .unwrap_or_default()
}

fn show_custom(ctx: &Ctx, cpu: Option<&str>, memory: Option<&str>) {
    match profiles(ctx) {
        Ok(doc) => {
            let Some(profile) = doc
                .profiles
                .iter()
                .find(|p| p.name == "custom" && p.name == doc.active.name)
            else {
                eprintln!("aspc: the active profile has since changed");
                return;
            };
            let percentages = (
                cpu.filter(|text| text.ends_with('%')),
                memory.filter(|text| text.ends_with('%')),
            );
            print!("{}", render_profile(profile, &doc, ctx, percentages));
        }
        Err(error) => eprintln!("aspc: could not read the active profile: {}", error.message),
    }
}

fn render_list(doc: &ProfilesDoc, ctx: &Ctx) -> String {
    let settings = settings(ctx);
    let mut text = String::new();
    for profile in &doc.profiles {
        let active = profile.name == doc.active.name;
        let mark = if active {
            paint(Role::Running.glyph(), Role::Running, ctx.out_level)
        } else {
            paint(Role::Idle.glyph(), Role::Idle, ctx.out_level)
        };
        let (cpu, memory, kept, new_work) = figures(profile, settings.percentages(&profile.name));
        let _ = writeln!(
            text,
            "{mark} {}{} · {cpu} · {memory} · kept free {kept} · new work {new_work}",
            profile.name,
            tags(profile, doc)
        );
    }
    text
}

fn tags(profile: &ProfileDoc, doc: &ProfilesDoc) -> String {
    let mut tags = String::new();
    if profile.name == doc.default {
        tags.push_str(" · default");
    }
    if profile.name == doc.active.name {
        match (&doc.active.source, &doc.active.until) {
            (ProfileSource::Set, Some(until)) => {
                let _ = write!(tags, " · active until {until}");
            }
            _ => tags.push_str(" · active"),
        }
    }
    tags.push_str(if profile.built_in || profile.builtin {
        " · built in"
    } else {
        " · defined"
    });
    tags
}

fn figures(
    profile: &ProfileDoc,
    percentages: (Option<&str>, Option<&str>),
) -> (String, String, String, &'static str) {
    let cpu = if profile.cpu == 0.0 {
        f64::from(profile.max_threads)
    } else {
        profile.cpu
    };
    let amount = |percent: Option<&str>, value: String| match percent {
        Some(percent) => format!("{percent} ({value})"),
        None => value,
    };
    let kept = format!(
        "{} CPUs, {} memory",
        profile.keep_free_cpu,
        format_size(profile.margin_bytes)
    );
    let new_work = match profile.new_work {
        NewWork::Start => "start",
        NewWork::HoldHeavy => "hold-heavy",
        NewWork::HoldAll => "hold-all",
    };
    (
        amount(percentages.0, format!("{cpu} CPUs")),
        amount(percentages.1, format_size(profile.memory_bytes)),
        kept,
        new_work,
    )
}

fn render_profile(
    profile: &ProfileDoc,
    doc: &ProfilesDoc,
    ctx: &Ctx,
    percentages: (Option<&str>, Option<&str>),
) -> String {
    let label = |text: &str| paint(text, Role::Label, ctx.out_level);
    let keep = if profile.keep_cpus.is_empty() {
        "none".to_owned()
    } else {
        profile.keep_cpus.clone()
    };
    let (cpu, memory, kept, new_work) = figures(profile, percentages);
    let priority = if profile.priority.is_empty() {
        "none".to_owned()
    } else {
        profile
            .priority
            .iter()
            .map(|(client, class)| format!("{client}={}", format!("{class:?}").to_lowercase()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "{}{}\n{}  {cpu}\n{}  {memory}\n{}  {kept}\n{}  {keep}\n{}  {new_work}\n{}  {priority}\n",
        profile.name,
        tags(profile, doc),
        label("cpu        "),
        label("memory     "),
        label("kept free  "),
        label("keep cpus  "),
        label("new work   "),
        label("priority   "),
    )
}
