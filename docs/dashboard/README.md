# Airspace dashboard

| From | Open |
| --- | --- |
| Daemon host | `http://127.0.0.1:7461` |
| SSH | Run `ssh -N -L 7461:127.0.0.1:7461 user@host`, then open `http://127.0.0.1:7461` locally. |
| Tailnet | On the daemon host, run `tailscale serve --bg http://127.0.0.1:7461`. List the tailnet name it prints in `hosts`, then open its HTTPS address. |
| Reverse proxy | Point the proxy at `http://127.0.0.1:7461`, list the name browsers use in `hosts`, then open `https://` with that name. |
| LAN | Set `lan = "192.168.1.10:7461"` under `[dashboard]` using the host's LAN address, then open `http://192.168.1.10:7461`. LAN access is off by default. It uses plain HTTP, so the token and session cookie cross the LAN unencrypted. |

`[dashboard]` changes take effect on the next daemon restart.

## Tailscale serve and reverse proxies

The dashboard answers only to its loopback and listen addresses and to the names in `hosts`. Any other `Host` header gets status 421.

```toml
[dashboard]
hosts = ["dashboard.example.com", "proxy.example.com:8443"]
```

- `name` accepts that host with no port, port 80 or port 443. Write the bare name for the usual ports, because browsers leave them out.
- `name:port` accepts that pair only.
- An entry has no scheme, path, wildcard or white space. The daemon refuses to start otherwise.

The daemon does not serve TLS, so the proxy ends it and forwards plain HTTP. The proxy must pass the browser's `Host` header through unchanged (in nginx, `proxy_set_header Host $http_host;`) and must not buffer the `/events` stream. `X-Forwarded-Host` and `X-Forwarded-Proto` are ignored.

A listed name grants no access by itself: every view still needs the token or a signed-in session.

## Signing in

Run `aspc dashboard token` on the daemon host to mint and print the token. Paste it into the sign-in page and select **Unlock**. The browser then holds a session cookie, not the token. The cookie is `HttpOnly` and `SameSite=Strict`, and also `Secure` when you sign in over HTTPS.

A session ends after `session_idle_timeout` (default 1 hour) without a request, after `session_absolute_timeout` (default 12 hours), or when the daemon restarts. Run `aspc dashboard token --rotate` to replace the token and end every session.

A remote caller can never submit a run, gate, or repro, attach to a request, mint or rotate a token, or change any `dashboard.*` setting, even with a valid token.

## Demo

The demo uses Bash, Cargo, Python 3, jq, curl, flock, and GNU timeout. Run from the checkout root.

```bash
bash crates/airspace-web/demo/start.sh
```

Wait for the script to print `Dashboard http://127.0.0.1:7499`, then open that URL. For the idle view, run `bash crates/airspace-web/demo/seed.sh idle` in another terminal. Pass the printed demo state directory after `idle` to select a session. Stop the demo with Ctrl+C.

To check the dashboard and stop the demo automatically, run `bash crates/airspace-web/demo/start.sh --smoke`.
