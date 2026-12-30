import QtQuick
import Quickshell
import Quickshell.Io

// Headless service that owns the plugin's persistent IPC target.
//
// A service is loaded at startup, so the target exists before the overlay is
// ever summoned. `focus` summons the overlay, whose open() focuses the input.
// The target and the summoned id are both the manifest plugin id.
//
// The service does NOT run scripts/bootstrap.sh on its own: that would raise
// the pkexec authentication dialog on every shell start until the daemon is
// installed, and any user-level malware could wait for that routine prompt and
// swap the installer the plugin runs as root (marketplace finding, 2026-12-04).
// The system daemon is instead set up from the search overlay's settings panel
// ("System daemon" row, visible while the daemon is unavailable) or the `setup`
// IPC below — both explicit user actions. bootstrap.sh escalates to root with
// pkexec (the Omarchy polkit agent — the omarchy.polkit shell plugin — shows
// the authentication dialog) and installs the systemd daemon, the omavrything
// user/group, and the D-Bus/polkit policy. The user authenticates once; no
// terminal and no manual command is required. NTFS indexing works out of the
// box because the system daemon keeps its capabilities.
Item {
  id: root

  property string omarchyPath: Quickshell.env("OMARCHY_PATH")
  property var shell: null
  property var manifest: null

  // The plugin root. This file lives at <plugin>/shell/omavrything/Service.qml,
  // so the plugin root is two directories up. Qt.resolvedUrl(".") resolves to
  // the directory containing this file (the same idiom Omarchy's own plugins
  // use). The HOME path is a fallback for the standard `omarchy plugin add`
  // location.
  readonly property string pluginDir: {
    var u = Qt.resolvedUrl(".").toString()
    if (u.indexOf("file://") === 0) u = u.substring(7)
    return u
  }
  readonly property string homePluginDir: (Quickshell.env("HOME") || "") + "/.config/omarchy/plugins/tech.alatcerdas.omavrything/"
  readonly property string bootstrapScript: pluginDir + "../../scripts/bootstrap.sh"
  readonly property string bootstrapScriptFallback: homePluginDir + "scripts/bootstrap.sh"

  // Guards against re-running while an attempt is in flight. A dismissed
  // prompt must never be re-raised automatically (marketplace finding,
  // 2026-12-04); the setup is only ever started by explicit user actions (the
  // settings panel or the `setup` IPC).
  property bool bootstrapRunning: false
  property string bootstrapError: ""
  property string bootstrapArg: ""

  // Retry the setup (the `setup` IPC / the settings panel), ignoring a previous
  // dismissal: this is only ever invoked by an explicit user action.
  function retrySetup() {
    if (root.bootstrapRunning) return
    root.runBootstrap("--force")
  }

  function runBootstrap(arg) {
    if (root.bootstrapRunning) return
    root.bootstrapRunning = true
    root.bootstrapError = ""
    root.bootstrapArg = arg
    bootstrapProcess.running = true
  }

  // No automatic bootstrap: see the header comment. The setup runs only from
  // the settings panel or the `setup` IPC, i.e. when the user asks for it.

  // The escalation. pkexec shows the Omarchy polkit dialog; the installer runs
  // as root. Exit 126 means the user dismissed the prompt.
  Process {
    id: bootstrapProcess
    // Pick whichever bootstrap.sh exists: the resolved plugin dir first, then
    // the standard `omarchy plugin add` location.
    command: ["sh", "-c",
      "s=\"$1\"; [ -f \"$s\" ] || s=\"$2\"; exec sh \"$s\" \"$3\"",
      "bootstrap", root.bootstrapScript, root.bootstrapScriptFallback, root.bootstrapArg]
    stdout: StdioCollector { id: bootstrapStdout; waitForEnd: true }
    stderr: StdioCollector { id: bootstrapStderr; waitForEnd: true }
    onExited: function(exitCode) {
      root.bootstrapRunning = false
      if (exitCode === 0) {
        root.bootstrapError = ""
      } else if (exitCode === 126) {
        root.bootstrapError = "Authentication dismissed"
      } else {
        const err = String(bootstrapStderr.text || "").trim()
        root.bootstrapError = err !== "" ? err : ("Setup failed (" + exitCode + ")")
      }
    }
  }

  IpcHandler {
    target: "tech.alatcerdas.omavrything"

    function focus(): string {
      if (!root.shell) return "unknown"
      return root.shell.summon("tech.alatcerdas.omavrything", "{}") ? "ok" : "unknown"
    }

    function ping(): string {
      return "ok"
    }

    // Retry the system-daemon setup (e.g. after dismissing the polkit prompt).
    function setup(): string {
      if (root.bootstrapRunning) return "busy"
      root.retrySetup()
      return "ok"
    }
  }
}
