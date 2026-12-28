use airspace_model::{format_size, parse_duration, parse_until};
use airspace_proto::{
    AskedLimits, ExitCode, Message, NewWork, ProfileDoc, ProfileSource, ProfilesDoc, Request,
    RequestOptions, Response,
};
use airspace_term::{Role, paint};
use jiff::ZonedDateTime;
use std::fmt::Write as _;

use crate::cli::ProfileCommand;
use crate::control_cmd;
use crate::{Ctx, Done, Failure, client, millis};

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
                print!("{}", render_profile(profile, &doc, ctx));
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
                name,
                for_ms,
                until,
            };
            let response = if cpu.is_some() || memory.is_some() {
                let cpu = cpu.map(|cpu| {
                    cpu.parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .map_or(serde_json::Value::String(cpu), serde_json::Value::Number)
                });
                let limits =
                    serde_json::from_value(serde_json::json!({ "cpu": cpu, "memory": memory }))
                        .map_err(|error| Failure::usage(error.to_string()))?;
                use_limits(ctx, &request, limits, reason)?
            } else {
                control_cmd::request_control(ctx, request, reason)?
            };
            if ctx.json {
                ctx.print_json(&response)?;
            } else if let Response::Applied { detail, .. } = &response {
                println!("{detail}");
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
    let client::Connect::Ready(mut conn) = ctx.connect()? else {
        return Err(ctx.unreachable("custom profile limits require a running daemon"));
    };
    if !conn.supports("limits") {
        return Err(Failure::usage(
            "the daemon does not accept custom profile limits",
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
    Failure::new(
        ExitCode::UnknownProfile,
        format!("machine.toml defines no profile {name:?}"),
    )
}

fn render_list(doc: &ProfilesDoc, ctx: &Ctx) -> String {
    let mut text = String::new();
    for profile in &doc.profiles {
        let active = profile.name == doc.active.name;
        let mark = if active {
            paint(Role::Running.glyph(), Role::Running, ctx.out_level)
        } else {
            paint(Role::Idle.glyph(), Role::Idle, ctx.out_level)
        };
        let _ = writeln!(text, "{mark} {}{}", profile.name, tags(profile, doc));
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
    tags
}

fn render_profile(profile: &ProfileDoc, doc: &ProfilesDoc, ctx: &Ctx) -> String {
    let label = |text: &str| paint(text, Role::Label, ctx.out_level);
    let keep = if profile.keep_cpus.is_empty() {
        "none".to_owned()
    } else {
        profile.keep_cpus.clone()
    };
    let new_work = match profile.new_work {
        NewWork::Start => "start",
        NewWork::HoldHeavy => "hold-heavy",
        NewWork::HoldAll => "hold-all",
    };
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
        "{}{}\n{}  {keep}\n{}  {}\n{}  {}\n{}  {new_work}\n{}  {priority}\n",
        profile.name,
        tags(profile, doc),
        label("keep cpus  "),
        label("max threads"),
        profile.max_threads,
        label("margin     "),
        format_size(profile.margin_bytes),
        label("new work   "),
        label("priority   "),
    )
}
