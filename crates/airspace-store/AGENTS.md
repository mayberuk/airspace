# airspace-store

- A ledger written by an older build must still open. One complete line that does not decode stops
  `Ledger::open`, and so the daemon.
- A new field on a ledger record needs `#[serde(default)]`. Do not remove or rename a field or a
  variant. This also covers the types that records hold from `airspace-proto` and `airspace-model`;
  `Request` rejects unknown fields.
- No environment value is written to disk. `record_bytes` empties every map named `env`, so write
  JSON through `json_line` or `write_json`, never with `serde_json` directly.
- That clearing goes by name: values held under any other field name are written as they are.
