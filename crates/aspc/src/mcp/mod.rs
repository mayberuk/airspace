mod protocol;
mod read;
mod submit;
mod tools;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::cli::McpArgs;
use crate::{Ctx, Done, Failure};

pub struct Tool {
    pub name: &'static str,
    pub definition: fn() -> Value,
    pub call: fn(&Call) -> Result<Value, ToolFailure>,
    /// Offered only with `--allow-submit`.
    pub submits: bool,
}

pub struct Call {
    pub arguments: Value,
    pub session: Arc<Session>,
    pub cancelled: Arc<AtomicBool>,
}

pub struct Session {
    /// Absolute, because a submitting child runs in the job's folder.
    pub socket: PathBuf,
    state_dir: PathBuf,
    allow_submit: bool,
    /// Canonical.
    root: PathBuf,
}

#[derive(Debug)]
pub enum ToolFailure {
    /// The tool could not do it. The sentence says what to do next.
    Failed(String),
    /// The arguments fit the schema and still make no request.
    BadRequest(String),
}

pub fn serve(ctx: &Ctx, args: &McpArgs) -> Done {
    if ctx.json {
        return Err(Failure::usage("aspc mcp does not take --json"));
    }
    let named = args.root.as_deref().unwrap_or(Path::new("."));
    let root = folder(&ctx.cwd.join(named))
        .ok_or_else(|| Failure::usage(format!("--root {} is not a folder", named.display())))?;
    if args.allow_submit && root.parent().is_none() {
        return Err(Failure::usage(
            "--root / would let it run anywhere; name a folder",
        ));
    }
    protocol::serve(Arc::new(Session {
        socket: ctx.cwd.join(&ctx.socket),
        state_dir: ctx.paths.state_dir.clone(),
        allow_submit: args.allow_submit,
        root,
    }))
}

/// The canonical path of a folder that exists.
fn folder(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok().filter(|path| path.is_dir())
}
