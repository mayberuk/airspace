use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use airspace_proto::ExitCode;
use serde_json::{Value, json};

use super::{Call, Session, Tool, ToolFailure, tools};
use crate::{Done, Failure, client::CLIENT_VERSION, output::print_err};

const VERSIONS: [&str; 4] = ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const MAX_LINE: usize = 1 << 20;
const MAX_CALLS: usize = 16;
const READ_ONLY: &str = "this server only reads; start it with --allow-submit to let it run jobs";

const PURPOSE: &str = "airspace is a scheduler that runs jobs when the machine has room.";
const READS: &str = "These tools only read scheduler status, the queue, waits, results and logs.";
const SUBMITS: &str = "These tools read scheduler status, the queue, waits, results and logs, \
    and run and cancel jobs. Jobs run as the user, outside the agent's sandbox. \
    run and gate return at once with a handle; result waits for the end.";
const WAITING: &str = "Waiting is normal. airspace starts a job when the machine has room, and \
    records why it waits. Do not start the work again and do not cancel it because it is waiting. \
    Ask why with its id, tell the person the reason, and go on with other work.";

struct Server {
    session: Arc<Session>,
    output: Mutex<File>,
    calls: Mutex<HashMap<Value, Arc<AtomicBool>>>,
}

pub fn serve(session: Arc<Session>) -> Done {
    // The CLI flushes its own stdout at exit even if a worker is still writing to this pipe.
    // Closed on exec, or a submitting child would hold the pipe open after the server has gone.
    let output = rustix::io::fcntl_dupfd_cloexec(io::stdout(), 0)
        .map_err(|_| Failure::new(ExitCode::Internal, "cannot open MCP stdout"))?;
    let server = Arc::new(Server {
        session,
        output: Mutex::new(output.into()),
        calls: Mutex::new(HashMap::new()),
    });
    let mut input = BufReader::new(io::stdin().lock());
    let mut initialized = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = (&mut input)
            .take((MAX_LINE + 2) as u64)
            .read_until(b'\n', &mut line)
            .map_err(|_| Failure::new(ExitCode::Internal, "cannot read MCP stdin"))?;
        if count == 0 {
            return Ok(ExitCode::Success);
        }
        let ended = line.last() == Some(&b'\n');
        if ended {
            line.pop();
        }
        if line.len() > MAX_LINE {
            if !ended {
                input
                    .skip_until(b'\n')
                    .map_err(|_| Failure::new(ExitCode::Internal, "cannot read MCP stdin"))?;
            }
            server.reply(&error(&Value::Null, -32700, "Parse error"));
        } else if let Ok(request) = serde_json::from_slice(&line) {
            server.request(&request, &mut initialized);
        } else {
            server.reply(&error(&Value::Null, -32700, "Parse error"));
        }
    }
}

impl Server {
    fn offers(&self, tool: &Tool) -> bool {
        self.session.allow_submit || !tool.submits
    }

    fn instructions(&self) -> String {
        let tools = if self.session.allow_submit {
            SUBMITS
        } else {
            READS
        };
        format!("{PURPOSE} {tools} {WAITING}")
    }

    fn request(self: &Arc<Self>, request: &Value, initialized: &mut bool) {
        let method = request["method"].as_str();
        if request["jsonrpc"] != "2.0" || method.is_none() {
            self.reply(&error(&Value::Null, -32600, "Invalid Request"));
            return;
        }
        let method = method.expect("checked method");
        let empty = json!({});
        let params = request.get("params").unwrap_or(&empty);
        if request.get("id").is_none() && method.starts_with("notifications/") {
            if method == "notifications/cancelled"
                && let Some(flag) = self.calls.lock().unwrap().get(&params["requestId"])
            {
                flag.store(true, Ordering::Release);
            }
            return;
        }
        let id = &request["id"];
        let reply = if !id.is_string() && !id.is_number() {
            error(&Value::Null, -32600, "Invalid Request")
        } else if !params.is_object() {
            error(id, -32602, "Invalid params")
        } else if let Some(version) = params["_meta"].get(VERSION) {
            if !params["_meta"][CAPABILITIES].is_object() || !version.is_string() {
                error(id, -32602, "Invalid params")
            } else if version != VERSIONS[0] {
                json!({"jsonrpc":"2.0","id":id,"error":{
                    "code":-32022,"message":"Unsupported protocol version",
                    "data":{"supported":VERSIONS,"requested":version},
                }})
            } else {
                self.dispatch(id, method, params, true);
                return;
            }
        } else if method == "initialize" {
            *initialized = true;
            let version = params["protocolVersion"]
                .as_str()
                .filter(|version| VERSIONS[1..].contains(version))
                .unwrap_or(VERSIONS[1]);
            result(
                id,
                json!({
                    "protocolVersion":version,"capabilities":{"tools":{}},
                    "serverInfo":info(),"instructions":self.instructions(),
                }),
                false,
            )
        } else if *initialized {
            self.dispatch(id, method, params, false);
            return;
        } else {
            error(id, -32602, "Invalid params")
        };
        self.reply(&reply);
    }

    fn dispatch(self: &Arc<Self>, id: &Value, method: &str, params: &Value, modern: bool) {
        let mut value = match (method, modern) {
            ("server/discover", true) => json!({
                "supportedVersions":VERSIONS,"capabilities":{"tools":{}},
                "instructions":self.instructions(),
            }),
            ("tools/list", _) => {
                let tools: Vec<_> = tools::TOOLS
                    .iter()
                    .filter(|tool| self.offers(tool))
                    .map(|tool| (tool.definition)())
                    .collect();
                json!({"tools":tools})
            }
            ("ping", false) => json!({}),
            ("tools/call", _) => {
                self.call(id, params, modern);
                return;
            }
            _ => {
                self.reply(&error(id, -32601, "Method not found"));
                return;
            }
        };
        if modern {
            value["ttlMs"] = json!(3_600_000);
            value["cacheScope"] = json!("public");
        }
        self.reply(&result(id, value, modern));
    }

    fn call(self: &Arc<Self>, id: &Value, params: &Value, modern: bool) {
        let tool = tools::TOOLS.iter().find(|tool| params["name"] == tool.name);
        if tool.is_some_and(|tool| !self.offers(tool)) {
            self.reply(&error(id, -32602, READ_ONLY));
            return;
        }
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let Some(tool) = tool.filter(|tool| tools::valid_arguments(tool, &arguments)) else {
            self.reply(&error(id, -32602, "Invalid params"));
            return;
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        let refuse = {
            let mut calls = self.calls.lock().unwrap();
            if calls.contains_key(id) {
                Some((-32600, "Request ID is already in use"))
            } else if calls.len() >= MAX_CALLS {
                Some((-32000, "Too many concurrent calls"))
            } else {
                calls.insert(id.clone(), Arc::clone(&cancelled));
                None
            }
        };
        if let Some((code, message)) = refuse {
            self.reply(&error(id, code, message));
            return;
        }

        let call = Call {
            arguments,
            session: Arc::clone(&self.session),
            cancelled,
        };
        let server = Arc::clone(self);
        let request_id = id.clone();
        if thread::Builder::new()
            .spawn(move || server.run_call(&request_id, tool, &call, modern))
            .is_err()
        {
            self.calls.lock().unwrap().remove(id);
            self.reply(&error(id, -32603, "Cannot start a tool call"));
        }
    }

    fn run_call(&self, id: &Value, tool: &Tool, call: &Call, modern: bool) {
        let reply = match (tool.call)(call) {
            Ok(value) => result(
                id,
                json!({
                    "structuredContent":value,
                    "content":[{"type":"text","text":value.to_string()}],
                    "isError":false,
                }),
                modern,
            ),
            Err(ToolFailure::BadRequest(message)) => error(id, -32602, &message),
            Err(ToolFailure::Failed(message) | ToolFailure::Pending(message)) => result(
                id,
                json!({
                    "content":[{"type":"text","text":message}],"isError":true,
                }),
                modern,
            ),
        };
        let mut output = self.output.lock().unwrap();
        self.calls.lock().unwrap().remove(id);
        if !call.cancelled.load(Ordering::Acquire) {
            write_reply(&mut output, &reply);
        }
    }

    fn reply(&self, value: &Value) {
        write_reply(&mut self.output.lock().unwrap(), value);
    }
}

fn write_reply(output: &mut File, value: &Value) {
    let mut line = value.to_string().into_bytes();
    line.push(b'\n');
    if output
        .write_all(&line)
        .and_then(|()| output.flush())
        .is_err()
    {
        print_err(format_args!("aspc: cannot write MCP stdout"));
    }
}

fn info() -> Value {
    json!({"name":"airspace","version":CLIENT_VERSION})
}

fn result(id: &Value, mut value: Value, modern: bool) -> Value {
    if modern {
        value["resultType"] = json!("complete");
        value["_meta"] = json!({"io.modelcontextprotocol/serverInfo":info()});
    }
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
