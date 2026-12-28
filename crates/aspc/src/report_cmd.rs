use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Instant;

use airspace_proto::{ExitCode, Response};
use airspace_store::summarise;
use airspace_term::render_report;
use jiff::Timestamp;

use crate::client::{self, Connect};
use crate::output::print_out;
use crate::{Ctx, Done, Failure};

pub fn report(ctx: &Ctx, days: u32) -> Done {
    let (named, rule) = daemon_history_context(ctx);
    let dir = named.as_ref().unwrap_or(&ctx.paths.state_dir);
    let unreadable = |error: &dyn std::fmt::Display| {
        Failure::new(
            ExitCode::Internal,
            format!("history {}: {error}", dir.display()),
        )
    };
    // A fresh install has no folder of its own yet; a daemon always has one.
    if let Err(error) = fs::read_dir(dir)
        && (named.is_some() || error.kind() != ErrorKind::NotFound)
    {
        return Err(unreadable(&error));
    }
    let mut history = summarise(dir, days, Timestamp::now()).map_err(|error| unreadable(&error))?;
    history.memory_rule = rule;
    if ctx.json {
        if *dir != ctx.paths.state_dir {
            eprintln!("aspc: reporting on {}", dir.display());
        }
        ctx.print_json(&Response::History(Box::new(history)))?;
    } else {
        print_out(&format!(
            "state  {}\n{}",
            dir.display(),
            render_report(&history, ctx.out_level)
        ))?;
    }
    Ok(ExitCode::Success)
}

fn daemon_history_context(ctx: &Ctx) -> (Option<PathBuf>, Option<String>) {
    match client::connect(&ctx.socket) {
        Ok(Connect::Ready(conn)) => {
            let named = conn.server.state_dir.clone().map(PathBuf::from);
            let paged = conn.server.status_pages;
            drop(conn);
            let rule = paged
                .then(|| {
                    crate::render::read_status(
                        &ctx.socket,
                        Instant::now() + crate::render::STATUS_BUDGET,
                    )
                })
                .and_then(Result::ok)
                .map(|status| airspace_term::board::memory_rule(&status).to_owned());
            (named, rule)
        }
        Ok(Connect::Absent) => (None, None),
        Err(failure) => {
            eprintln!(
                "aspc: {}; reporting on the default state folder",
                failure.message
            );
            (None, None)
        }
    }
}
