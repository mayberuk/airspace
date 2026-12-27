mod protocol;
mod read;
mod tools;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::{Ctx, Done, Failure};

pub struct Tool {
    pub name: &'static str,
    pub definition: fn() -> Value,
    pub call: fn(&Call) -> Result<Value, ToolFailure>,
}

pub struct Call {
    pub arguments: Value,
    pub session: Arc<Session>,
    pub cancelled: Arc<AtomicBool>,
}

pub struct Session {
    pub socket: PathBuf,
    state_dir: PathBuf,
}

#[derive(Debug)]
pub struct ToolFailure(pub String);

pub fn serve(ctx: &Ctx) -> Done {
    if ctx.json {
        return Err(Failure::usage("aspc mcp does not take --json"));
    }
    protocol::serve(Arc::new(Session {
        socket: ctx.socket.clone(),
        state_dir: ctx.paths.state_dir.clone(),
    }))
}
