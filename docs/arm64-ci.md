# aarch64 support (issue #169)

omavrything ships for two architectures: x86_64 (the primary target, where the
release is built natively) and aarch64 (cross-compiled on the x86_64 build
server, with a native arm64 CI job for tests). This document describes what
runs where, and how to register the arm64 runner.

## What runs where

| Stage | x86_64 (self-hosted Arch runner) | arm64 (Raspberry Pi 4, Debian) |
|---|---|---|
| PR validation | hosted jobs; plus `cross-check aarch64` — `cargo check --target aarch64-unknown-linux-gnu` (installs `aarch64-linux-gnu-gcc`: C-compiling build scripts like alloca's probe the target CC even without linking) | — |
| Push CI (develop/main) | full suite; plus `cross-check` | `test-arm64`: fmt, clippy, test, test --release in an Arch container |
| Release / gate builds | host x86_64 archive **and** the cross-compiled `aarch64` archive (digest-pinned, verified together) | — |
| Plugin bootstrap / installer | `omavrything-<version>-x86_64.zip` | `omavrything-<version>-aarch64.zip`; `fetch-daemon.sh` and `install.sh` pick the asset by `uname -m` |

The arm64 job deliberately does **not** run the performance budgets: they are
calibrated on the x86_64 runner, and a Pi would fail them on hardware speed
alone. It also does not run the smoke install test yet — that needs a
Debian-compatible pass over `scripts/install.sh` first (the install is
systemd/dbus-based, but untested on Debian); add it once the runner is stable.

PR jobs never depend on the Pi runner: the Pi is not always online, and a
required PR check keyed to it would queue forever while it is down. PR-side
architecture coverage is the hosted `cross-check` job.

## Why the cross build uses rustup, not the Arch rust package

Arch's `rust` package ships std for the host target only — there is no
`aarch64-unknown-linux-gnu` std in `/usr/lib/rustlib/`. The cross build
therefore installs the **pinned rustup toolchain 1.99.1** (the same compiler
release as the pinned Arch rust the host build uses) with the aarch64 std, into
**ephemeral in-container paths** (`RUSTUP_HOME=/ci/rustup`,
`CARGO_HOME=/ci/rustup-cargo`): never into the persistent release cache. The
digest reproducibility that matters holds between the gate
(`prepare-release.yml`) and the release job (`release.yml`) because both install
the identical pinned toolchain and linker set:

- `aarch64-linux-gnu-binutils 2.47-1`
- `aarch64-linux-gnu-gcc 16.2.0-1`
- `aarch64-linux-gnu-glibc 2.44-1`
- `aarch64-linux-gnu-linux-api-headers 7.0-1`

Those versions are pinned by URL in both workflows. Bumping them means taking
fresh digests: rerun the gate, re-pin, as with any other release-relevant
input.

## Registering the Raspberry Pi runner

One-time setup on the Pi (Debian 12/13, 64-bit):

```sh
# Docker (the CI jobs run inside an Arch container):
sudo apt install -y docker
sudo usermod -aG docker "$USER"   # re-login afterwards

# Register the runner (GitHub -> Settings -> Actions -> Runners -> New):
mkdir -p ~/actions-runner && cd ~/actions-runner
# Download the linux-arm64 archive linked on that page, then:
./config.sh --url https://github.com/brrrassica/omavrything \
  --labels self-hosted,linux,ARM64
sudo ./svc.sh install && sudo ./svc.sh start
```

The job matches on `[self-hosted, linux, ARM64]` — the default labels a
linux-arm64 runner self-registers with; only `--labels` here is belt-and-braces.
No cache volumes are required on the Pi: the job uses `actions/cache` with
workspace-local paths instead of the bind-mounted cache scheme the x86_64
runner uses.

The `test-arm64` job is additionally gated behind the `ARM64_RUNNER` repository
variable (Settings → Secrets and variables → Actions → Variables): while the
variable is unset the job is skipped cleanly, so pushes to develop/main stay
green instead of queueing forever on an offline runner. After the runner
registers, set `ARM64_RUNNER=ready` and the native arm64 CI starts running on
the next push.

## Packaging an aarch64 archive locally

```sh
scripts/build.sh --target aarch64-unknown-linux-gnu   # needs aarch64-linux-gnu-gcc
scripts/package-release.sh --target aarch64-unknown-linux-gnu   # dist/omavrything-<version>-aarch64.zip
```

`dist/daemon-checksums.txt` accumulates across runs of
`scripts/package-release.sh` in the same `dist/` directory, so building the
host archive and then the aarch64 archive leaves pins for both in the
generated file; `scripts/checksums-add.sh` merges them append-only, and
`scripts/verify-release-pin.sh` verifies every `omavrything-<version>-*` entry
the pin file carries.
