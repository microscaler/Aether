# Remote build-watch on ms02 (Tilt)

This sets up a [Tilt](https://tilt.dev) dashboard on the build host (**ms02**) that
recompiles and re-tests the Aether workspace whenever the source changes, and
serves the results as a web UI you can watch from your workstation over the
network. It runs as a `systemd --user` service so it survives logout and restarts
on failure.

There is **no Kubernetes** involved — the [`Tiltfile`](../../Tiltfile) uses only
`local_resource`s wrapping `cargo`.

## What runs

| Resource   | Command                                             | Mode        |
| ---------- | --------------------------------------------------- | ----------- |
| `build`    | `cargo build --workspace --all-targets`             | auto        |
| `test`     | `cargo nextest run … \|\| cargo test`               | auto (after build) |
| `clippy`   | `cargo clippy --workspace --all-targets -- -D warnings` | manual  |
| `coverage` | `hack/cargo-coverage.sh`                             | manual      |

`build` and `test` re-run automatically on changes under `crates/`, `proto/`,
`Cargo.toml`, `Cargo.lock`, and `clippy.toml`. `clippy` and `coverage` are manual
(click the ↻ button in the UI) so they don't fire on every keystroke.

## Prerequisites on ms02

```bash
# Rust toolchain (rustup) + nextest for fast parallel tests:
cargo install cargo-nextest --locked

# Tilt (installs to /usr/local/bin):
curl -fsSL https://raw.githubusercontent.com/tilt-dev/tilt/master/scripts/install.sh | bash
tilt version
```

## Pick a free port

The unit uses web UI port **10750**. Confirm nothing else is using it on ms02:

```bash
ss -tlnp | grep 10750   # any output => port is taken, choose another
```

If it's taken, edit `ExecStart=… --port <PORT>` in `tilt-aether.service` and use
`<PORT>` everywhere below.

## Install & start the service

```bash
# From your Aether checkout on ms02:
mkdir -p ~/.config/systemd/user
cp deploy/tilt/tilt-aether.service ~/.config/systemd/user/

# Adjust WorkingDirectory in the unit if your checkout isn't at
# ~/Workspace/microscaler/Aether.

# Let --user services keep running without an active login session:
loginctl enable-linger "$USER"

systemctl --user daemon-reload
systemctl --user enable --now tilt-aether.service

# Watch it come up:
journalctl --user -u tilt-aether -f
```

Then open **http://ms02:10750** (or your chosen port) from your workstation.

## Everyday use

```bash
systemctl --user restart tilt-aether     # after changing the unit
systemctl --user stop tilt-aether        # pause the watcher
systemctl --user status tilt-aether      # health
journalctl --user -u tilt-aether -f      # live logs (build/test output)
```

## Notes

- If the dashboard shows a Kubernetes "no cluster" banner, ignore it — this setup
  is intentionally local-only.
- The build host must have a working `cargo`/`rustc` on `PATH`. The unit prepends
  `~/.cargo/bin` and sets `CARGO_HOME`/`RUSTUP_HOME`; adjust if your toolchain
  lives elsewhere.
- Firewall: to reach the UI from your workstation, ms02 must allow inbound TCP on
  the chosen port (e.g. `sudo ufw allow 10750/tcp`).
