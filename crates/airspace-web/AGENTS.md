# airspace-web

- CSS, JavaScript, fonts and icons are compiled into the daemon, so a change shows only after a
  rebuild and a restart. A new file is served only once `src/assets.rs` includes it.
- The Content-Security-Policy in `src/http.rs` blocks inline scripts and anything loaded from
  another origin.
- To view a change, run `bash crates/airspace-web/demo/start.sh`. It builds both binaries, starts a
  throwaway daemon with sample data at `http://127.0.0.1:7499` and runs until Ctrl-C. It needs `jq`.
- `demo/start.sh --smoke` checks the demo pages and exits. No test or CI job runs it, so run it
  after changing page text or markup.
- `DESIGN.md` at the root rules the look and the copy.
