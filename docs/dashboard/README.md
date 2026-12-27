# Airspace dashboard

On the Linux machine running airspace, open `http://127.0.0.1:7461` and sign in with the token from `aspc dashboard token` to view jobs and waits. From another device, use one of these routes:

| From | Open |
| --- | --- |
| Private Tailscale network | On the Linux machine, run `tailscale serve --bg http://127.0.0.1:7461`. Add the host name it prints to [`hosts`](#tailscale-serve-and-reverse-proxies), then open its HTTPS address. |
| SSH tunnel | Run `ssh -N -L 7461:127.0.0.1:7461 user@host`, then open `http://127.0.0.1:7461` locally. |
| Reverse proxy | Point the proxy at `http://127.0.0.1:7461`, add the name browsers use to [`hosts`](#tailscale-serve-and-reverse-proxies), then open its HTTPS address. |
| Same local network | Follow the [LAN setup](#lan-setup) below. |

`[dashboard]` changes take effect on the next daemon restart.

## LAN setup

Set `lan = "192.168.1.10:7461"` under `[dashboard]` in `machine.toml` using the host's LAN address. Run this on the host:

```sh
systemctl --user restart airspace.service
```

Open `http://192.168.1.10:7461`, using the same address. LAN access is off by default. It uses plain HTTP, so the token and session cookie cross the network unencrypted.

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

<a id="signing-in"></a>

## Unlock controls

On the Linux machine running airspace, print the dashboard token:

```sh
aspc dashboard token
```

Paste it into the sign-in page and select **Unlock** to view the dashboard and use its controls. The browser stores a session cookie marked `HttpOnly` and `SameSite=Strict`, plus `Secure` when you sign in over HTTPS.

A session ends after `session_idle_timeout` (default 1 hour) without a request, after `session_absolute_timeout` (default 12 hours), or when the daemon restarts. Run `aspc dashboard token --rotate` to replace the token and end every session.

From the browser, you can prove that a serial-lane entry runs in parallel again. Submitting arbitrary jobs, gates or shard reruns, attaching to a request, creating or rotating a token, and changing dashboard settings all require the local client.

## Demo

The demo uses Bash, Cargo, Python 3, jq, curl, flock, and GNU timeout. Run from the checkout root.

```bash
bash crates/airspace-web/demo/start.sh
```

Wait for the script to print `Dashboard http://127.0.0.1:7499`, then open that URL. For the idle view, run `bash crates/airspace-web/demo/seed.sh idle` in another terminal. Pass the printed demo state directory after `idle` to select a session. Stop the demo with Ctrl+C.

To check the dashboard and stop the demo automatically, run `bash crates/airspace-web/demo/start.sh --smoke`.
