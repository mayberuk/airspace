#![deny(unsafe_code)]

pub mod exit;
pub mod framing;
pub mod messages;

pub use exit::{ExitCode, for_error_code};
pub use framing::{MAX_LINE_BYTES, read_line, write_line};
pub use messages::*;

pub const PROTOCOL: u32 = 1;
pub const MIN_PROTOCOL: u32 = 1;

pub fn server_hello(client_proto: u32, server_version: impl Into<String>, pid: u32) -> Message {
    if (MIN_PROTOCOL..=PROTOCOL).contains(&client_proto) {
        Message::Response(Response::Hello {
            proto: PROTOCOL,
            min_proto: MIN_PROTOCOL,
            submission_tokens: true,
            submission_fingerprints: true,
            repro_env_guard: true,
            server_version: server_version.into(),
            pid,
        })
    } else {
        Message::Response(Response::Error {
            code: "version_skew".into(),
            message: format!(
                "client protocol {client_proto} is outside the server range {MIN_PROTOCOL}..={PROTOCOL}"
            ),
        })
    }
}
