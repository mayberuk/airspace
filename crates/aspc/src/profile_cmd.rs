use airspace_model::{format_size, parse_duration, parse_until};
use airspace_proto::{
    ExitCode, NewWork, ProfileDoc, ProfileSource, ProfilesDoc, Request, Response,
};
use airspace_term::{Role, paint};
use jiff::ZonedDateTime;
use std::fmt::Write as _;

use crate::cli::ProfileCommand;
use crate::control_cmd;
use crate::{Ctx, Done, Failure, millis};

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
            let response = control_cmd::request_control(ctx, request, reason)?;
            if ctx.json {
                ctx.print_json(&response)?;
            } else if let Response::Applied { detail, .. } = &response {
                println!("{detail}");
            }
            Ok(ExitCode::Success)
        }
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
