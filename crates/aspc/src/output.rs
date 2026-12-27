use std::fmt;
use std::io::{self, ErrorKind, Write as _};

use airspace_proto::ExitCode;

use crate::Failure;

/// Prints `text` and a newline. A reader that has had enough ends the command successfully.
pub fn print_out(text: &str) -> Result<(), Failure> {
    match write_out(text) {
        Err(error) if error.kind() == ErrorKind::BrokenPipe => std::process::exit(0),
        written => {
            written.map_err(|error| Failure::new(ExitCode::Internal, format!("stdout: {error}")))
        }
    }
}

/// For a job being followed: a lost reader must neither cancel it nor change its exit code.
pub fn print_following(text: &str) {
    let _ = write_out(text);
}

fn write_out(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{text}")?;
    stdout.flush()
}

pub fn print_err(args: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{args}");
}
