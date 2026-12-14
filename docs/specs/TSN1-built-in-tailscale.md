# TSN1: Built-in Tailscale (the server joins the tailnet as its own device)

Status: implemented 2026-12-14 (see *As built* at the end). Written 2026-12-14 against T3 Code
`1068d8a6`. Kiln-only: T3 has nothing like it, and nothing changes on the wire.

## Problem Statement

To reach my Kiln server from my phone or another machine I either open the port to every network
the machine is on (`0.0.0.0:3774`, plain HTTP) or install and sign in to Tailscale on that machine
and pass `--base-url` by hand. Plain HTTP shuts out the parts of T3 that need HTTPS: the hosted
`app.t3.codes`, OAuth on `/mcp`, live device video on phones. T3's own answer,
`t3 serve --tailscale-serve`, needs Tailscale installed and rewrites the machine's global
`tailscale serve` config on port 443. Headless boxes (a VPS, a container, a work machine signed in
to another tailnet) are the awkward case either way.

## Solution

With `--tailscale` (or a switch in Settings → Sharing & access), the server joins my tailnet as its
own device using Tailscale built into Kiln, as Rex does
(<https://www.superlogical.com/rex/docs/linux/remote-access#built-in-tailscale>). The machine needs
no Tailscale install. The device is named `kiln` unless I choose another name, and serves
`https://kiln.<tailnet>.ts.net` with a real Let's Encrypt certificate. The first start prints a
sign-in link (log, `kiln-server status`, the app); an auth key signs in without a browser. The
login is kept, so the key is needed once. The usual listener can stay on loopback: the tailnet
device is then the only way in from outside, and pairing still gates every client.

The tailnet must have MagicDNS and HTTPS certificates turned on.

## What Kiln has and what is missing

Has:

- One axum router served through `listener::SwitchableListener` with
  `ConnectInfo<RemoteAddr>` (`kiln-server/src/lib.rs`, `listener.rs`), and runtime rebinding
  between loopback and `0.0.0.0` (`Server::rebind`, the app's `network.rs` exposure modes).
- Tailnet-aware checks that read the caller's address: access requests accept `100.64.0.0/10` and
  `fd7a:115c:a1e0::/48` and name the node via `tailscale status --json`
  (`peer/access_requests.rs`); peer links allow plain HTTP only to loopback and tailnet hosts
  (`peer/links.rs`).
- *Find machines* reads Tailscale peers from the CLI and probes ports 3773/3774
  (`kiln-client/src/discovery.rs`, `DEFAULT_PORTS`).
- `auth pairing create --base-url` for the address put in the link (`cli.rs`).

Missing: an embedded Tailscale node, a TLS listener on it, the sign-in flow, a `status` command,
settings and UI, and discovery of Kiln devices that answer on 443.

## User Stories

1. As a Kiln user, I want `kiln-server serve --tailscale` to put the server on my tailnet without installing Tailscale, so that headless machines and containers are reachable.
2. As a Kiln user, I want the server's address to be `https://<name>.<tailnet>.ts.net` with a valid certificate, so that the hosted web app, `/mcp` OAuth and phone video work.
3. As a Kiln user, I want the device named `kiln` by default and `--tailscale-hostname NAME` to change it, so that several servers can share a tailnet.
4. As a Kiln user, I want the sign-in link shown in the log, in `kiln-server status` and in the app, so that I can sign in from anywhere.
5. As a headless user, I want `--tailscale-auth-key-file FILE` (or `-` for standard input) to sign in without a browser, so that provisioning can be scripted. The key is never put on the command line or in the log.
6. As a Kiln user, I want the login kept in `~/.kiln/tailscale/`, so that restarts don't sign in again.
7. As a Kiln user, I want to keep the normal listener on loopback while the tailnet device is on, so that nothing on my LAN or café Wi-Fi can reach the port.
8. As a desktop app user, I want a "Built-in Tailscale" switch in Settings → Sharing & access, separate from network access, with the device name, sign-in button, status and address, so that I can turn it on without a terminal.
9. As a desktop app user, I want turning it off to take the device off the tailnet without restarting the server, so that running turns carry on.
10. As a Kiln user, I want pairing links and QR codes to use the `ts.net` HTTPS address when the device is up, so that my phone pairs over the route that works away from home.
11. As a Kiln user, I want *Find machines* to find Kiln devices that answer on `https://<name>.ts.net`, so that a tailnet-only server shows up.
12. As the owner, I want callers through the tailnet device seen with their tailnet address, so that access-request and link rules treat them as tailnet callers, never as this machine.
13. As the owner, I want access requests to name the tailnet device and user from the node itself, so that the prompt says who is asking even when the CLI isn't installed.
14. As a user whose tailnet lacks MagicDNS or HTTPS certificates, I want a clear error saying which to turn on, so that I know what to fix in the admin console.
15. As a screen-reader user, I want the switch, the sign-in button and the copy-address button named and operable through accessibility actions.

## Implementation Decisions

### Library: libtailscale, behind a seam

Checked 2026-12-14:

| Option | HTTPS cert | WhoIs | Sign-in URL | Verdict |
|---|---|---|---|---|
| `libtailscale` (Tailscale's tsnet as a C archive) | via LocalAPI | via LocalAPI | via status | **Use.** Production tsnet. Needs Go to build; embeds a Go runtime. |
| `rsnet` 0.2 (third-party async wrapper of libtailscale) | `listen_native_tls` | `whois` | via status | Reference for the spike; small and new, don't depend on it unpinned. |
| `tailscale` crate / tailscale-rs 0.7.1 (official pure Rust) | no | not documented | not documented | Not yet: "do not use in production", unaudited, no MagicDNS, no certificates. |

libtailscale's C API: `tailscale_new`, `set_dir`, `set_hostname`, `set_authkey`,
`set_control_url`, `set_ephemeral`, `set_logfd`, `start`, `up` (blocks until usable), `listen`,
`accept` (returns a connection fd), `getremoteaddr`, `getips`, `loopback` (SOCKS5 + LocalAPI on
loopback with credentials), `close`, `errmsg`. There is no ListenTLS: get the certificate from the
LocalAPI (`/localapi/v0/cert/<domain>?type=pair`) and terminate TLS in Rust with `rustls`
(already in the tree through `reqwest`), reloading before expiry; read the sign-in URL
(`AuthURL`, `BackendState`) and `CertDomains` from the LocalAPI status; WhoIs from
`/localapi/v0/whois?addr=`. Call `start`, not `up`, so the sign-in URL can be shown while waiting.

### Modules

- **New crate `kiln-tailnet`**, behind a `tailscale` cargo feature on `kiln-server` and `kiln-app`.
  Its `build.rs` builds a pinned libtailscale with `go build -buildmode=c-archive` (clear error when
  Go is missing; links CoreFoundation and Security on macOS). Small interface, no libtailscale types
  leaking out:
  - `Node::start(Config { dir, hostname, auth_key }) -> Node`
  - `node.status() -> NeedsLogin { url } | Starting | Running { dns_name, ips } | Failed { reason }`, plus a watch for changes
  - `node.listen_tls(443) -> TailnetListener` (an `axum::serve::Listener` whose address is the caller's tailnet `SocketAddr`)
  - `node.whois(addr) -> Option<{ node, user }>`
  - `node.close()`

  tailscale-rs can replace the inside later without touching callers.
- **`kiln-server`**: `ServerOptions.tailscale: Option<TailscaleOptions>`. A second
  `axum::serve` over the tailnet listener with the same router, state, graceful shutdown and
  `ConnectInfo<RemoteAddr>`. `Server::set_tailscale(Option<TailscaleOptions>)` starts or closes the
  node at runtime, as `rebind` does for the address. While it runs the auth descriptor's policy is
  `RemoteReachable` even if the bind host is loopback. The tailnet status goes into
  `server-runtime.json` so `status` and the app can read it. Access requests use `whois` when the
  node is running and fall back to the CLI lookup otherwise.
- **`kiln-client`**: discovery also probes `https://<MagicDNS name>/` (443) for tailnet peers.
- **`kiln-app`**: the switch and fields in Sharing & access, saved under a Kiln-only key in
  `desktop-settings.json` (unknown to T3, ignored by it); the model maps node status to the view.

### CLI (Rex's flags)

- `kiln-server serve --tailscale [--tailscale-hostname NAME] [--tailscale-auth-key-file FILE|-]`.
  `--host` still picks the normal listener; recommend `--host 127.0.0.1` with `--tailscale` in the
  README.
- `kiln-server status`: state from `server-runtime.json`, including the tailnet address or the
  sign-in link.
- `auth pairing create`: without `--base-url`, use `https://<dns_name>` when the node is running.

### Security

- The state dir holds the node key: create `~/.kiln/tailscale/` with mode `0700`.
- Never log the auth key; read it from the file or standard input once and pass it only to the
  node.
- Never let a tailnet caller look local: `RemoteAddr` on the tailnet listener is always the caller's
  tailnet address, never loopback (libtailscale proxies internally; check `getremoteaddr`).
- Pairing, sessions and scopes are unchanged: tailnet ACLs decide who can reach the device, Kiln
  auth decides what they may do.

## Testing Decisions

- **Spike first** (a throwaway branch, not merged): serve the real router on macOS and Linux
  through libtailscale + `rustls`, connect the T3 mobile app to `https://kiln.<tailnet>.ts.net`,
  and record the binary size added, build time, and whether the Go runtime and tokio get along
  under load and on shutdown (signal handling, `close` during accepts). Report back before step 2.
  If embedding misbehaves, fall back to a small Go sidecar process forwarding to loopback with the
  PROXY protocol so callers' addresses survive.
- Server and app tests use a fake `kiln-tailnet` node (status sequences, a listener fed by a
  local socket pair with a chosen tailnet address) behind the same interface.
- Server: a caller through the tailnet listener has its tailnet address in `RemoteAddr`
  (access requests accept it as tailnet, link-back sees it); the descriptor is `RemoteReachable`
  while the node runs; turning the node off mid-session leaves loopback clients and running turns
  alone; pairing links use the `ts.net` address.
- CLI: the auth key from a file and from standard input reaches the node and never the log.
- Optional end-to-end test against Headscale via `set_control_url` (plain listen only: Headscale
  issues no `ts.net` certificates), and a real-tailnet test gated on an auth key in an environment
  variable; neither runs by default.
- App: the switch, sign-in button and copy button checked in the accessibility tree with
  `agent-desktop`.

## Out of Scope

- Funnel (public internet exposure).
- Tailscale Services / tags management, Taildrop, Tailscale SSH.
- Using tailnet identity to skip pairing.
- Builds without Go: the feature is off there; the release builds turn it on.

## As built (2026-12-14)

Deviations from the decisions above, and why:

- **Our own Go shim instead of vendoring libtailscale** (`kiln-tailnet/go/kiln_tailnet.go`, on
  `tailscale.com` v1.106.3, modelled on libtailscale). It lets tsnet's own `ListenTLS` terminate TLS:
  tsnet fetches and renews the certificate and checks MagicDNS and HTTPS itself, so there is no
  rustls reload loop. Accept is a blocking call that returns a socket-pair end plus the caller's
  `ip:port` (libtailscale drops the port). Errors come back per call, not per node.
- **No WhoIs call**: `whois` reads the peer list of the node's own status (the JSON of
  `tailscale status --json`), polled each second until signed in and every 5 s after.
- **`Status` gains `NeedsApproval`** (signed in, the admin must approve the device) and `Stopped`.
- **Built with `ts_omit_logtail`**: the embedded node uploads no logs to Tailscale.
  `KILN_TAILSCALE_VERBOSE=1` prints them to stderr.
- **The auth policy is `RemoteReachable` while the device serves** (`Running`), not while it is
  merely switched on.
- **A launcher that fails does not stop the server**: it serves on, and `server-runtime.json` (and
  `status`, the app) say why the device is missing. The CLI still refuses `--tailscale` up front
  in a build without the feature.
- **Discovery** probes a tailnet peer's MagicDNS name at `https://<name>` before its ports, so an
  https answer (this feature, or T3's `--tailscale-serve`) is the address kept.
- The packaging scripts turn the feature on when Go (or `KILN_GO`) is found.
- **Default name `kiln-<machine>`** instead of `kiln` (story 3), so several machines on one tailnet
  don't all ask for `kiln` and end up as `kiln-1`, `kiln-2`. Names are made DNS labels
  (`Work Mac` → `work-mac`). The app has a *Device name* field (saved only when changed from the
  default, so the default follows a renamed machine); renaming a device that is on restarts the
  node, and tsnet's start sends the new name (`ipn.Options.UpdatePrefs` overrides the stored
  prefs), unless the name was set by hand in the admin console.

Spike results (macOS 26 arm64, Go 1.27.5, this machine's tailnet):

- Real sign-in through the link, then `https://kiln-tsn1-test.<tailnet>.ts.net` served the T3
  descriptor with a Let's Encrypt certificate. The first request waited about 35 s for the
  certificate; later ones were immediate. Pairing over it worked (`/oauth/token`, bearer session,
  WebSocket ticket), and so did a `wss://` upgrade (101). The policy read `remote-reachable` there
  and `loopback-browser` before sign-in.
- Size: release `kiln-server` 48.9 MB → 71.5 MB (+22.6 MB). Cold Go build of the archive: about
  18 s; a warm cargo rebuild doesn't touch it.
- Go runtime with tokio: SIGTERM and Ctrl-C end the process normally (the server took the device
  off the tailnet and exited within a second); no signal trouble seen.
- Not done: the T3 mobile app on a phone over the `ts.net` address, Linux, Headscale, and the
  `agent-desktop` accessibility check (the switch and sign-in button are checked by accessible
  name in the GPUI test instead).

Known limits: linking back to a caller that came in through the device dials its tailnet address
from the OS network, which fails on a machine without Tailscale installed; and *Find machines* only
sees tailnet peers when the Tailscale CLI is installed.
