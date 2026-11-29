<img src="assets/icon.svg" width="64" height="64" alt="">

# t3-rust

Created in [T3 Code](https://t3.codes).

## Running the server and pairing a phone

```sh
cargo run -p t3-server --bin t3r-server -- serve            # 0.0.0.0:3774, state in $T3R_HOME or ~/.t3r
cargo run -p t3-server --bin t3r-server -- auth pairing create   # QR + pairing link, valid 5 minutes
```

Scan the QR code with the T3 Code mobile app (or enter the host and token by hand). The default port
is **3774**, so a real T3 Code install on 3773 is unaffected. `--base-url http://<host>:<port>`
overrides the address put in the link (e.g. a Tailscale name). Home directory contents:
`environment-id`, `auth.sqlite` (pairing codes, sessions, signing key), `server-runtime.json`.
