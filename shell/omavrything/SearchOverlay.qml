import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import QtQuick
import qs.Commons
import qs.Ui

// The search scratchpad: a centered, high-transparency tile with the input at
// the top and a results table below.
//
// The table shows name, size, modified, and path so duplicates are
// distinguishable — Everything users rarely organize their files, so the name
// alone is ambiguous.
//
// This is the ADR-008 fallback (see docs/decisions.md): because the bar surface
// cannot take keyboard focus, the input lives here rather than in the bar
// widget. The overlay is a layer-shell PanelWindow with keyboardFocus Exclusive
// while open.
//
// Results come from the `omavrythingd` daemon over a Unix domain socket
// (newline-delimited JSON). The query is mirrored to a runtime file so the bar
// widget can react to every keystroke.
Item {
  id: root

  property string omarchyPath: Quickshell.env("OMARCHY_PATH")
  property var shell: null
  property var manifest: null

  property bool opened: false
  property string filterText: ""
  property int selectedIndex: 0
  property bool cursorActive: false
  property var results: []
  property bool daemonAvailable: false
  // Set when the daemon answered a search with an error response (it refused
  // the request) — shown in the empty state instead of a misleading
  // "No matches"; cleared on the next sent query.
  property string searchError: ""
  property int reloadAttempts: 0
  // True while the daemon is mapping an evicted index; the empty state shows a
  // "reloading" message and the query is retried.
  property bool indexLoading: false
  // True when the current query has no matches. The last result page is kept
  // visible (dimmed) instead of blanking the list, and the input's last
  // character is tinted red — mimicking Voidtools Everything's "keep the last
  // results" feel. The stale page is display-only: the cursor and Enter are
  // disabled until a query matches again.
  property bool noMatch: false

  // Column sorting: "" keeps the daemon's ranking; otherwise the results are
  // re-sorted client-side by the selected column.
  property string sortKey: ""
  property bool sortAscending: true

  // Scratchpad sizing (settable; defaults for the M2.5 spike).
  property real widthFraction: 0.7
  property real heightFraction: 0.7
  property int maxWidth: 1200
  property int maxHeight: 800
  property int maxResults: 200
  property real backgroundOpacity: 0.75

  // Settings menu state. The menu reads and writes the daemon configuration
  // through the `omavry` CLI (which speaks the polkit-gated D-Bus interface).
  property bool settingsOpen: false
  property bool settingsBusy: false
  // Response epochs: bumped on every (re)spawn; a handler drops any response
  // that is not the latest request, so a slow read (daemon busy scanning)
  // cannot overwrite fresher state. `*InFlight` is the epoch of the spawn
  // actually started last.
  property int configGetEpoch: 0
  property int configInFlight: 0
  property int volumesGetEpoch: 0
  property int volumesInFlight: 0
  // The optimistic-update rollback for a settings write: the key being written
  // and its previous value (null = key absent before), applied if the daemon
  // rejects the change.
  property string rollbackSettingKey: ""
  property var rollbackSettingValue: null
  property string settingsError: ""
  property var settings: ({})
  property string configCommand: "omavry"

  // Versions shown at the bottom-right of the settings page: the installed
  // plugin version (from the manifest the shell loaded) and the running
  // daemon's version (reported by `omavry status`).
  readonly property string pluginVersion: (root.manifest && root.manifest.version)
    ? String(root.manifest.version) : ""
  property string daemonVersion: ""
  readonly property bool versionMismatch: {
    var p = root.pluginVersion
    var d = root.daemonVersion
    return p !== "" && d !== "" && p !== d
  }
  readonly property string versionLabel: {
    var plugin = root.pluginVersion !== "" ? "v" + root.pluginVersion : "unknown"
    var daemon = root.daemonVersion !== "" ? "v" + root.daemonVersion : "unavailable"
    // A drift renders identically to a matched pair otherwise — the project's
    // own doctor treats plugin/daemon version drift as an error; say so.
    return "Plugin " + plugin + "  ·  Daemon " + daemon
      + (root.versionMismatch ? "  (version mismatch)" : "")
  }

  // Detected block volumes and their indexing status, shown at the bottom of
  // the settings panel. Refreshed while the panel is open so a mount/index
  // transition is visible without reopening it.
  property var volumes: []
  property bool volumesBusy: false
  property string volumesError: ""

  // Snapshot-interval choices: 30 s to 300 s in 30 s steps.
  readonly property var snapshotOptions: {
    var opts = []
    for (var s = 30; s <= 300; s += 30) opts.push({ value: String(s), label: s + " s" })
    return opts
  }

  // Eviction-cadence choices: 0 s (disables eviction) then 10 s to 60 s in 10 s
  // steps. Eviction is an optional, experimental memory-saving feature: the
  // daemon evicts the index to its snapshot image after this idle period,
  // dropping RSS to the mapping plus a small delta; a query reloads it. It is
  // disabled by default.
  readonly property var evictionOptions: {
    var opts = [{ value: "0", label: "0 s (disables eviction)" }]
    for (var s = 10; s <= 60; s += 10) opts.push({ value: String(s), label: s + " s" })
    return opts
  }

  // The user socket directory, empty when XDG_RUNTIME_DIR is unset. Like the
  // query mirror below, the overlay never falls back to /tmp: the socket path
  // is predictable, and in a world-writable directory another local user can
  // squat it and read the query text or serve fake results (the CLI guards the
  // same fallback with an ownership check; the overlay, which has no way to
  // stat, simply does not connect at all when the runtime directory is unset).
  readonly property string userSocketDir: Quickshell.env("XDG_RUNTIME_DIR") || ""
  // Socket selection mirrors the CLI's connect_default(): prefer the system
  // daemon's socket (/run/omavrything/omavrything.sock), fall back to the
  // per-user socket in $XDG_RUNTIME_DIR (user-mode daemon). socketProbe resolves
  // the path by checking that the socket exists *and* is writable (a Unix socket
  // needs write permission to connect), so a system socket the user cannot reach
  // falls through to the user socket instead of failing. Re-probed on every
  // open() so a daemon that started after the shell is still found.
  property string socketPath: userSocketDir !== "" ? userSocketDir + "/omavrything.sock" : ""
  // Set when open() is waiting for socketProbe to resolve the socket path
  // before the Socket is allowed to connect.
  property bool pendingOpen: false

  // Monotonic request sequence. Each sendQuery() increments it and records the
  // sequence in pendingQuerySeqs; handleResponse() drops responses whose
  // sequence no longer matches the latest request, so a slow older response
  // cannot overwrite results for the current query (#142).
  property int querySeq: 0
  property var pendingQuerySeqs: []
  // The query mirror is a private channel between the overlay and the bar. It
  // must never live in a world-writable directory: a predictable path under
  // /tmp lets another local user pre-create it as a symlink (the overlay would
  // then overwrite the link target with the query) or feed the bar arbitrary
  // content. It therefore uses $XDG_RUNTIME_DIR (0700) and is disabled when
  // that is unset — a Wayland session always sets it — rather than falling back
  // to /tmp. The socket path above follows the same rule: without
  // $XDG_RUNTIME_DIR the overlay does not fall back to a /tmp socket.
  readonly property string queryDir: Quickshell.env("XDG_RUNTIME_DIR") || ""
  readonly property string queryFile: queryDir !== "" ? queryDir + "/omavrything-query" : ""

  // Theme: shares the [menu] surface tokens.
  property color background: Color.menu.background
  property color foreground: Color.menu.text
  property color border: Color.menu.border
  property var borderSpec: Border.surfaceSpec("menu", "border", border, Math.max(1, Style.space(2)))
  property color selectedBackground: Color.menu.selectedBackground
  property color selectedText: Color.menu.selectedText
  readonly property int cornerRadius: Style.cornerRadius
  property string fontFamily: Style.font.menuFamily
  property int contentMargin: Style.spacing.panelPadding
  property int inputHeight: Math.max(Style.space(48), Style.font.heading + Style.spacing.controlPaddingY * 2)
  property int headerHeight: Math.max(Style.space(24), Style.font.bodySmall + Style.spacing.controlPaddingY)
  property int rowHeight: Math.max(Style.space(30), Style.font.body + Style.spacing.rowPaddingX)
  property int contentSpacing: Style.spacing.xs
  property int columnGap: Style.space(12)

  // Column widths as fractions of the row width; path takes the remainder.
  readonly property real colNameFrac: 0.34
  readonly property real colSizeFrac: 0.10
  readonly property real colModifiedFrac: 0.16

  readonly property real contentWidth: card.width - card.contentLeftInset - card.contentRightInset
  readonly property real nameWidth: Math.round(contentWidth * colNameFrac)
  readonly property real sizeWidth: Math.round(contentWidth * colSizeFrac)
  readonly property real modifiedWidth: Math.round(contentWidth * colModifiedFrac)
  readonly property real pathWidth: Math.max(0, contentWidth - nameWidth - sizeWidth - modifiedWidth - columnGap * 3)

  // Volume table columns: mount point, filesystem type, label, status, then
  // the mount and unmount buttons.
  readonly property real volMountWidth: Math.round(contentWidth * 0.30)
  readonly property real volFsWidth: Math.round(contentWidth * 0.10)
  readonly property real volLabelWidth: Math.round(contentWidth * 0.18)
  readonly property int volButtonSize: Style.space(24)

  // Plugin lifecycle hooks, called by the shell host.
  function open(payloadJson) {
    root.settingsOpen = false
    root.filterText = ""
    root.selectedIndex = 0
    root.cursorActive = false
    root.noMatch = false
    root.results = []
    root.searchError = ""
    root.pendingQuerySeqs = []
    displayModel.clear()
    root.writeQuery("")
    if (sock.connected) {
      root.opened = true
      root.rebuild()
      Qt.callLater(root.focusInput)
    } else {
      // Resolve the daemon socket path before the Socket connects: binding
      // `connected` to `opened` makes the Socket connect the moment opened
      // flips, so the path must already be correct. Force `opened` false first
      // so a Socket that is holding a failed connection is torn down and
      // reconnects to the freshly resolved path.
      root.opened = false
      root.pendingOpen = true
      socketProbe.running = true
    }
  }

  function close() {
    root.closeSeq += 1
    root.pendingOpen = false
    root.pendingQuerySeqs = []
    root.opened = false
    root.probeRecoveryLeft = 0
    // Mirror dismiss() (the host can hide the overlay via close() — hideAll,
    // plugin toggle): settingsOpen drives volumesTimer, so leaving it true
    // behind a hidden window spawns `omavry volumes --json` every 2 s
    // indefinitely.
    root.settingsOpen = false
    root.indexLoading = false
    // Mirror dismiss(): the bar widget keeps showing the last query text
    // otherwise, because the shell can close the overlay without going
    // through dismiss().
    root.writeQuery("")
  }

  // Focus the custom input. The input is created lazily by inputLoader while
  // the overlay is open (see the Loader below), so this is a no-op if the item
  // does not exist yet.
  function focusInput() {
    if (inputLoader.item) inputLoader.item.forceActiveFocus()
  }

  function dismiss() {
    root.closeSeq += 1
    root.pendingOpen = false
    root.pendingQuerySeqs = []
    root.opened = false
    root.settingsOpen = false
    root.probeRecoveryLeft = 0
    root.indexLoading = false
    root.writeQuery("")
    if (root.shell && typeof root.shell.hide === "function")
      root.shell.hide((root.manifest && root.manifest.id) || "omavrything")
  }

  // System-daemon setup (marketplace finding, 2026-12-04): the plugin never
  // raises the polkit prompt on its own, so while the daemon is unavailable the
  // settings panel offers an explicit "Set up" action that runs bootstrap.sh.
  property string daemonSetupState: "idle" // idle | running | failed
  property string daemonSetupError: ""
  readonly property string pluginRoot: {
    var u = Qt.resolvedUrl(".").toString()
    if (u.indexOf("file://") === 0) u = u.substring(7)
    // This file lives at <plugin>/shell/omavrything/SearchOverlay.qml.
    return u.substring(0, u.lastIndexOf("shell/omavrything/"))
  }
  readonly property string bootstrapScript: pluginRoot + "scripts/bootstrap.sh"
  readonly property string bootstrapScriptFallback:
    (Quickshell.env("HOME") || "") + "/.config/omarchy/plugins/tech.alatcerdas.omavrything/scripts/bootstrap.sh"

  // Run the system-daemon setup on explicit request. bootstrap.sh is a no-op
  // when the daemon is already installed; `--force` re-raises the prompt after
  // a previous dismissal.
  function runDaemonSetup() {
    if (root.daemonSetupState === "running") return
    root.daemonSetupState = "running"
    root.daemonSetupError = ""
    // Reset the FailedToStart guard per REQUEST, not per exit: Quickshell
    // emits `exited` before `runningChanged`, so a reset inside onExited
    // races the guard test in onRunningChanged (the restart proc's success
    // path keeps its state at "running" — exactly what the guard keys on —
    // and reported "Could not start systemctl" after every SUCCESSFUL
    // restart until the reset moved here).
    daemonSetupProc.startedOk = false
    daemonSetupProc.running = true
  }

  // Restart the system daemon (pkexec-gated; explicit user action from the
  // settings panel only — the plugin never raises a polkit prompt on its own,
  // same rule as the setup above). Offered only while the system daemon's
  // socket is the connected one: restarting the system unit does not describe
  // a user-mode daemon, and the setup row covers the not-installed case.
  property string daemonRestartState: "idle" // idle | running | failed
  property string daemonRestartError: ""

  function restartDaemon() {
    if (root.daemonRestartState === "running") return
    root.daemonRestartState = "running"
    root.daemonRestartError = ""
    // FailedToStart guard: reset per REQUEST (see runDaemonSetup) — resetting
    // in onExited made every SUCCESSFUL restart report "Could not start
    // systemctl" (exited fires before runningChanged; the success path
    // deliberately keeps the state at "running").
    daemonRestartProc.startedOk = false
    // Bound the WHOLE flow from request time: a pkexec that never returns
    // (no polkit agent) otherwise leaves "Restarting…" with a busy cursor
    // indefinitely — the watchdog used to arm only on process exit, which a
    // hung pkexec never reaches.
    daemonRestartWatchdog.restart()
    daemonRestartProc.running = true
  }

  // Paste from the clipboard into the query (explicit user action, Ctrl+V).
  //
  // The custom input deliberately has NO ambient clipboard connection: on
  // Qt 6.12 a native TextInput synchronously reads foreign Wayland transfers
  // with no byte limit and no deadline (see the comment at the input Loader).
  // This path keeps that property — the transfer only happens when the user
  // asks for it, capped at 8 KiB by `head` and at 1 s by `timeout(1)`, plain
  // text only — so a streaming or hostile clipboard owner can stall at most
  // one killed one-second process, never the shell.
  property bool pasteBusy: false
  // Bumped by close()/dismiss(): a Qt.callLater callback scheduled before a
  // dismissal must not resurrect the overlay one frame later (the reconnect
  // bounce captures this and bails on a mismatch).
  property int closeSeq: 0

  function pasteFromClipboard() {
    if (root.pasteBusy) return
    root.pasteBusy = true
    pasteProc.running = true
  }

  // UTF-8 byte length of str. The daemon's request-line limit counts BYTES,
  // and what goes on the wire is JSON.stringify of the request: JSON escapes
  // ("\" → \", a lone surrogate → \uXXXX) and non-ASCII characters in their
  // UTF-8 form. String.length counts UTF-16 code units, which undercounts
  // every CJK/astral character — capping by it would still let a paste of
  // CJK text exceed the 64 KiB line limit and get the connection dropped.
  function utf8WireLen(str) {
    let bytes = 0
    for (let i = 0; i < str.length; i++) {
      const c = str.charCodeAt(i)
      if (c < 0x80) bytes += 1
      else if (c < 0x800) bytes += 2
      else if (c >= 0xD800 && c <= 0xDBFF) {
        const d = i + 1 < str.length ? str.charCodeAt(i + 1) : 0
        if (d >= 0xDC00 && d <= 0xDFFF) { bytes += 4; i += 1 } // astral char
        else bytes += 6                                        // \uXXXX escape
      }
      else bytes += 3
    }
    return bytes
  }

  // Longest prefix of q whose JSON-escaped UTF-8 form fits `budget` bytes
  // (byte length is monotonic in prefix length, so a binary search lands on
  // the exact boundary; ~16 probes of a bounded string per paste).
  function clampQueryToWireBudget(q, budget) {
    if (utf8WireLen(JSON.stringify(q)) <= budget) return q
    let lo = 0, hi = q.length, best = 0
    while (lo <= hi) {
      const mid = (lo + hi) >> 1
      if (utf8WireLen(JSON.stringify(q.substring(0, mid))) <= budget) {
        best = mid; lo = mid + 1
      } else {
        hi = mid - 1
      }
    }
    return q.substring(0, best)
  }

  function applyPastedText(raw) {
    var s = String(raw || "")
    // The query is single-line; drop control characters (newlines included)
    // rather than injecting them into the search line.
    s = s.replace(/[\x00-\x1F\x7F]/g, "")
    if (s === "") return
    // Cap the query below the daemon's 64 KiB request-line limit: a bigger
    // request would get the connection dropped and misreported as "Search
    // daemon unavailable". The budget is on the ESCAPED UTF-8 request (see
    // utf8WireLen), 60000 bytes leaves ~5 KiB for the rest of the envelope;
    // trimming to the budget keeps the head of the query stable. One paste
    // adds at most 8 KiB, so the budget is rarely hit by real input.
    root.filterText = clampQueryToWireBudget(root.filterText + s, 60000)
    root.selectedIndex = 0
    root.writeQuery(root.filterText)
    root.rebuild()
  }

  // Ask the Wayland clipboard for its best text/plain variant, bounded. No
  // output (no clipboard owner, no text/plain type, X11-only session) is a
  // no-op; exit status is irrelevant by design.
  Process {
    id: pasteProc
    command: ["timeout", "1", "sh", "-c",
      "t=\"$(wl-paste --list-types 2>/dev/null | grep -m1 '^text/plain')\"; " +
      "[ -n \"$t\" ] && wl-paste --no-newline --type \"$t\" 2>/dev/null | head -c 8192",
      "paste"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyPastedText(text)
    }
    stderr: StdioCollector { waitForEnd: true }
    // FailedToStart (no `timeout`/`wl-paste`/`sh` on PATH) emits no `exited`;
    // without this pasteBusy would wedge and Ctrl+V would die silently.
    property bool startedOk: false
    onStarted: startedOk = true
    onRunningChanged: if (!running && !startedOk) { startedOk = false; root.pasteBusy = false }
    onExited: function(exitCode) { startedOk = false; root.pasteBusy = false }
  }

  // Open the settings menu and load the current daemon configuration.
  function openSettings() {
    root.settingsOpen = true
    root.settingsError = ""
    root.volumesError = ""
    root.daemonVersion = ""
    // Bump the epoch: a response handler drops anything whose process
    // STARTED before the latest request. Quickshell does not restart a
    // running Process — a new request queues a chained spawn — so a slow
    // in-flight response would otherwise be applied after the newer request
    // was made but before it started. The in-flight epoch is captured at
    // actual start (onStarted), which is what makes the comparison real.
    // The FailedToStart guards reset per request (see runDaemonSetup).
    root.configGetEpoch += 1
    configGetProc.startedOk = false
    configGetProc.running = true
    daemonVersionProc.startedOk = false
    daemonVersionProc.running = true
    root.refreshVolumes()
  }

  function closeSettings() {
    root.settingsOpen = false
  }

  // Load the detected volumes and their statuses from the daemon.
  function refreshVolumes() {
    if (!root.settingsOpen) return
    // Epoch guard: see openSettings().
    root.volumesGetEpoch += 1
    volumesGetProc.startedOk = false
    volumesGetProc.running = true
  }

  function applyVolumes(text) {
    if (root.volumesInFlight !== root.volumesGetEpoch) return
    var parsed
    try { parsed = JSON.parse(text) } catch (e) { root.volumesError = "Could not read volumes"; return }
    if (!Array.isArray(parsed)) { root.volumesError = "Could not read volumes"; return }
    // Same stale-spawn-error clear as applyConfig (success answers louder
    // than an older run's failed guard).
    root.volumesError = ""
    root.volumes = parsed
  }

  // Mount and index one volume through the daemon (polkit-gated).
  function mountVolume(device) {
    if (root.volumesBusy) return
    root.volumesBusy = true
    root.volumesError = ""
    volumeMountProc.startedOk = false
    volumeMountProc.command = [root.configCommand, "mount-volume", device]
    volumeMountProc.running = true
  }

  // Unmount one volume and drop its index entries (polkit-gated).
  function unmountVolume(device) {
    if (root.volumesBusy) return
    root.volumesBusy = true
    root.volumesError = ""
    volumeUnmountProc.startedOk = false
    volumeUnmountProc.command = [root.configCommand, "unmount-volume", device]
    volumeUnmountProc.running = true
  }

  // Parse `omavry config get --json` output and apply the UI-side setting.
  function applyConfig(text) {
    if (root.configInFlight !== root.configGetEpoch) return
    var parsed
    try { parsed = JSON.parse(text) } catch (e) { root.settingsError = "Could not read settings"; return }
    if (!parsed || typeof parsed !== "object") return
    // A successful read also clears a stale spawn error: a second
    // openSettings() re-arms startedOk while the first spawn is still in
    // flight, and that first run's FailedToStart guard would otherwise pin
    // the banner even though this fresh run just answered.
    root.settingsError = ""
    root.settings = parsed
    var opacity = Number(parsed.background_opacity)
    if (!isNaN(opacity) && opacity > 0) root.backgroundOpacity = opacity
  }

  // Parse `omavry status --json` and pick out the daemon version.
  function applyDaemonVersion(text) {
    var parsed
    try { parsed = JSON.parse(text) } catch (e) { root.daemonVersion = ""; return }
    if (!parsed || typeof parsed !== "object" || parsed.version === undefined) {
      root.daemonVersion = ""
      return
    }
    root.daemonVersion = String(parsed.version)
  }

  // Persist one setting through the daemon (polkit-gated D-Bus SetConfig).
  // The update is optimistic (the control must respond immediately), but the
  // previous value is remembered and restored on failure — a control must not
  // keep showing a value the daemon never accepted.
  function setSetting(key, value) {
    if (root.settingsBusy) return
    root.settingsBusy = true
    root.settingsError = ""
    root.rollbackSettingKey = key
    root.rollbackSettingValue = (root.settings && root.settings[key] !== undefined)
      ? String(root.settings[key]) : null
    // Optimistically update the local copy so the control reflects the change.
    var next = {}
    for (var k in root.settings) next[k] = root.settings[k]
    next[key] = String(value)
    root.settings = next
    configSetProc.command = [root.configCommand, "config", "set", key, String(value)]
    configSetProc.running = true
  }

  function rollbackSetting() {
    if (root.rollbackSettingKey === "") return
    var next = {}
    for (var k in root.settings) next[k] = root.settings[k]
    if (root.rollbackSettingValue === null) {
      delete next[root.rollbackSettingKey]
    } else {
      next[root.rollbackSettingKey] = root.rollbackSettingValue
    }
    root.settings = next
    if (root.rollbackSettingKey === "background_opacity") {
      var v = Number(root.rollbackSettingValue)
      if (!isNaN(v) && v > 0) root.backgroundOpacity = v
    }
    root.rollbackSettingKey = ""
    root.rollbackSettingValue = null
  }

  // The current value of a setting, as a string.
  function settingValue(key, fallback) {
    var v = root.settings ? root.settings[key] : undefined
    return (v === undefined || v === null) ? fallback : String(v)
  }

  // Mirror the query to the runtime file the bar widget watches. No-op when the
  // mirror is disabled (no private per-user directory).
  function writeQuery(text) {
    if (root.queryFile === "") return
    queryFileView.setText(text)
  }

  // Rebuild is user-driven (keystroke, open): give the reload-retry chain a
  // fresh budget on each deliberate action.
  function rebuild() {
    root.reloadAttempts = 0
    searchDebounce.restart()
  }

  // Send the current query to the daemon. The response arrives asynchronously
  // in handleResponse().
  function sendQuery() {
    if (!sock.connected) {
      root.pendingQuerySeqs = []
      root.noMatch = false
      root.results = []
      root.indexLoading = false
      displayModel.clear()
      return
    }
    root.searchError = ""
    root.querySeq += 1
    root.pendingQuerySeqs.push(root.querySeq)
    var request = JSON.stringify({ q: root.filterText, limit: root.maxResults })
    sock.write(request + "\n")
  }

  function handleResponse(line) {
    var seq = root.pendingQuerySeqs.length > 0 ? root.pendingQuerySeqs.shift() : -1
    if (seq !== root.querySeq) return

    var response
    try { response = JSON.parse(line) } catch (e) { return }
    if (!response || !Array.isArray(response.results)) return

    // An error response is not "no matches": the daemon refused the request
    // (e.g. an oversized line). Show the reason instead of a misleading cue.
    if (typeof response.error === "string" && response.error !== "") {
      root.searchError = response.error
      root.indexLoading = false
      root.results = []
      displayModel.clear()
      return
    }

    // The daemon evicts the index when idle; a query while evicted returns
    // `state: "loading"` and starts the load. Retry shortly so the next
    // response carries results.
    root.indexLoading = response.state === "loading"
    if (root.indexLoading) {
      root.results = []
      displayModel.clear()
      root.reloadAttempts += 1
      reloadRetry.restart()
      return
    }
    root.reloadAttempts = 0

    // Bound the page. The daemon is trusted, but a spoofed socket or a
    // compromised daemon must not be able to make the shared shell allocate an
    // unbounded result set (0.1.8 security hardening).
    var results = response.results
    if (results.length > root.maxResults) results = results.slice(0, root.maxResults)

    // No matches for a non-empty query: keep the last result page visible
    // (dimmed) instead of blanking the list, and flag the no-match state for
    // the red cue. The stale page is display-only. A cleared query (empty
    // filterText) does clear the list.
    if (results.length === 0 && root.filterText !== "") {
      root.noMatch = true
      root.cursorActive = false
      return
    }
    root.noMatch = false

    root.results = results
    if (root.selectedIndex >= results.length)
      root.selectedIndex = Math.max(0, results.length - 1)
    if (results.length === 0) root.cursorActive = false

    root.applySort()
    root.rebuildModel()
  }

  // Re-sort the current page by the active column. The daemon returns a ranked
  // page; sorting reorders that page client-side.
  function applySort() {
    if (!root.sortKey) return
    var key = root.sortKey
    var asc = root.sortAscending
    root.results.sort(function(a, b) {
      var va, vb
      if (key === "name") { va = (a.name || "").toLowerCase(); vb = (b.name || "").toLowerCase() }
      else if (key === "size") { va = Number(a.size) || 0; vb = Number(b.size) || 0 }
      else if (key === "modified") { va = Number(a.mtime) || 0; vb = Number(b.mtime) || 0 }
      else { va = (a.path || "").toLowerCase(); vb = (b.path || "").toLowerCase() }
      if (va < vb) return asc ? -1 : 1
      if (va > vb) return asc ? 1 : -1
      return 0
    })
  }

  // Click a header: same column toggles direction, a new column starts ascending.
  function toggleSort(key) {
    if (root.sortKey === key) root.sortAscending = !root.sortAscending
    else { root.sortKey = key; root.sortAscending = true }
    root.applySort()
    root.rebuildModel()
    root.selectedIndex = 0
  }

  function sortIndicator(key) {
    if (root.sortKey !== key) return ""
    return root.sortAscending ? "  ▲" : "  ▼"
  }

  function rebuildModel() {
    displayModel.clear()
    for (var i = 0; i < root.results.length; i++) {
      var r = root.results[i]
      displayModel.append({
        name: r.name || "",
        path: r.path || "",
        parentPath: root.parentPath(r.path || ""),
        sizeText: root.formatSize(r.size, r.is_dir === true),
        modifiedText: root.formatModified(r.mtime),
        isDir: r.is_dir === true
      })
    }
  }

  function select(delta) {
    if (root.noMatch || root.results.length === 0) return
    root.cursorActive = true
    // JS `%` keeps the dividend's sign, so a negative sum (PageUp with a
    // result page shorter than the jump) must be re-normalized or the cursor
    // goes negative, the highlight disappears and Enter stops working.
    var n = root.results.length
    root.selectedIndex = ((root.selectedIndex + delta) % n + n) % n
    resultList.positionViewAtIndex(root.selectedIndex, ListView.Contain)
  }

  function activate() {
    // The no-match page is the last result set, not a match for the current
    // query; do not open a file that does not match what the user typed.
    if (root.noMatch || root.results.length === 0) return
    // With no explicit cursor, Enter opens the top result (Everything behavior).
    var index = root.cursorActive ? root.selectedIndex : 0
    if (index < 0 || index >= root.results.length) return
    var item = root.results[index]
    // Only ever hand an absolute path to xdg-open. The index holds absolute
    // paths, but a spoofed socket could return a URL or an option-like string
    // ("--help"), which xdg-open would treat as a URL or a flag.
    if (typeof item.path !== "string" || item.path.charAt(0) !== "/") return
    root.dismiss()
    Quickshell.execDetached(["xdg-open", item.path])
  }

  // ---------------------------------------------------------------- formatting

  function parentPath(path) {
    var i = path.lastIndexOf("/")
    if (i <= 0) return "/"
    return path.substring(0, i)
  }

  function formatSize(bytes, isDir) {
    if (isDir) return ""
    var n = Number(bytes) || 0
    if (n < 1024) return n + " B"
    var units = ["KB", "MB", "GB", "TB", "PB"]
    var value = n / 1024
    var i = 0
    while (value >= 1024 && i < units.length - 1) { value /= 1024; i++ }
    return (value >= 10 ? Math.round(value) : value.toFixed(1)) + " " + units[i]
  }

  function formatModified(mtime) {
    var t = Number(mtime) || 0
    if (t <= 0) return ""
    var now = Math.floor(Date.now() / 1000)
    var diff = now - t
    if (diff < 60) return "just now"
    if (diff < 3600) return Math.floor(diff / 60) + "m ago"
    if (diff < 86400) return Math.floor(diff / 3600) + "h ago"
    if (diff < 7 * 86400) return Math.floor(diff / 86400) + "d ago"
    var d = new Date(t * 1000)
    function pad(v) { return v < 10 ? "0" + v : "" + v }
    return d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate())
  }

  ListModel { id: displayModel }

  FileView {
    id: queryFileView
    path: root.queryFile
    printErrors: false
  }

  // Coalesces a burst of keystrokes into a single search request. 40 ms is below
  // the threshold of perception but long enough to absorb fast typing.
  Timer {
    id: searchDebounce
    interval: 40
    repeat: false
    onTriggered: root.sendQuery()
  }

  // Retries a query while the daemon is reloading an evicted index. The daemon
  // materializes the owned index in the background (~1-2 s at 1.38 M records),
  // so the retry is spaced to avoid a burst of requests while it runs. The
  // chain is bounded (reloadAttempts in handleResponse): a cold NTFS scan "can
  // take minutes" — spinning a 500 ms retry forever behind the user's back is
  // not the answer; the budget stops it and the next keystroke restarts it.
  Timer {
    id: reloadRetry
    interval: 500
    repeat: false
    onTriggered: if (root.reloadAttempts < 24) root.sendQuery()
  }

  // Probe which daemon socket exists before the Socket binds to a path. Runs
  // once at startup so the path is correct before the first open(), and again
  // on every open() while disconnected so a daemon that started later is found
  // (and after a setup/restart, so the panel follows the daemon back up).
  // `daemonUnitPresent` distinguishes "installed but not reachable right now"
  // (the unit file exists — a transient state during a restart or systemd's
  // restart backoff) from "not installed": the setup row must not invite a
  // re-install during a mere restart.
  property bool daemonUnitPresent: false
  // The system socket exists but this session cannot write to it (mode 0660
  // omavrything:omavrything with no session ACL — the normal state after any
  // daemon restart until the next login): connect(2) needs write permission,
  // so search is dead for the session while the polkit-gated D-Bus controls
  // still work. The setup row must say so instead of "starting…" forever.
  property bool daemonSocketLocked: false
  // Bounded recovery retries for the socket probe: after a setup/restart the
  // unit is Type=simple, so `systemctl restart` (and therefore the process's
  // exit) can precede the daemon binding its socket — a single probe answers
  // "starting"/"none" and would otherwise leave the panel on the stale state
  // with no retry. Each retry re-runs the probe; the chain stops when the
  // socket resolves or the budget is spent (see the probe handler).
  property int probeRecoveryLeft: 0
  Timer {
    id: probeRetry
    interval: 700
    repeat: false
    onTriggered: socketProbe.running = true
  }
  Process {
    id: socketProbe
    running: true
    // Prefer the system socket, then the per-user socket. A socket is only
    // usable if it exists and is writable (connect(2) needs write permission),
    // so an inaccessible system socket falls through to the user socket. The
    // user socket path is passed as $1 to avoid quoting it into the script,
    // and is empty when XDG_RUNTIME_DIR is unset (no /tmp fallback: see the
    // userSocketDir comment).
    command: ["sh", "-c",
      "sys=/run/omavrything/omavrything.sock; usr=$1; " +
      "if [ -S \"$sys\" ] && [ -w \"$sys\" ]; then echo system; " +
      "elif [ -n \"$usr\" ] && [ -S \"$usr\" ] && [ -w \"$usr\" ]; then echo user; " +
      "elif [ -S \"$sys\" ]; then echo locked; " +
      "elif [ -f /usr/lib/systemd/system/omavrythingd.service ]; then echo starting; " +
      "else echo none; fi",
      "probe", root.userSocketDir !== "" ? root.userSocketDir + "/omavrything.sock" : ""]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var which = text.trim()
        if (which === "system" || which === "user") {
          root.socketPath = which === "system"
            ? "/run/omavrything/omavrything.sock"
            : root.userSocketDir + "/omavrything.sock"
          root.daemonUnitPresent = true
          root.daemonSocketLocked = false
          root.probeRecoveryLeft = 0
          // Quickshell's Socket auto-reconnects only a connection that never
          // established, and `connected: root.opened` re-runs setConnected
          // only when `opened` CHANGES: after a restart or crash the old
          // connection died while `opened` stayed true, so without re-arming
          // the binding the overlay stays disconnected for the rest of the
          // session even though the daemon is back (the "wait for reconnect"
          // restart flow and the crash-revive path were structurally dead).
          // Bounce the binding (one hidden frame) to reconnect and refresh.
          if (root.opened && !sock.connected) {
            const seq = root.closeSeq
            root.opened = false
            Qt.callLater(function() {
              // The user may have closed/dismissed the overlay inside the
              // one-frame window; a dismissal wins over the bounce.
              if (root.closeSeq !== seq) return
              root.opened = true
              root.focusInput()
              root.rebuild()
            })
          }
        } else {
          root.socketPath = ""
          root.daemonAvailable = false
          // "starting": neither socket is reachable but the system unit is
          // installed — a transient state (daemon restarting, systemd
          // backoff). "locked": the system socket exists but this session
          // cannot write to it (no session ACL after a restart) — NOT
          // transient, and the row must say so. "none": no socket and no
          // unit. Either way there is nothing to connect to yet.
          root.daemonUnitPresent = which === "starting" || which === "locked"
          root.daemonSocketLocked = which === "locked"
          // A recovery chain is pending (setup/restart just succeeded):
          // retry — Type=simple means the daemon can bind AFTER the
          // triggering command returned.
          if (root.probeRecoveryLeft > 0) {
            root.probeRecoveryLeft -= 1
            probeRetry.restart()
          }
        }
        if (root.pendingOpen) {
          root.pendingOpen = false
          if (which === "system" || which === "user") {
            root.opened = true
            root.rebuild()
            Qt.callLater(root.focusInput)
          } else {
            // Daemon not reachable (or its socket is not writable): open
            // anyway. A dead keybind with zero feedback reads as "the keybind
            // is broken", and the settings panel's "System daemon → Set up"
            // row — the documented first-run setup path — lives INSIDE this
            // window, so the window must exist in exactly the state that row
            // was built for. daemonAvailable stays false, so the "Search
            // daemon unavailable" empty state explains itself; the bounded
            // probe chain below picks a daemon that appears up without a
            // re-summon.
            root.opened = true
            root.rebuild()
            Qt.callLater(root.focusInput)
          }
        }
      }
    }
  }

  Socket {
    id: sock
    path: root.socketPath
    connected: root.opened
    parser: SplitParser {
      onRead: function(line) { root.handleResponse(line) }
    }
    onConnectionStateChanged: {
      root.daemonAvailable = sock.connected
      if (!sock.connected) {
        root.pendingQuerySeqs = []
        // Crash recovery with no user action: systemd revives the unit
        // (Restart=on-failure, RestartSec=5s). The chain must OUTLAST that
        // window: 8 × 700 ms ≈ 5.6 s ended right around the revive, so a
        // daemon that came back at +5 s was never seen and the overlay stayed
        // dead until re-summoned. 30 × 700 ms ≈ 21 s covers the backoff, the
        // bind, and slack. The chain self-terminates when the budget is
        // spent and is only re-armed here from a CLEAN budget
        // (probeRecoveryLeft === 0), so a daemon that never comes back
        // cannot spin it forever.
        if (root.opened && root.probeRecoveryLeft === 0) {
          root.probeRecoveryLeft = 30
          probeRetry.restart()
        }
      }
      if (sock.connected && root.opened) {
        root.rebuild()
        // A reconnect while the settings panel is open means the daemon came
        // back (restart, crash-revive): the panel's config/volumes/version
        // were loaded while the daemon was still binding and hold errors —
        // reload them so the panel follows the daemon up instead of showing
        // "Daemon unavailable" forever.
        if (root.settingsOpen) root.openSettings()
      }
      // The restart flow holds "Restarting…" until the daemon is reachable
      // again (a successful restart tears the socket down and rebinds it).
      // A LATER reconnect also clears a failed restart: the daemon came back
      // (possibly via the user's own recovery), and the row must stop
      // showing the scary error while the socket is fine. (Reachable since
      // the probe re-arms the binding on a resolved socket — before that fix
      // this branch could never fire mid-session.)
      if (sock.connected
          && root.socketPath === "/run/omavrything/omavrything.sock"
          && (root.daemonRestartState === "running"
              || root.daemonRestartState === "failed")) {
        root.daemonRestartState = "idle"
        daemonRestartWatchdog.stop()
      }
    }
  }

  // Set up the system daemon (explicit user action from the settings panel).
  // Same script resolution as Service.qml: the resolved plugin dir first, then
  // the standard `omarchy plugin add` location. Exit 126 = prompt dismissed.
  Process {
    id: daemonSetupProc
    // FailedToStart (bootstrap.sh not found / not executable) emits no
    // `exited`: reset the state so the row does not hang at "Setting up…".
    property bool startedOk: false
    onStarted: startedOk = true
    onRunningChanged: {
      if (!running && !startedOk && root.daemonSetupState === "running") {
        startedOk = false
        root.daemonSetupState = "failed"
        root.daemonSetupError = "Could not start the installer"
      }
    }
    command: ["sh", "-c",
      "s=\"$1\"; [ -f \"$s\" ] || s=\"$2\"; exec sh \"$s\" \"$3\"",
      "bootstrap", root.bootstrapScript, root.bootstrapScriptFallback, "--force"]
    stdout: StdioCollector { waitForEnd: true }
    stderr: StdioCollector { id: daemonSetupStderr; waitForEnd: true }
    onExited: function(exitCode) {
      if (exitCode === 0) {
        root.daemonSetupState = "idle"
        // Re-probe the socket NOW: socketProbe is not periodic (it runs at
        // startup and on open() while disconnected), so without this the
        // panel keeps claiming the daemon is not installed until the overlay
        // is closed and reopened. The unit is Type=simple, so `systemctl
        // restart` returns before the daemon binds: ONE probe can answer
        // "starting". Retry on a short interval until the socket resolves
        // (bounded — see the probe handler). Only refresh the panel when it
        // is still open: the pkexec dialog can outlive the panel, and
        // re-opening it spontaneously would flash "Daemon unavailable".
        root.probeRecoveryLeft = 8
        socketProbe.running = true
        if (root.settingsOpen) root.openSettings()
      } else {
        root.daemonSetupState = "failed"
        if (exitCode === 126) {
          root.daemonSetupError = "Authentication dismissed"
        } else {
          var err = String(daemonSetupStderr.text || "").trim()
          root.daemonSetupError = err !== "" ? err : ("Setup failed (" + exitCode + ")")
        }
      }
    }
  }

  // The escalation for a restart: pkexec shows the Omarchy polkit dialog and
  // systemctl restarts the installed system unit. Fixed argv — no shell, no
  // interpolation — so the command cannot be influenced by query or config
  // input. Exit 126 means the user dismissed the prompt.
  //
  // On success the state stays "running" (row reads "Restarting…") until the
  // socket comes back — the restart tears the socket down, and flipping to
  // idle immediately would hide the row (and its feedback) exactly when the
  // user is watching it. daemonRestartWatchdog bounds the wait.
  Timer {
    id: daemonRestartWatchdog
    interval: 20000
    repeat: false
    onTriggered: {
      if (root.daemonRestartState !== "running") return
      if (root.daemonAvailable && root.socketPath === "/run/omavrything/omavrything.sock") {
        root.daemonRestartState = "idle"
      } else {
        root.daemonRestartState = "failed"
        root.daemonRestartError = "Daemon did not come back — run scripts/doctor.sh"
      }
    }
  }
  Process {
    id: daemonRestartProc
    command: ["pkexec", "systemctl", "restart", "omavrythingd.service"]
    stdout: StdioCollector { waitForEnd: true }
    stderr: StdioCollector { id: daemonRestartStderr; waitForEnd: true }
    // FailedToStart (pkexec/systemctl not found) emits no `exited`: reset
    // immediately, or the row would hang at "Restarting…" forever.
    property bool startedOk: false
    onStarted: startedOk = true
    onRunningChanged: {
      if (!running && !startedOk && root.daemonRestartState === "running") {
        startedOk = false
        root.daemonRestartState = "failed"
        root.daemonRestartError = "Could not start systemctl"
      }
    }
    onExited: function(exitCode) {
      if (exitCode === 0) {
        // The socket is (about to be) down: re-probe so `daemonAvailable`
        // follows the daemon back up, and re-load the settings data so the
        // version footer and volume list reflect the restarted daemon. The
        // state clears on reconnect (see the Socket handler) or when the
        // watchdog fires. The probe retry chain covers systemd's
        // Type=simple window (`restart` returns before the daemon binds).
        // The watchdog is NOT restarted here: it was armed at request time
        // and keeps bounding the whole flow.
        root.probeRecoveryLeft = 8
        socketProbe.running = true
        if (root.settingsOpen) root.openSettings()
      } else {
        root.daemonRestartState = "failed"
        if (exitCode === 126) {
          root.daemonRestartError = "Authentication dismissed"
        } else {
          var err = String(daemonRestartStderr.text || "").trim()
          root.daemonRestartError = err !== "" ? err : ("Restart failed (" + exitCode + ")")
        }
      }
    }
  }

  // Read the daemon configuration for the settings menu.
  Process {
    id: configGetProc
    command: [root.configCommand, "config", "get", "--json"]
    // The in-flight epoch is captured when this spawn actually STARTS: a
    // newer request (bumping configGetEpoch without starting yet — Quickshell
    // chains spawns) leaves the guard out of sync, so this process's stale
    // response is dropped.
    property bool startedOk: false
    onStarted: {
      startedOk = true
      root.configInFlight = root.configGetEpoch
    }
    onRunningChanged: {
      if (!running && !startedOk && root.settingsOpen) {
        // FailedToStart (omavry not on PATH): Quickshell emits no `exited`.
        startedOk = false
        root.settingsError = "omavry could not be started"
      }
    }
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyConfig(text)
    }
    stderr: StdioCollector { id: configGetStderr; waitForEnd: true }
    onExited: function(exitCode) {
      if (exitCode !== 0 && root.configInFlight === root.configGetEpoch) {
        // Surface the CLI's own stderr (polkit denial, daemon error) instead
        // of flattening every failure into "Daemon unavailable" — the
        // set-side procs in this file already do.
        var err = String(configGetStderr.text || "").trim()
        root.settingsError = err !== "" ? err : "Daemon unavailable"
      }
    }
  }

  // Read the running daemon's version for the settings-page footer. GetStatus is
  // readable by every local user, so this does not require polkit.
  Process {
    id: daemonVersionProc
    command: [root.configCommand, "status", "--json"]
    // FailedToStart emits no `exited`: without the unwedge the footer would
    // show a stale daemon version from a previous session.
    property bool startedOk: false
    onStarted: startedOk = true
    onRunningChanged: {
      if (!running && !startedOk) {
        startedOk = false
        root.daemonVersion = ""
      }
    }
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyDaemonVersion(text)
    }
    onExited: function(exitCode) {
      // Do NOT reset startedOk here: `exited` fires before `runningChanged`,
      // so a reset would re-arm the FailedToStart guard for this very run and
      // the guard would then wipe the version a successful fetch just set
      // (drift detection died with it). The reset for the NEXT request
      // happens onStarted-adjacent at the spawn site (line ~433).
      if (exitCode !== 0) root.daemonVersion = ""
    }
  }

  // Write one setting back to the daemon.
  Process {
    id: configSetProc
    stdout: StdioCollector { waitForEnd: true }
    stderr: StdioCollector { id: configSetStderr; waitForEnd: true }
    // FailedToStart (omavry missing from the shell's PATH) emits no `exited`,
    // so without this the busy flag — now a real re-entrancy gate — would
    // wedge at true and every later settings write would be silently
    // ignored.
    property bool startedOk: false
    onStarted: startedOk = true
    onRunningChanged: {
      if (!running && !startedOk && root.settingsBusy) {
        startedOk = false
        root.settingsBusy = false
        root.rollbackSetting()
        root.settingsError = "omavry could not be started"
      }
    }
    onExited: function(exitCode) {
      startedOk = false
      root.settingsBusy = false
      if (exitCode !== 0) {
        root.rollbackSetting()
        var err = String(configSetStderr.text || "").trim()
        root.settingsError = err !== "" ? err : "Could not apply setting"
      }
    }
  }

  // Read the detected volumes and their statuses for the settings panel.
  Process {
    id: volumesGetProc
    command: [root.configCommand, "volumes", "--json"]
    property bool startedOk: false
    onStarted: {
      startedOk = true
      root.volumesInFlight = root.volumesGetEpoch
    }
    onRunningChanged: {
      if (!running && !startedOk && root.settingsOpen) {
        startedOk = false
        root.volumesError = "omavry could not be started"
      }
    }
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyVolumes(text)
    }
    stderr: StdioCollector { id: volumesGetStderr; waitForEnd: true }
    onExited: function(exitCode) {
      if (exitCode !== 0 && root.volumesInFlight === root.volumesGetEpoch) {
        var err = String(volumesGetStderr.text || "").trim()
        root.volumesError = err !== "" ? err : "Could not read volumes"
      }
    }
  }

  // Mount and index one volume. `omavry` prints the real failure (polkit
  // denial, daemon error) on stderr with exit 1; show it instead of a
  // flattened generic message.
  Process {
    id: volumeMountProc
    stdout: StdioCollector { waitForEnd: true }
    stderr: StdioCollector { id: volumeMountStderr; waitForEnd: true }
    // FailedToStart (omavry missing) emits no `exited`: without the
    // startedOk unwedge one failed spawn wedges volumesBusy at true and
    // every mount/unmount button renders inert with no explanation, across
    // settings reopens.
    property bool startedOk: false
    onStarted: startedOk = true
    onRunningChanged: {
      if (!running && !startedOk && root.volumesBusy) {
        startedOk = false
        root.volumesBusy = false
        root.volumesError = "omavry could not be started"
      }
    }
    onExited: function(exitCode) {
      startedOk = false
      root.volumesBusy = false
      if (exitCode !== 0) {
        var err = String(volumeMountStderr.text || "").trim()
        root.volumesError = err !== "" ? err : "Could not mount volume"
      } else root.refreshVolumes()
    }
  }

  // Unmount one volume and drop its index entries.
  Process {
    id: volumeUnmountProc
    stdout: StdioCollector { waitForEnd: true }
    stderr: StdioCollector { id: volumeUnmountStderr; waitForEnd: true }
    // Same FailedToStart unwedge as the mount proc.
    property bool startedOk: false
    onStarted: startedOk = true
    onRunningChanged: {
      if (!running && !startedOk && root.volumesBusy) {
        startedOk = false
        root.volumesBusy = false
        root.volumesError = "omavry could not be started"
      }
    }
    onExited: function(exitCode) {
      startedOk = false
      root.volumesBusy = false
      if (exitCode !== 0) {
        var err = String(volumeUnmountStderr.text || "").trim()
        root.volumesError = err !== "" ? err : "Could not unmount volume"
      } else root.refreshVolumes()
    }
  }

  // Poll while the settings panel is open so "indexing" transitions to
  // "indexed" without the user reopening the panel.
  Timer {
    id: volumesTimer
    interval: 2000
    repeat: true
    running: root.settingsOpen
    onTriggered: root.refreshVolumes()
  }

  PanelWindow {
    id: panel
    visible: root.opened
    anchors { top: true; bottom: true; left: true; right: true }
    color: "transparent"
    WlrLayershell.namespace: "omavrything"
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.keyboardFocus: root.opened ? WlrKeyboardFocus.Exclusive : WlrKeyboardFocus.None
    exclusionMode: ExclusionMode.Ignore

    MouseArea { anchors.fill: parent; onClicked: root.dismiss() }

    BorderSurface {
      id: card
      width: Math.min(root.maxWidth, Math.round(panel.width * root.widthFraction))
      height: Math.min(root.maxHeight, Math.round(panel.height * root.heightFraction))
      radius: root.cornerRadius
      color: Util.alpha(root.background, root.backgroundOpacity)
      borderSpec: root.borderSpec
      padding: root.contentMargin
      anchors.centerIn: parent

      MouseArea { anchors.fill: parent; onClicked: {} }

      Column {
        anchors.fill: parent
        anchors.topMargin: card.contentTopInset
        anchors.rightMargin: card.contentRightInset
        anchors.bottomMargin: card.contentBottomInset
        anchors.leftMargin: card.contentLeftInset
        spacing: root.contentSpacing

        // ---------------------------------------------------------- input row
        Item {
          width: parent.width
          height: root.inputHeight

          Text {
            id: searchGlyph
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            text: "󰍉"
            color: root.foreground
            opacity: 0.7
            font.family: root.fontFamily
            font.pixelSize: Style.font.heading
          }

          // Settings button (top-right). The settings menu itself is planned for
          // a later milestone; the button is a placeholder for now.
          Item {
            id: settingsButton
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            width: Style.space(28)
            height: Style.space(28)

            Text {
              anchors.centerIn: parent
              text: "󰒓"
              color: root.foreground
              opacity: settingsMouse.containsMouse ? 0.95 : 0.6
              font.family: root.fontFamily
              font.pixelSize: Style.font.heading
            }

            MouseArea {
              id: settingsMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.openSettings()
            }
          }

          // The search input is a custom, non-native field: a focusable Item
          // that renders the query with a Text element and edits it from
          // Keys.onPressed. It deliberately does NOT use a TextInput/TextEdit.
          //
          // On Qt 6.12 a native editable TextInput connects to
          // QClipboard::dataChanged and synchronously reads the foreign text
          // over the Wayland transfer with no aggregate byte limit and no total
          // deadline, so a streaming clipboard owner could stall or exhaust the
          // shared shell with no paste action and no field focus. Gating the
          // Loader on `opened` only removed the input while the window was
          // hidden; the class remained while the overlay was open. A custom
          // input has no clipboard connection at all, so the class cannot
          // recur. Paste exists as an explicit, bounded Ctrl+V action (see
          // pasteFromClipboard) — never as an ambient transfer. The Loader
          // still gates creation on the open state so the field only exists
          // while the user is actually searching. Complex-input-method
          // composition (IME preedit) is not supported by this custom field.
          Loader {
            id: inputLoader
            anchors.left: searchGlyph.right
            anchors.leftMargin: Style.space(10)
            anchors.right: settingsButton.left
            anchors.rightMargin: Style.space(10)
            anchors.top: parent.top
            anchors.bottom: parent.bottom
            active: root.opened
            sourceComponent: Item {
              id: input
              anchors.fill: parent
              focus: true

              // Blink the caret while the field has focus.
              property bool caretOn: true
              onActiveFocusChanged: if (activeFocus) caretOn = true
              Timer {
                interval: 500
                repeat: true
                running: input.activeFocus
                onTriggered: input.caretOn = !input.caretOn
              }

              // Append a printable character and mirror the query to the bar.
              function appendText(ch) {
                if (!ch) return
                root.filterText += ch
                root.selectedIndex = 0
                root.writeQuery(root.filterText)
                root.rebuild()
              }

              // Number of trailing UTF-16 units forming the last code point of
              // `s` (2 when it ends in a surrogate pair, else 1).
              function lastCodePointUnits(s) {
                var len = s.length
                if (len >= 2) {
                  var tail = s.charCodeAt(len - 1)
                  var head = s.charCodeAt(len - 2)
                  if (tail >= 0xDC00 && tail <= 0xDFFF
                      && head >= 0xD800 && head <= 0xDBFF) return 2
                }
                return 1
              }

              // Remove the last character and mirror the query to the bar.
              function backspace() {
                var len = root.filterText.length
                if (len === 0) return
                // Remove a whole code point: when the query ends in a
                // surrogate pair (an emoji, a CJK Ext-B filename), stripping
                // one UTF-16 unit would leave a lone high surrogate that
                // cannot round-trip through the query file or the daemon's
                // JSON protocol.
                root.filterText = root.filterText.substring(
                      0, len - lastCodePointUnits(root.filterText))
                root.selectedIndex = 0
                root.writeQuery(root.filterText)
                root.rebuild()
              }

              Text {
                id: inputText
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                width: Math.max(0, parent.width - cursor.width)
                text: root.filterText
                // The query is user-typed, but it is still rendered as plain
                // text: Text defaults to AutoText, which would hand a query
                // that "looks like" rich text to Qt's rich-text engine.
                textFormat: Text.PlainText
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.heading
                elide: Text.ElideRight
                clip: true
              }

              // Reddish cue on the last character when the query has no match
              // (Everything-style). Only shown when the text is not elided, so
              // the last character is actually visible.
              Text {
                id: lastChar
                anchors.verticalCenter: parent.verticalCenter
                x: inputText.contentWidth - lastChar.contentWidth
                visible: root.noMatch && root.filterText.length > 0
                  && inputText.contentWidth <= inputText.width
                text: root.filterText.length > 0
                  ? root.filterText.substring(
                        root.filterText.length
                        - input.lastCodePointUnits(root.filterText)) : ""
                // Stripping a whole code point through the shared helper: with
                // a surrogate-pair tail, `charAt(len - 1)` would render the
                // lone low surrogate, losing the visible last character.
                textFormat: Text.PlainText
                color: "#e06c75"
                font.family: root.fontFamily
                font.pixelSize: Style.font.heading
              }

              // Caret at the end of the query. The custom field has no in-text
              // cursor movement; the query is edited at its end.
              Rectangle {
                id: cursor
                x: Math.min(inputText.contentWidth, inputText.width)
                anchors.verticalCenter: parent.verticalCenter
                width: Math.max(1, Style.space(2))
                height: inputText.height
                color: root.foreground
                visible: input.activeFocus
                opacity: input.caretOn ? 1 : 0
              }

              Text {
                anchors.fill: parent
                text: "Search files…"
                visible: root.filterText.length === 0
                color: root.foreground
                opacity: 0.45
                font.family: root.fontFamily
                font.pixelSize: Style.font.heading
                verticalAlignment: Text.AlignVCenter
              }

              Keys.onPressed: function(event) {
                if (event.key === Qt.Key_Escape) {
                  // Esc backs out ONE level: settings first, then the
                  // overlay. Escaping from inside the settings panel used to
                  // dismiss the entire overlay, discarding in-flight settings
                  // work mid-interaction (closeSettings was keyboard-
                  // unreachable; the ✕ was the only way out).
                  if (root.settingsOpen) root.closeSettings(); else root.dismiss()
                  event.accepted = true
                }
                else if (event.key === Qt.Key_Up) { root.select(-1); event.accepted = true }
                else if (event.key === Qt.Key_Down) { root.select(1); event.accepted = true }
                else if (event.key === Qt.Key_PageUp) { root.select(-10); event.accepted = true }
                else if (event.key === Qt.Key_PageDown) { root.select(10); event.accepted = true }
                else if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) { root.activate(); event.accepted = true }
                else if (event.key === Qt.Key_Backspace || event.key === Qt.Key_Delete) { input.backspace(); event.accepted = true }
                else if ((event.modifiers & Qt.ControlModifier) && event.key === Qt.Key_V) {
                  root.pasteFromClipboard(); event.accepted = true
                }
                else if (event.text.length > 0 && event.text.charCodeAt(0) >= 0x20) { input.appendText(event.text); event.accepted = true }
              }
            }
          }
        }

        // --------------------------------------------------------- header row
        Item {
          width: parent.width
          height: root.headerHeight

          Row {
            anchors.fill: parent
            spacing: root.columnGap

            // Each header is clickable: clicking sorts by that column, and
            // clicking again toggles ascending/descending. The active column
            // shows an arrow and is drawn brighter.
            Item {
              width: root.nameWidth
              height: parent.height
              Text {
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Name" + root.sortIndicator("name")
                color: root.foreground
                opacity: root.sortKey === "name" ? 0.85 : 0.5
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
                elide: Text.ElideRight
              }
              MouseArea {
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.toggleSort("name")
              }
            }
            Item {
              width: root.sizeWidth
              height: parent.height
              Text {
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                text: "Size" + root.sortIndicator("size")
                color: root.foreground
                opacity: root.sortKey === "size" ? 0.85 : 0.5
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
                horizontalAlignment: Text.AlignRight
              }
              MouseArea {
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.toggleSort("size")
              }
            }
            Item {
              width: root.modifiedWidth
              height: parent.height
              Text {
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                text: "Modified" + root.sortIndicator("modified")
                color: root.foreground
                opacity: root.sortKey === "modified" ? 0.85 : 0.5
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
                horizontalAlignment: Text.AlignRight
              }
              MouseArea {
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.toggleSort("modified")
              }
            }
            Item {
              width: root.pathWidth
              height: parent.height
              Text {
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Path" + root.sortIndicator("path")
                color: root.foreground
                opacity: root.sortKey === "path" ? 0.85 : 0.5
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
                elide: Text.ElideRight
              }
              MouseArea {
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.toggleSort("path")
              }
            }
          }
        }

        // ------------------------------------------------------------ results
        Item {
          width: parent.width
          height: parent.height - root.inputHeight - root.headerHeight - root.contentSpacing * 2

          ListView {
            id: resultList
            anchors.fill: parent
            visible: root.results.length > 0 && !root.settingsOpen
            // Dim the stale page while the current query has no match, so it
            // reads as "last results", not "current results".
            opacity: root.noMatch ? 0.45 : 1
            model: displayModel
            clip: true
            spacing: 0
            boundsBehavior: Flickable.StopAtBounds

            delegate: Rectangle {
              id: rowDelegate
              required property int index
              required property string name
              required property string path
              required property string parentPath
              required property string sizeText
              required property string modifiedText
              required property bool isDir
              readonly property bool hasCursor: root.cursorActive && index === root.selectedIndex

              width: ListView.view.width
              height: root.rowHeight
              radius: root.cornerRadius
              color: hasCursor ? root.selectedBackground : "transparent"

              Row {
                anchors.fill: parent
                anchors.leftMargin: Style.space(6)
                anchors.rightMargin: Style.space(6)
                spacing: root.columnGap

                // Every cell renders index-derived text. File names and parent
                // paths are attacker-controlled: any local user can create a
                // directory whose name is HTML. Text defaults to AutoText,
                // which hands a string that "looks like" rich text to Qt's
                // rich-text engine; an <img src="..."> in a directory name
                // would then load and decode an attacker-chosen local file
                // (PNG/JPG/SVG/PDF/...) — or fetch a remote URL — during a
                // search, a memory-exhaustion vector in the shared shell.
                // PlainText disables rich-text parsing entirely, so no
                // resource is ever loaded. Do not remove these.
                Text {
                  width: root.nameWidth
                  anchors.verticalCenter: parent.verticalCenter
                  text: rowDelegate.name
                  textFormat: Text.PlainText
                  color: rowDelegate.hasCursor ? root.selectedText : root.foreground
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                  elide: Text.ElideRight
                }
                Text {
                  width: root.sizeWidth
                  anchors.verticalCenter: parent.verticalCenter
                  text: rowDelegate.sizeText
                  textFormat: Text.PlainText
                  color: rowDelegate.hasCursor ? root.selectedText : root.foreground
                  opacity: 0.75
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                  horizontalAlignment: Text.AlignRight
                }
                Text {
                  width: root.modifiedWidth
                  anchors.verticalCenter: parent.verticalCenter
                  text: rowDelegate.modifiedText
                  textFormat: Text.PlainText
                  color: rowDelegate.hasCursor ? root.selectedText : root.foreground
                  opacity: 0.75
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                  horizontalAlignment: Text.AlignRight
                }
                Text {
                  width: root.pathWidth
                  anchors.verticalCenter: parent.verticalCenter
                  text: rowDelegate.parentPath
                  textFormat: Text.PlainText
                  color: rowDelegate.hasCursor ? root.selectedText : root.foreground
                  opacity: 0.55
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                  elide: Text.ElideLeft
                }
              }

              MouseArea {
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onContainsMouseChanged: if (containsMouse) { root.cursorActive = true; root.selectedIndex = index }
                onClicked: { root.cursorActive = true; root.selectedIndex = index; root.activate() }
              }
            }
          }

          Text {
            anchors.centerIn: parent
            visible: root.results.length === 0 && !root.settingsOpen
            text: !root.daemonAvailable
              ? "Search daemon unavailable"
              : (root.searchError !== ""
                 ? root.searchError
                 : (root.indexLoading
                 ? (root.reloadAttempts >= 24
                    // Budget spent (see reloadRetry): keep going only when
                    // the user acts, instead of an eternal "Reloading…".
                    ? "Still reloading — type to retry"
                    : "Reloading index…")
                 : (root.filterText ? "No matches for “" + root.filterText + "”" : "Type to search files")))
            // Echoes the user's query; render as plain text so a query that
            // looks like rich text is never parsed by the rich-text engine.
            textFormat: Text.PlainText
            color: root.foreground
            opacity: 0.6
            font.family: root.fontFamily
            font.pixelSize: Style.font.body
          }

          // ---------------------------------------------------- settings menu
          Flickable {
            id: settingsPanel
            anchors.fill: parent
            visible: root.settingsOpen
            contentWidth: width
            contentHeight: settingsColumn.implicitHeight
            clip: true
            boundsBehavior: Flickable.StopAtBounds

            Column {
              id: settingsColumn
              width: parent.width
              spacing: root.contentSpacing

            // Header: title + close button.
            Item {
              width: parent.width
              height: root.headerHeight

              Text {
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Settings"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
                font.bold: true
              }

              Item {
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                width: Style.space(24)
                height: Style.space(24)

                Text {
                  anchors.centerIn: parent
                  text: "󰅖"
                  color: root.foreground
                  opacity: closeMouse.containsMouse ? 0.95 : 0.6
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                }

                MouseArea {
                  id: closeMouse
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: Qt.PointingHandCursor
                  onClicked: root.closeSettings()
                }
              }
            }

            // System-daemon setup: offered only while the daemon is
            // unavailable, and only ever run on an explicit click (the plugin
            // never raises the pkexec prompt on its own; marketplace finding,
            // 2026-12-04).
            Item {
              width: parent.width
              height: root.rowHeight
              visible: !root.daemonAvailable

              Text {
                width: root.nameWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "System daemon"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              Text {
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                text: {
                  if (root.daemonSetupState === "running") return "Setting up…"
                  if (root.daemonSetupState === "failed") {
                    return root.daemonSetupError !== "" ? root.daemonSetupError : "Setup failed"
                  }
                  // The unit is installed but no socket is reachable. A
                  // writable-socket miss is transient (restarting, or
                  // systemd's restart backoff) — do not invite a re-install
                  // during it. An existing-but-unwritable socket is NOT
                  // transient (no session ACL after a restart): say what to
                  // do instead of "starting…" forever.
                  if (root.daemonUnitPresent) {
                    return root.daemonSocketLocked
                      ? "Installed — access restricted: log out and back in"
                      : "Installed — daemon starting…"
                  }
                  return "Not installed — click to set up"
                }
                textFormat: Text.PlainText
                color: root.foreground
                opacity: {
                  if (root.daemonSetupState === "running") return 0.6
                  if (root.daemonSetupState === "failed") return 0.85
                  if (!setupMouse.enabled) return 0.6
                  return setupMouse.containsMouse ? 0.95 : 0.6
                }
                font.family: root.fontFamily
                font.pixelSize: Style.font.body

                MouseArea {
                  id: setupMouse
                  anchors.fill: parent
                  hoverEnabled: true
                  // Installed and idle (starting / access-restricted): not
                  // clickable. The click runs bootstrap --force — a pointless
                  // polkit prompt while the daemon is merely restarting, and
                  // a re-install is exactly the wrong advice while the socket
                  // is access-restricted.
                  enabled: !(root.daemonUnitPresent && root.daemonSetupState === "idle")
                  cursorShape: !enabled ? Qt.ArrowCursor
                    : (root.daemonSetupState === "running" ? Qt.BusyCursor : Qt.PointingHandCursor)
                  onClicked: root.runDaemonSetup()
                }
              }
            }

            // Restart the system daemon. pkexec-gated: the click raises the
            // polkit dialog and restarts omavrythingd.service as root. Shown
            // while the system daemon's socket is the connected one (the setup
            // row above covers not-installed), and kept visible while a
            // restart is in flight or failed, because a successful (or even
            // failed) restart tears the socket down and would otherwise hide
            // the state text the moment it mattered.
            Item {
              width: parent.width
              height: root.rowHeight
              visible: (root.daemonAvailable
                         && root.socketPath === "/run/omavrything/omavrything.sock")
                       || root.daemonRestartState !== "idle"

              Text {
                width: root.nameWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Restart daemon"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              Text {
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                text: {
                  if (root.daemonRestartState === "running") return "Restarting…"
                  if (root.daemonRestartState === "failed") {
                    return root.daemonRestartError !== "" ? root.daemonRestartError : "Restart failed"
                  }
                  return "Click to restart — authentication required"
                }
                textFormat: Text.PlainText
                color: root.foreground
                opacity: {
                  if (root.daemonRestartState === "running") return 0.6
                  if (root.daemonRestartState === "failed") return 0.85
                  return restartMouse.containsMouse ? 0.95 : 0.6
                }
                font.family: root.fontFamily
                font.pixelSize: Style.font.body

                MouseArea {
                  id: restartMouse
                  anchors.fill: parent
                  hoverEnabled: true
                  cursorShape: root.daemonRestartState === "running"
                    ? Qt.BusyCursor : Qt.PointingHandCursor
                  onClicked: root.restartDaemon()
                }
              }
            }

            // Opacity (0.3–1.0): dragging right makes the tile more opaque.
            Item {
              width: parent.width
              height: root.rowHeight

              Text {
                width: root.nameWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Opacity"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              PanelSlider {
                anchors.left: parent.left
                anchors.leftMargin: root.nameWidth + root.columnGap
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                minimum: 0.3
                maximum: 1.0
                step: 0.05
                value: root.backgroundOpacity
                trackColor: Util.alpha(root.foreground, 0.2)
                fillColor: root.foreground
                knobColor: root.foreground
                onMoved: function(v) { root.backgroundOpacity = v }
                onReleased: function(v) {
                  root.backgroundOpacity = v
                  root.setSetting("background_opacity", v.toFixed(2))
                }
              }
            }

            // Snapshot interval.
            Item {
              width: parent.width
              height: root.rowHeight

              Text {
                width: root.nameWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Snapshot interval"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              Dropdown {
                anchors.left: parent.left
                anchors.leftMargin: root.nameWidth + root.columnGap
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                showLabel: false
                value: root.settingValue("snapshot_interval", "300")
                options: root.snapshotOptions
                foreground: root.foreground
                background: root.background
                popupBorder: root.border
                accent: Color.accent
                fontFamily: root.fontFamily
                onChanged: function(v) { root.setSetting("snapshot_interval", v) }
              }
            }

            // Eviction cadence: the idle period after which the index is evicted
            // to its snapshot image (0 s disables; 10-60 s in 10 s steps; default
            // 0 s, disabled). Optional, experimental memory-saving feature.
            Item {
              width: parent.width
              height: root.rowHeight

              Text {
                width: root.nameWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Index eviction timer"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              Dropdown {
                anchors.left: parent.left
                anchors.leftMargin: root.nameWidth + root.columnGap
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                showLabel: false
                value: root.settingValue("evict_idle_secs", "0")
                options: root.evictionOptions
                foreground: root.foreground
                background: root.background
                popupBorder: root.border
                accent: Color.accent
                fontFamily: root.fontFamily
                onChanged: function(v) { root.setSetting("evict_idle_secs", v) }
              }
            }

            // Log level.
            Item {
              width: parent.width
              height: root.rowHeight

              Text {
                width: root.nameWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Log level"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              Dropdown {
                anchors.left: parent.left
                anchors.leftMargin: root.nameWidth + root.columnGap
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                showLabel: false
                value: root.settingValue("log_level", "info")
                options: ["error", "warn", "info", "debug", "trace"]
                foreground: root.foreground
                background: root.background
                popupBorder: root.border
                accent: Color.accent
                fontFamily: root.fontFamily
                onChanged: function(v) { root.setSetting("log_level", v) }
              }
            }

            // NTFS support. Sits directly above the Volumes section because it
            // gates whether NTFS volumes are detected and listed.
            Item {
              width: parent.width
              height: root.rowHeight

              Text {
                width: root.nameWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "NTFS support"
                color: root.foreground
                font.family: root.fontFamily
                font.pixelSize: Style.font.body
              }

              ToggleSwitch {
                anchors.left: parent.left
                anchors.leftMargin: root.nameWidth + root.columnGap
                anchors.verticalCenter: parent.verticalCenter
                checked: root.settingValue("ntfs", "true") === "true"
                foreground: root.foreground
                accent: Color.accent
                onToggled: root.setSetting("ntfs", !checked)
              }
            }

            // Breathing room between the NTFS toggle and the volume table.
            Item {
              width: parent.width
              height: root.contentSpacing * 2
            }

            // Volumes: every detected block filesystem, its indexing status,
            // and mount/unmount actions. NTFS rows disappear when the toggle
            // above is off (the daemon filters them out).
            Text {
              width: parent.width
              text: "Volumes"
              color: root.foreground
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              font.bold: true
            }

            // Column headers.
            Item {
              width: parent.width
              height: root.headerHeight

              Text {
                width: root.volMountWidth
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                text: "Mount point"
                color: root.foreground
                opacity: 0.6
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }

              Text {
                anchors.left: parent.left
                anchors.leftMargin: root.volMountWidth + root.columnGap
                width: root.volFsWidth
                anchors.verticalCenter: parent.verticalCenter
                text: "Type"
                color: root.foreground
                opacity: 0.6
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }

              Text {
                anchors.left: parent.left
                anchors.leftMargin: root.volMountWidth + root.volFsWidth + root.columnGap * 2
                width: root.volLabelWidth
                anchors.verticalCenter: parent.verticalCenter
                text: "Label"
                color: root.foreground
                opacity: 0.6
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }

              Text {
                anchors.left: parent.left
                anchors.leftMargin: root.volMountWidth + root.volFsWidth + root.volLabelWidth + root.columnGap * 3
                anchors.right: parent.right
                anchors.rightMargin: root.volButtonSize * 2 + root.columnGap * 2
                anchors.verticalCenter: parent.verticalCenter
                text: "Status"
                color: root.foreground
                opacity: 0.6
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }
            }

            Text {
              width: parent.width
              visible: root.volumes.length === 0
              text: "No volumes detected"
              color: root.foreground
              opacity: 0.6
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
            }

            Repeater {
              model: root.volumes

              delegate: Item {
                width: parent.width
                height: root.rowHeight

                // Mount point (the device path when the volume is unmounted).
                Text {
                  width: root.volMountWidth
                  anchors.left: parent.left
                  anchors.verticalCenter: parent.verticalCenter
                  text: modelData.mount_point && modelData.mount_point !== ""
                    ? modelData.mount_point
                    : modelData.device
                  elide: Text.ElideRight
                  color: root.foreground
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                }

                // Filesystem type.
                Text {
                  anchors.left: parent.left
                  anchors.leftMargin: root.volMountWidth + root.columnGap
                  width: root.volFsWidth
                  anchors.verticalCenter: parent.verticalCenter
                  text: modelData.fstype
                  elide: Text.ElideRight
                  color: root.foreground
                  opacity: 0.8
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                }

                // Label (empty when the volume has none).
                Text {
                  anchors.left: parent.left
                  anchors.leftMargin: root.volMountWidth + root.volFsWidth + root.columnGap * 2
                  width: root.volLabelWidth
                  anchors.verticalCenter: parent.verticalCenter
                  text: modelData.label || ""
                  elide: Text.ElideRight
                  color: root.foreground
                  opacity: 0.8
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                }

                // Status.
                Text {
                  anchors.left: parent.left
                  anchors.leftMargin: root.volMountWidth + root.volFsWidth + root.volLabelWidth + root.columnGap * 3
                  anchors.right: mountButton.left
                  anchors.rightMargin: root.columnGap
                  anchors.verticalCenter: parent.verticalCenter
                  text: modelData.status
                  elide: Text.ElideRight
                  color: modelData.status === "indexing" ? Color.accent : root.foreground
                  opacity: modelData.status === "unmounted" ? 0.6 : 0.9
                  font.family: root.fontFamily
                  font.pixelSize: Style.font.body
                }

                // Mount button.
                Item {
                  id: mountButton
                  anchors.right: unmountButton.left
                  anchors.rightMargin: root.columnGap
                  anchors.verticalCenter: parent.verticalCenter
                  width: root.volButtonSize
                  height: root.volButtonSize

                  Text {
                    anchors.centerIn: parent
                    text: "󰋊"
                    color: root.foreground
                    opacity: mountMouse.enabled
                      ? (mountMouse.containsMouse ? 0.95 : 0.7)
                      : 0.3
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.body
                  }

                  MouseArea {
                    id: mountMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    enabled: modelData.status === "unmounted" && !root.volumesBusy
                    cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
                    onClicked: root.mountVolume(modelData.device)
                  }
                }

                // Unmount button.
                Item {
                  id: unmountButton
                  anchors.right: parent.right
                  anchors.verticalCenter: parent.verticalCenter
                  width: root.volButtonSize
                  height: root.volButtonSize

                  Text {
                    anchors.centerIn: parent
                    text: "󰅖"
                    color: root.foreground
                    opacity: unmountMouse.enabled
                      ? (unmountMouse.containsMouse ? 0.95 : 0.7)
                      : 0.3
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.body
                  }

                  MouseArea {
                    id: unmountMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    enabled: modelData.mount_point && modelData.mount_point !== "" && !root.volumesBusy
                    cursorShape: enabled ? Qt.PointingHandCursor : Qt.ArrowCursor
                    onClicked: root.unmountVolume(modelData.device)
                  }
                }
              }
            }

            Text {
              width: parent.width
              visible: root.volumesError !== ""
              text: root.volumesError
              color: Color.accent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.WordWrap
            }

            Text {
              width: parent.width
              visible: root.settingsError !== ""
              text: root.settingsError
              color: Color.accent
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              wrapMode: Text.WordWrap
            }

            // Leave room for the pinned version footer so the last row can
            // scroll clear of it.
            Item {
              width: parent.width
              height: root.rowHeight
            }
            }
          }

          // Version footer: the installed plugin version and the running
          // daemon version, pinned to the bottom-right of the settings page.
          Text {
            anchors.right: parent.right
            anchors.bottom: parent.bottom
            anchors.margins: Style.space(6)
            visible: root.settingsOpen
            text: root.versionLabel
            textFormat: Text.PlainText
            color: root.versionMismatch ? Color.accent : root.foreground
            opacity: 0.5
            font.family: root.fontFamily
            font.pixelSize: Style.font.bodySmall
          }
        }
      }
    }
  }
}
