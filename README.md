# omavrything

<p align="center">
  <img src="assets/file-managers.jpg" alt="File managers" width="720">
</p>

Are you a Wind*ws ~~user~~ survivor? Do you consider instant file searches with
Voidtool's Everything indispensable and you miss it when daily driving Omarchy?

Omavrything is a local file search for **Omarchy Quattro (4.x)**, with
UX "inspired" by [Voidtools Everything](https://www.voidtools.com/).

The UI lives in the `omarchy-shell` (Quickshell/Qt) as a persistent search bar;
typing opens a centered, high-transparency scratchpad with a results table. A root
system daemon (`omavrythingd`) keeps an in-memory index of your local
filesystems — directory traversal + inotify for Linux filesystems
(btrfs/ext4/xfs/f2fs) and the MFT for NTFS partitions. Network filesystems are
not auto-indexed, and removable media is indexed only through the NTFS/MFT
path.

> **Status:** v0.3.1. See [`docs/`](docs/) and the
> [changelog](CHANGELOG.md).

## Install

Add the plugin from the Omarchy marketplace (or by URL) and enable it:

```sh
omarchy plugin add https://github.com/brrrassica/omavrything.git --enable
```

The plugin does NOT install the daemon on its own (no polkit prompt is ever
raised automatically — a deliberate rule after the 2026-12-04 marketplace
finding). Setting up the system daemon is an **explicit action in the search
overlay's settings panel**:

1. Summon the overlay: click the plugin's bar widget (magnifier icon), or bind
   the hotkey below and press it.
2. With the daemon not installed the overlay opens with a
   "Search daemon unavailable" notice — open the settings panel (gear icon)
   and click the **System daemon** row ("Not installed — click to set up").
3. **Authenticate once** in the Omarchy polkit dialog. The plugin fetches the
   release binaries and verifies them against SHA-256 digests pinned in the
   reviewed source (`scripts/daemon-checksums.txt`); the installer re-verifies
   them before copying them into `/usr/bin` and running them as root. The
   daemon, the `omavrything` user/group, the systemd service, and the
   D-Bus/polkit policy are installed and started for you. No terminal and no
   manual command is required. To retry a dismissed prompt, run
   `omarchy-shell tech.alatcerdas.omavrything setup`.

Then bind a hotkey in `~/.config/hypr/bindings.lua`:

```lua
hl.unbind("SUPER + ALT + SPACE")
o.bind("SUPER + ALT + SPACE", "Search files", "omarchy-shell tech.alatcerdas.omavrything focus")
```

`SUPER + ALT + SPACE` is reassigned from the Omarchy "Apps menu" binding.

### From a release archive or source

Download the latest `omavrything-<version>-<arch>.zip` from the
[releases page](https://github.com/brrrassica/omavrything/releases), extract it,
and run:

```sh
unzip omavrything-*.zip
cd omavrything-*
sudo ./scripts/install.sh
```

Each release also publishes a `.sha256` asset next to the zip for manual
verification (`sha256sum -c omavrything-*.zip.sha256`). The installer verifies
the binaries against the digests pinned in the reviewed source regardless — the
published `.sha256` is a convenience, not the trust anchor.

Or from a source checkout:

```sh
scripts/build.sh
sudo scripts/install.sh
```

The manual `sudo scripts/install.sh` path is for **headless or offline** installs
(no polkit agent, or no network). It installs the daemon, CLI, systemd unit,
D-Bus policy, polkit action, man page, default config, and shell plugin; creates
the `omavrything` user; adds you to its group; reloads D-Bus; starts the daemon;
and enables the plugin. The group change applies on your next login.

The archive holds the `omavrythingd` daemon and `omavry` CLI under `bin/`, system
files under `data/`, the plugin under `shell/`, scripts under `scripts/`, and
docs under `docs/`.

An AUR package is prepared under [`packaging/`](packaging/) but is **not
published yet**; build it locally with `makepkg -si`, or use the release archive
or a source build.

See [`docs/install.md`](docs/install.md) for the full setup, including the D-Bus control interface.

## Requirements

- **Omarchy Quattro (4.x)** — Hyprland and `omarchy-shell` (Quickshell).
- The shell plugin needs **no privileges**.
- **License:** MIT — see [`LICENSE`](LICENSE).

### Dependencies

| Dependency | Needed for | Notes |
| --- | --- | --- |
| Omarchy Quattro (4.x), Hyprland, `omarchy-shell` | the shell plugin | already present on Quattro |
| Rust stable with `cargo` | building from source | not needed for a release archive |
| `glibc`, `gcc-libs` | running the binaries | standard Arch base packages |
| `systemd` | the packaged daemon service | optional; a user-run daemon needs none |
| `polkit` | the D-Bus control interface | gates `tech.alatcerdas.omavrything.control` |


### Privileges and privacy

The daemon (`omavrythingd`) is a system service but does not run as full root: it
runs as the dedicated `omavrything` user with only the minimal capabilities it
needs (raw-device read, and a read-only NTFS mount as a desktop-visible fallback
when udisks2 cannot mount it — the MFT read itself never needs a mount). It
indexes mounted filesystems by traversal + inotify and reads NTFS partitions
from the MFT on the block device.

**Nothing is sent anywhere.** The UI talks to the daemon over a local Unix socket
(`/run/omavrything/omavrything.sock` for the system service, or
`$XDG_RUNTIME_DIR/omavrything.sock` for a user-run daemon — the daemon refuses
to bind anywhere world-writable, so there is no `/tmp` fallback). There is no
network client and no telemetry.

## Memory

The daemon keeps the index in RAM so searches are instant — roughly 70 bytes
per indexed file for the index itself (≈210 MB for 3 M files; see
[`docs/memory-optimization.md`](docs/memory-optimization.md) for the
breakdown), plus the optional n-gram candidate index when enabled: measured
live on a 7.1 M-entry deployment, ≈126 B/entry total (≈223 B/entry including
allocator capacity headroom). Bounded by the unit's `MemoryHigh=4G` /
`MemoryMax=5G`. An **optional,
experimental** idle-eviction feature can release that memory when the desktop is
idle: it writes the index to a memory-mapped snapshot and drops the in-memory
copy, and the next query reloads it. It is **disabled by default**
(`evict_idle_secs = 0`); set it to a positive number of seconds to opt in. On
a memory-constrained host you can also trade search speed for RAM with
`omavry config set candidate_index false`.

## Documentation

Rendered at **<https://omavrything.alatcerdas.tech>** (mirror:
<https://brrrassica.github.io/omavrything>), generated from these sources by
`site/build.py`.

- [`CHANGELOG.md`](CHANGELOG.md) — release notes.
- [`docs/install.md`](docs/install.md) — installation and setup.
- [`docs/daemon.md`](docs/daemon.md) — the daemon, flags, and socket protocol.
- [`docs/search-syntax.md`](docs/search-syntax.md) — query syntax and ranking.
- [`docs/omarchy-shell-integration.md`](docs/omarchy-shell-integration.md) — the shell plugin.
- [`docs/architecture.md`](docs/architecture.md) — technical design.
- [`docs/decisions.md`](docs/decisions.md) — decision log (ADRs).
- [`docs/development.md`](docs/development.md) — build, test, and profiling.
- [`docs/profiling.md`](docs/profiling.md) — CPU wakeups, idle cost, and rescan tuning.
- [`docs/memory-optimization.md`](docs/memory-optimization.md) — memory model.
- [`docs/benchmarks.md`](docs/benchmarks.md) — measured search/scan performance.
- [`docs/arm64-ci.md`](docs/arm64-ci.md) — aarch64 builds and the ARM64 CI runner.
- [`docs/ffi-audit.md`](docs/ffi-audit.md) — FFI and raw-device access audit.
- [`docs/e2e-checklist.md`](docs/e2e-checklist.md) — manual release checklist.
- [`docs/troubleshooting.md`](docs/troubleshooting.md) — common issues (socket, inotify, NTFS).

## Update

Update the plugin and then bring the daemon along:

```sh
omarchy plugin update tech.alatcerdas.omavrything
omarchy-shell tech.alatcerdas.omavrything setup
```

`omarchy plugin update` refreshes a marketplace/git checkout (it needs the
clone's `.git`; an install from an extracted archive is refreshed by
re-extracting and re-running its `sudo ./scripts/install.sh`). The plugin
restarts with the new QML. The system daemon is a separate binary: the setup
action re-runs the installer **unconditionally** (`bootstrap.sh --force` —
authenticate once in the polkit dialog), which is what you want after every
plugin update regardless of what `--version` reports. The fetch verifies the
release against the digests pinned in the reviewed source, so an update can
only install binaries the reviewed tree pinned. The settings panel's version
footer says "(version mismatch)" whenever the plugin's and the daemon's
versions differ — run the setup action when you see it. (The panel's
"System daemon" row only offers setup while the daemon is *unavailable*; with
the daemon up, the `omarchy-shell … setup` command above is the path.)

## Removal

Remove the plugin from the shell:

```sh
omarchy plugin remove tech.alatcerdas.omavrything --yes
```

This removes the plugin (the bar widget, overlay, and service) and its
registration in `~/.config/omarchy/shell.json`. It does **not** remove the
system daemon. `omarchy plugin add` clones the full repo into the plugin
directory, so the uninstaller is right there — no checkout or archive needed:

```sh
sudo ~/.config/omarchy/plugins/tech.alatcerdas.omavrything/scripts/uninstall.sh
# the daemon, system integration, and the plugin copy
```

(From a checkout or an extracted release archive it is `sudo scripts/uninstall.sh`.)

`scripts/uninstall.sh` also removes the plugin, so it is the single command for a
full removal. `--keep-config` keeps `/etc/omavrything/config.toml`, `--keep-user`
keeps the `omavrything` user and group, and `--keep-state` keeps the index
snapshot under `/var/lib/omavrything`. Remove the hotkey binding from
`~/.config/hypr/bindings.lua` if you added one.

With the AUR package (once published): `sudo pacman -Rns omavrything`.

## Target platform

Omarchy Quattro (4.x) only and later versions that uses omarchy-shell.
No backwards compatibility with earlier Omarchy releases which used waybar.

## Attribution

Thank you for the inspiration and years of blazing-fast searches to David Carpenter
at www.voidtools.com, where I've saved maybe weeks of my life from needlessly
organizing files and scrambling for files in tight moments in my life.

## License

MIT. See [`LICENSE`](LICENSE).
