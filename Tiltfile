# -*- mode: Python -*-
#
# Project Aether — local build/test watch for Tilt.
#
# This Tiltfile uses only `local_resource` (no Kubernetes) to give a live,
# web-based dashboard of the Rust workspace build, tests, and lints. It is meant
# to run on the build host (ms02) so changes pushed/synced to the repo trigger
# recompiles and the results are visible over the network.
#
# Run it on the build host:
#     tilt up --host 0.0.0.0 --port 10750 --stream
# then open http://ms02:10750 from your workstation.
#
# (A systemd --user unit that does exactly this lives in deploy/tilt/.)

# Cargo rewrites target/ on every build, and coverage/test runs drop artifacts at
# the repo root. Exclude all of that from file watching — otherwise a build's own
# output retriggers the watch and you get an endless build -> test storm.
watch_settings(ignore = [
    'target',                   # workspace build output (the main culprit)
    '**/target',                # crate-local target/ dirs (e.g. pact JSON output)
    '.git',
    '.idea',
    '.mypy_cache',
    '.ruff_cache',
    'cobertura.xml',            # written by `just coverage`
    '.coverage-baseline.json',
    'commit.log',
    '**/*.rs.bk',               # rustfmt backups
    '.nfs*',                    # NFS temp artifacts
])

# Paths whose changes should trigger a rebuild / retest. Keep this to things
# that actually exist in the tree so Tilt doesn't warn about missing deps.
watched_deps = [
    'Cargo.toml',
    'Cargo.lock',
    'crates',
    'proto',
    'clippy.toml',
]

# 1) Compile the whole workspace, including test/bench targets so that
#    test-compilation failures show up here too.
local_resource(
    name = 'build',
    cmd = 'cargo build --workspace --all-targets',
    deps = watched_deps,
    labels = ['aether'],
)

# 2) Run the test suite. Prefer nextest (parallel); fall back to cargo test if
#    nextest isn't installed on the host. Waits for a successful build first.
local_resource(
    name = 'test',
    cmd = 'cargo nextest run --workspace --all-targets 2>/dev/null || cargo test --workspace',
    deps = watched_deps,
    resource_deps = ['build'],
    labels = ['aether'],
)

# 3) Clippy gate. Left as a MANUAL trigger (click ↻ in the UI) because
#    `-D warnings` is strict and you won't always want it on every keystroke.
local_resource(
    name = 'clippy',
    cmd = 'cargo clippy --workspace --all-targets -- -D warnings',
    deps = watched_deps,
    resource_deps = ['build'],
    labels = ['aether'],
    trigger_mode = TRIGGER_MODE_MANUAL,
    auto_init = False,
)

# 4) Coverage report. Manual only — it's the slowest, and matches `just coverage`.
local_resource(
    name = 'coverage',
    cmd = 'hack/cargo-coverage.sh',
    deps = watched_deps,
    labels = ['aether'],
    trigger_mode = TRIGGER_MODE_MANUAL,
    auto_init = False,
)

print("Aether Tilt watch ready — build + test auto-run; clippy + coverage are manual.")
