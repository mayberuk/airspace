use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use airspace_proto::{ExitCode, Response};
use airspace_store::summarise;
use airspace_term::render_report;
use jiff::Timestamp;

use crate::client::{self, Connect};
use crate::output::print_out;
use crate::{Ctx, Done, Failure};

pub fn report(ctx: &Ctx, days: u32) -> Done {
    let named = daemon_state_dir(ctx);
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
    let history = summarise(dir, days, Timestamp::now()).map_err(|error| unreadable(&error))?;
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

fn daemon_state_dir(ctx: &Ctx) -> Option<PathBuf> {
    match client::connect(&ctx.socket) {
        Ok(Connect::Ready(conn)) => conn.server.state_dir.map(PathBuf::from),
        Ok(Connect::Absent) => None,
        Err(failure) => {
            eprintln!(
                "aspc: {}; reporting on the default state folder",
                failure.message
            );
            None
        }
    }
}
