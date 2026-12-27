# aspc

- Commands, flags, help text and exit codes are a contract with scripts and agents, written down in
  `docs/contract.md`. Change the document with the code.
- Exit codes are defined in `crates/airspace-proto/src/exit.rs`.
- `just docs-check` fails when a document it reads names a command, flag or error code that `aspc`
  lacks, or when the contract's exit-code table and `exit.rs` name different codes.
- The site's commands are checked separately: after changing a command or flag, run
  `sh site/check-commands.sh target/debug/aspc`. No CI job or `just` recipe runs it.
