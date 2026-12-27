use serde_json::{Value, json};

use super::{Tool, read, submit};

/// Ids name folders, so a real one has at most 255 bytes. A longer one could fill the socket of a
/// daemon that stopped reading, and that send has no deadline.
pub const MAX_ID_LENGTH: u64 = 1024;

pub const TOOLS: [Tool; 8] = [
    Tool {
        name: "status",
        definition: || {
            definition(
                "status",
                "Read the scheduler's current status.",
                &json!({}),
                &[],
            )
        },
        call: read::status,
        submits: false,
    },
    Tool {
        name: "queue",
        definition: || {
            definition(
                "queue",
                "Read a page of the job queue.",
                &json!({"after":{"type":"string"},"limit":integer(1, 200, 50)}),
                &[],
            )
        },
        call: read::queue,
        submits: false,
    },
    Tool {
        name: "why",
        definition: || {
            definition(
                "why",
                "Read the most recent waits and how the request ended.",
                &json!({"id":id()}),
                &["id"],
            )
        },
        call: read::why,
        submits: false,
    },
    Tool {
        name: "result",
        definition: || {
            definition(
                "result",
                "Read the request's state and optionally wait for it to finish.",
                &json!({"id":id(),"wait_seconds":integer(0, 50, 0)}),
                &["id"],
            )
        },
        call: read::result,
        submits: false,
    },
    Tool {
        name: "log",
        definition: || {
            definition(
                "log",
                "Read output bytes. For a gate, give the step, and the shard if it is not the first; shards count from 1. A running run's log holds its output so far.",
                &json!({
                    "id":id(),
                    "step":{"type":"string","minLength":1},
                    "shard":integer(0, u64::from(u32::MAX), 1),
                    "offset":{"type":"integer","minimum":0},
                    "max_bytes":integer(1, 65_536, 16_384),
                }),
                &["id"],
            )
        },
        call: read::log,
        submits: false,
    },
    Tool {
        name: "run",
        definition: || {
            submitting(
                "run",
                "Submit a program as a job and return its handle at once. argv is the program and its arguments; no shell reads them. The job runs as the user, outside the agent's sandbox. cwd is a folder in the server's root. threads is N or A..B, such as 4 or 2..8. mem is a size such as 8GiB; a job that goes above it can be stopped.",
                &json!({
                    "argv":{"type":"array","items":string(),"minItems":1},
                    "cwd":string(),"threads":string(),"mem":string(),"label":string(),
                }),
                &["argv"],
                true,
            )
        },
        call: submit::run,
        submits: true,
    },
    Tool {
        name: "gate",
        definition: || {
            submitting(
                "gate",
                "Submit a gate that the airspace.toml of repo declares and return its handle at once. Its steps run as the user, outside the agent's sandbox. repo is a folder in the server's root. steps limits the gate to those steps and what they need. base also checks the test files changed since that revision.",
                &json!({
                    "repo":string(),"name":string(),"steps":{"type":"array","items":string()},
                    "base":string(),"label":string(),
                }),
                &[],
                true,
            )
        },
        call: submit::gate,
        submits: true,
    },
    Tool {
        name: "cancel",
        definition: || {
            submitting(
                "cancel",
                "Cancel the request that a handle from run or gate names, and return its result. A running job is stopped.",
                &json!({"handle":string(),"reason":string()}),
                &["handle"],
                false,
            )
        },
        call: submit::cancel,
        submits: true,
    },
];

fn definition(name: &str, description: &str, properties: &Value, required: &[&str]) -> Value {
    json!({
        "name":name,"description":description,
        "inputSchema":{
            "type":"object","properties":properties,"required":required,"additionalProperties":false,
        },
        "annotations":{"readOnlyHint":true,"openWorldHint":false},
    })
}

fn submitting(
    name: &str,
    description: &str,
    properties: &Value,
    required: &[&str],
    open_world: bool,
) -> Value {
    let mut definition = definition(name, description, properties, required);
    definition["annotations"] =
        json!({"readOnlyHint":false,"destructiveHint":true,"openWorldHint":open_world});
    definition
}

fn string() -> Value {
    json!({"type":"string"})
}

fn id() -> Value {
    json!({"type":"string","minLength":1,"maxLength":MAX_ID_LENGTH})
}

fn integer(minimum: u64, maximum: u64, default: u64) -> Value {
    json!({"type":"integer","minimum":minimum,"maximum":maximum,"default":default})
}

pub fn valid_arguments(tool: &Tool, arguments: &Value) -> bool {
    let Some(arguments) = arguments.as_object() else {
        return false;
    };
    let definition = (tool.definition)();
    let schema = &definition["inputSchema"];
    let required = schema["required"].as_array().expect("required fields");
    required
        .iter()
        .all(|key| arguments.contains_key(key.as_str().expect("field name")))
        && arguments.iter().all(|(name, value)| {
            let field = &schema["properties"][name];
            match field["type"].as_str() {
                Some("string") => value.as_str().is_some_and(|value| {
                    let length = value.chars().count() as u64;
                    length >= field["minLength"].as_u64().unwrap_or(0)
                        && length <= field["maxLength"].as_u64().unwrap_or(u64::MAX)
                }),
                Some("array") => value.as_array().is_some_and(|items| {
                    items.len() as u64 >= field["minItems"].as_u64().unwrap_or(0)
                        && items.iter().all(Value::is_string)
                }),
                Some("integer") => value.as_u64().is_some_and(|value| {
                    value >= field["minimum"].as_u64().unwrap_or(0)
                        && value <= field["maximum"].as_u64().unwrap_or(u64::MAX)
                }),
                _ => false,
            }
        })
}
