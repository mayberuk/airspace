# Airspace dashboard

| From | Open |
| --- | --- |
| Linux machine running airspace | `http://127.0.0.1:7461` |
| Private Tailscale network | On the Linux machine, run `tailscale serve --bg http://127.0.0.1:7461`. Open the HTTPS address it prints. |
| SSH | Run `ssh -N -L 7461:127.0.0.1:7461 user@host`, then open `http://127.0.0.1:7461` locally. |
| Same local network | Follow the [LAN setup](#lan-setup) below. |

## LAN setup

Set `lan = "192.168.1.10:7461"` under `[dashboard]` in `machine.toml` using the host's LAN address. Run this on the host:

```sh
systemctl --user restart airspace.service
```

Open `http://192.168.1.10:7461`, using the same address. LAN access uses plain HTTP and sends the dashboard token unencrypted.

## Unlock controls

On the Linux machine running airspace, print the dashboard token:

```sh
aspc dashboard token
```

Paste it into the **Dashboard token** form and select **Unlock**. Run `aspc dashboard token --rotate` to replace it.

A remote caller can never submit a run, gate, or repro, attach to a request, mint or rotate a token, or change any `dashboard.*` setting, even with a valid token.

## Demo

The demo uses Bash, Cargo, Python 3, jq, curl, flock, and GNU timeout. Run from the checkout root.

```bash
bash crates/airspace-web/demo/start.sh
```

Wait for the script to print `Dashboard http://127.0.0.1:7499`, then open that URL. For the idle view, run `bash crates/airspace-web/demo/seed.sh idle` in another terminal. Pass the printed demo state directory after `idle` to select a session. Stop the demo with Ctrl+C.

To check the dashboard and stop the demo automatically, run `bash crates/airspace-web/demo/start.sh --smoke`.
