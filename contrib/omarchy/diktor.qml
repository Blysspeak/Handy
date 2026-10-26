// Diktor in the Omarchy bar (Hyprland). Install as
// ~/.config/omarchy/bar/modules/diktor.qml and add { "id": "diktor", "type": "qml" }
// to bar.layout in ~/.config/omarchy/shell.json.
//
// State comes from $XDG_RUNTIME_DIR/diktor/voice-state.json, which the diktor
// daemon replaces atomically (src/voice_session/bar_state.rs):
//   {state, tooltip, language, icon, rescue, live, dictation}
// `icon` already applies the mode precedence (error, live, speech, listening,
// off), so the bar knows live is running even when it was started outside the
// panel. The icon is only the mode state: off, dictation (breathing) or live
// (two dots). Left click opens the Diktor panel
// (`diktor panel`, which flips $XDG_RUNTIME_DIR/diktor/panel), right click
// copies text that was never inserted (`diktor copy`); middle click is unused.
// While `rescue` is set, a popup shows that text with Copy / Close on the
// focused monitor's bar.
//
// The panel reads everything through `diktor ... --json` (`live targets`,
// `live sinks`, `live status`, `hotkeys`) and writes through the same CLI.
// Target, sink, status and hotkey processes run only while the panel is open;
// the dictation binding comes from `diktor hotkeys --json` and is shown as
// text only.
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Quickshell
import Quickshell.Hyprland
import Quickshell.Io
import qs.Commons
import qs.Ui

Item {
  id: root

  property var bar
  property string moduleName
  property var settings

  // "off" | "listening" | "speech" | "sending" | "error"; `state` is taken by Item.
  property string voiceState: "off"
  property string tooltip: ""
  property string language: ""
  property var rescue: null
  // Hidden locally when another bar popup takes over; a new failure (new id) reopens it.
  property string hiddenRescueId: ""
  readonly property string diktor: Quickshell.env("HOME") + "/.local/bin/diktor"

  // This bar's output against the one Hyprland has focused: popups show once,
  // on the monitor the owner is looking at.
  readonly property string screenName: {
    var window = button.QsWindow.window
    return window && window.screen ? String(window.screen.name || "") : ""
  }
  readonly property bool onFocusedMonitor: {
    var monitor = Hyprland.focusedMonitor
    return !monitor || screenName === "" || String(monitor.name) === screenName
  }

  // Panel state and data (loaded when it opens).
  property bool panelRequested: false
  readonly property bool panelOpen: panelRequested && onFocusedMonitor
  property var models: []
  property var voices: []
  property var glossary: []
  property var misses: []
  property var phrases: []
  property string ttsVoice: ""
  property real ttsSpeed: 0.95
  property string downloadFile: ""
  property string downloadText: ""
  property string panelError: ""
  property int editingPhrase: -1

  // Live mode and dictation delivery. Loaded with the panel; `liveState` also
  // drives the two dots on the icon. The sources are the panel's own choice
  // until live starts (--mic / --sink); the dictation target is asked every
  // run and is cleared when a run ends.
  property var liveTargets: []
  property var liveSinks: []
  property var liveDevices: []
  property string liveState: "off"
  // The file's live section: the icon follows it even when the panel is
  // closed, so live started from the CLI still shows.
  property var stateLive: null
  property string iconMode: "off"
  property var liveTracks: []
  property var liveDelivery: null
  property var liveTarget: null
  property string liveError: ""
  // The current run's journal, as `live status --json` reports it; the panel
  // never builds that path itself.
  property string liveJournal: ""
  property bool liveJournalEmpty: true
  property bool liveCopied: false
  property bool liveBusy: false
  property string liveHint: ""
  property string liveMic: ""
  property string liveSink: ""
  property string dictationMode: "window"
  property var dictationTarget: null
  property bool pickingDictationTarget: false
  property bool dictationWasRunning: false
  // The daemon's refusal or transport error for the last delivery attempt.
  property string dictationHint: ""
  property string hotkeyBinding: ""
  // The file `hotkeys --json` checked (or would check when nothing was found).
  property string hotkeyFile: ""
  property bool rescueCopied: false
  readonly property bool liveActive: liveState !== "off" || (stateLive !== null && stateLive.active === true)
  readonly property bool dictationRunning: ["listening", "speech", "sending"].indexOf(voiceState) >= 0

  implicitWidth: button.implicitWidth + (root.liveActive ? Style.space(10) : 0)
  implicitHeight: button.implicitHeight

  function apply(raw) {
    var data = {}
    try { data = JSON.parse(raw) } catch (e) {}
    voiceState = String(data.state || "off")
    iconMode = String(data.icon || data.state || "off")
    stateLive = data.live && typeof data.live === "object" ? data.live : null
    tooltip = String(data.tooltip || "")
    language = String(data.language || "")
    var next = data.rescue && data.rescue.text ? data.rescue : null
    // A copy already made shows "Скопировано" until the next failure.
    if (!next || !rescue || next.id !== rescue.id) rescueCopied = false
    rescue = next
  }

  // Called by the bar's one-popup-at-a-time coordinator.
  function close() {
    if (rescue) hiddenRescueId = rescue.id
    if (panelRequested) {
      cancelPanel()
      run(["panel", "close"])
    }
  }

  // Fire-and-forget CLI call through the bar (argv, no shell).
  function run(args) {
    if (root.bar) root.bar.run(Util.shellQuote(root.diktor) + " " + args.map(function(a) { return Util.shellQuote(String(a)) }).join(" "))
  }

  // CLI call whose JSON reply lands in `handler`, then the panel reloads.
  function call(args, reload) {
    var proc = callComponent.createObject(root, { command: [root.diktor].concat(args), reloadAfter: reload === true })
    proc.running = true
  }

  function loadPanel() {
    modelsProc.running = true
    voicesProc.running = true
    glossaryProc.running = true
    missesProc.running = true
    hotkeysProc.running = true
    loadPhrases()
    refreshLive()
  }

  function refreshLive() {
    targetsProc.running = true
    sinksProc.running = true
    devicesProc.running = true
    liveStatusProc.running = true
  }

  // Every process the panel started dies with it.
  function cancelPanel() {
    pickingDictationTarget = false
    liveCopied = false
    if (liveMenu.opened) liveMenu.close()
    for (var i = 0; i < children.length; i++) {
      var child = children[i]
      if (child && child.command !== undefined && child.running) child.running = false
    }
  }

  function loadPhrases() {
    var query = searchField.text.trim()
    phrasesProc.command = query
      ? [root.diktor, "phrases", "search", query, "--limit", "40", "--json"]
      : [root.diktor, "phrases", "recent", "--limit", "40", "--json"]
    phrasesProc.running = true
  }

  function parse(text, fallback) {
    try { return JSON.parse(String(text || "").trim()) } catch (e) { return fallback }
  }

  function asList(value) {
    return Array.isArray(value) ? value : []
  }

  // `diktor devices` is plain text, one name per line, the default suffixed.
  function parseDevices(text) {
    var lines = String(text || "").split("\n")
    var devices = []
    for (var i = 0; i < lines.length; i++) {
      var line = lines[i].trim()
      if (line === "") continue
      var isDefault = line.slice(-9) === "(default)"
      if (isDefault) line = line.slice(0, -9).trim()
      devices.push({ name: line, isDefault: isDefault })
    }
    return devices
  }

  // `diktor hotkeys --json`: {binding: string | null, file: string}. A null
  // binding is the CLI's "not found", not an error.
  function applyHotkeys(raw) {
    var reply = parse(raw, null)
    hotkeyBinding = reply && reply.binding ? String(reply.binding) : ""
    hotkeyFile = reply && reply.file ? String(reply.file) : ""
  }

  function applyLive(data) {
    if (!data || typeof data !== "object") return
    var state = String(data.state || "off")
    liveState = state
    liveTracks = asList(data.tracks)
    liveDelivery = data.delivery && typeof data.delivery === "object" ? data.delivery : null
    liveTarget = data.target && data.target.name ? data.target : null
    liveError = String(data.error || "")
    liveJournal = state === "off" ? "" : String(data.journal || "")
    liveJournalEmpty = state !== "off" && data.journalEmpty === true
    if (state === "off") {
      liveTracks = []
      liveDelivery = null
      liveTarget = null
      liveError = ""
      liveHint = ""
    }
  }

  // `live copy` puts the undelivered tail on the clipboard; nothing is read
  // back, so exit 0 is the confirmation.
  function copyLive() {
    if (liveCopyProc.running) return
    liveCopyProc.running = true
  }

  // One manual retry of the batch that failed, to the same bound session.
  // The daemon refuses when live is off or delivery never failed.
  function retryLive() {
    if (liveBusy) return
    liveBusy = true
    liveCall(["live", "retry", "--json"])
  }

  function openJournal() {
    if (liveJournal === "" || openJournalProc.running) return
    openJournalProc.running = true
  }

  function liveCall(args) {
    var proc = liveCallComponent.createObject(root, { command: [root.diktor].concat(args) })
    proc.running = true
  }

  function startLive(target) {
    if (!target || !target.sessionId || liveBusy) return
    if (dictationRunning) {
      liveHint = "недоступно, пока идёт диктовка"
      return
    }
    liveHint = ""
    pickingDictationTarget = false
    liveBusy = true
    var args = ["live", "start", "--to", String(target.sessionId)]
    if (liveMic !== "") args = args.concat(["--mic", liveMic])
    var sink = liveSink !== "" ? liveSink : defaultSinkNode()
    if (sink !== "") args = args.concat(["--sink", sink])
    args.push("--json")
    liveCall(args)
  }

  function stopLive() {
    if (liveBusy) return
    // A status reply from before the stop must not revive the dots.
    liveStatusProc.running = false
    liveBusy = true
    liveCall(["live", "stop", "--json"])
  }

  // Where the next dictation run delivers. The daemon holds the choice for
  // exactly one run, so the panel shows it only after the CLI accepted it.
  function setDictationDelivery(mode, target) {
    if (deliveryProc.running) return
    dictationHint = ""
    deliveryProc.pendingMode = mode
    deliveryProc.pendingTarget = target && target.sessionId ? target : null
    var args = ["dictation", "delivery", "--mode", mode]
    if (deliveryProc.pendingTarget) args = args.concat(["--target", String(deliveryProc.pendingTarget.sessionId)])
    deliveryProc.command = [root.diktor].concat(args)
    deliveryProc.running = true
  }

  // Session mode without a target is refused with a visible reason; the
  // picker opens so the refusal is actionable instead of silent.
  function chooseDictationMode(mode) {
    if (mode === "session" && !(dictationTarget && dictationTarget.sessionId)) {
      pickingDictationTarget = true
      setDictationDelivery("session", null)
      return
    }
    pickingDictationTarget = false
    setDictationDelivery(mode, mode === "session" ? dictationTarget : null)
  }

  function pickTarget(target) {
    if (pickingDictationTarget) {
      setDictationDelivery("session", target)
    } else {
      startLive(target)
    }
  }

  function defaultSinkNode() {
    var sinks = asList(liveSinks)
    for (var i = 0; i < sinks.length; i++) {
      if (sinks[i].isDefault) return String(sinks[i].nodeName || "")
    }
    return sinks.length ? String(sinks[0].nodeName || "") : ""
  }

  function defaultSinkLabel() {
    var sinks = asList(liveSinks)
    for (var i = 0; i < sinks.length; i++) {
      if (sinks[i].isDefault) return String(sinks[i].description || sinks[i].nodeName || "")
    }
    return ""
  }

  function defaultMicName() {
    var devices = asList(liveDevices)
    for (var i = 0; i < devices.length; i++) {
      if (devices[i].isDefault) return String(devices[i].name || "")
    }
    return ""
  }

  function micOptions() {
    var options = [{ value: "", label: "как в конфиге" + (defaultMicName() !== "" ? " · " + defaultMicName() : "") }]
    var devices = asList(liveDevices)
    for (var i = 0; i < devices.length; i++) {
      options.push({
        value: String(devices[i].name),
        label: String(devices[i].name) + (devices[i].isDefault ? " · по умолчанию" : "")
      })
    }
    return options
  }

  function sinkOptions() {
    var options = [{ value: "", label: "по умолчанию" + (defaultSinkLabel() !== "" ? " · " + defaultSinkLabel() : "") }]
    var sinks = asList(liveSinks)
    for (var i = 0; i < sinks.length; i++) {
      options.push({
        value: String(sinks[i].nodeName),
        label: String(sinks[i].description || sinks[i].nodeName) + " · " + String(sinks[i].nodeName)
          + (sinks[i].isDefault ? " · по умолчанию" : "")
      })
    }
    return options
  }

  function dictationSub() {
    if (voiceState === "sending") return "отправляю…"
    if (dictationRunning) return dictationMode === "session" ? "слушаю · уйдёт сообщением" : "слушаю · ещё раз — вставить"
    if (voiceState === "error") return "ошибка · текст в журнале"
    return "хоткей · " + (hotkeyBinding !== "" ? hotkeyBinding : "не найден")
  }

  function liveSub() {
    if (liveState === "starting") return "подключаю…"
    if (liveState === "degraded") return "одна дорожка потеряна"
    if (liveState === "error") return "обе дорожки потеряны"
    if (liveActive) return "слушаю созвон · две дорожки"
    return "слушать созвон · две дорожки"
  }

  function trackLabel(track) {
    return track.channel === "mic" ? "я" : "собеседник"
  }

  function trackHealth(track) {
    if (track.health === "listening") return "слушаю"
    if (track.health === "failed") return "потеряна"
    return "старт…"
  }

  // The tail end matters, not the head: ElideLeft draws the only ellipsis,
  // and this only bounds how much text the row carries.
  function trackTail(track) {
    var text = String(track && track.last ? track.last : "").replace(/\s+/g, " ").trim()
    return text.length > 110 ? text.slice(-110) : text
  }

  function targetStatus(sessionId) {
    var targets = asList(liveTargets)
    for (var i = 0; i < targets.length; i++) {
      if (targets[i].sessionId === sessionId) return String(targets[i].status || "")
    }
    return ""
  }

  function deliveryError() {
    return liveDelivery ? String(liveDelivery.error || "") : ""
  }

  readonly property bool liveCopyBlocked: !liveActive || liveJournalEmpty
  function copyBlockedReason() {
    if (!liveActive) return "live не идёт"
    if (liveJournalEmpty) return "в журнале пока нет текста"
    return ""
  }

  onPanelOpenChanged: {
    if (panelOpen) loadPanel()
    else cancelPanel()
  }

  // The target is asked for every dictation run (spec, use case 8): the run
  // consumes the choice and nothing is remembered after it ends.
  onVoiceStateChanged: {
    var running = ["listening", "speech", "sending"].indexOf(voiceState) >= 0
    if (dictationWasRunning && !running) {
      dictationMode = "window"
      dictationTarget = null
      dictationHint = ""
    }
    dictationWasRunning = running
  }

  onDictationModeChanged: if (dictationMode !== "session") pickingDictationTarget = false

  // The menu belongs to the running live view; nothing keeps it open after
  // the run ends or the panel closes.
  onLiveActiveChanged: if (!liveActive) {
    liveCopied = false
    if (liveMenu.opened) liveMenu.close()
  }

  FileView {
    id: stateFile
    path: Quickshell.env("XDG_RUNTIME_DIR") + "/diktor/voice-state.json"
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
    onLoaded: root.apply(text())
    onLoadFailed: {
      root.apply("")
      retry.start()
    }
  }

  FileView {
    id: panelFile
    path: Quickshell.env("XDG_RUNTIME_DIR") + "/diktor/panel"
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
    onLoaded: root.panelRequested = String(text()).trim() === "open"
    onLoadFailed: {
      root.panelRequested = false
      retry.start()
    }
  }

  // A missing file is never watched, and the bar usually starts before
  // Diktor creates it: look again until it exists, then changes are pushed.
  Timer {
    id: retry
    interval: 1000
    onTriggered: {
      stateFile.reload()
      panelFile.reload()
    }
  }

  Component {
    id: callComponent
    Process {
      property bool reloadAfter: false
      stdout: StdioCollector {
        waitForEnd: true
        onStreamFinished: {
          var reply = root.parse(text, null)
          root.panelError = reply && reply.ok === false ? String(reply.error || "") : ""
        }
      }
      stderr: StdioCollector {
        waitForEnd: true
        onStreamFinished: if (String(text).trim()) root.panelError = String(text).trim()
      }
      onExited: {
        if (reloadAfter && root.panelOpen) root.loadPanel()
        destroy()
      }
    }
  }

  Component {
    id: liveCallComponent
    Process {
      stdout: StdioCollector {
        waitForEnd: true
        onStreamFinished: {
          var reply = root.parse(text, null)
          if (reply && reply.state) root.applyLive(reply)
        }
      }
      stderr: StdioCollector {
        waitForEnd: true
        onStreamFinished: if (String(text).trim()) root.panelError = String(text).trim()
      }
      onExited: {
        root.liveBusy = false
        destroy()
      }
    }
  }

  // One Claude session row: name (derived names carry `авто`), cwd as the
  // second line, busy/idle on the right. Click starts live, or picks the
  // dictation target while that picker is open.
  Component {
    id: targetRow
    Item {
      required property var modelData
      Layout.fillWidth: true
      implicitHeight: line.implicitHeight

      RowLayout {
        id: line
        width: parent.width
        height: implicitHeight
        spacing: Style.space(6)

        ColumnLayout {
          Layout.fillWidth: true
          spacing: Style.space(1)

          RowLayout {
            spacing: Style.space(3)
            Text {
              text: modelData.name
              color: Color.popups.text
              textFormat: Text.PlainText
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }
            Text {
              visible: modelData.nameSource === "derived"
              text: "авто"
              color: Color.muted
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }
          }

          Text {
            Layout.fillWidth: true
            text: modelData.cwd
            color: Color.popups.text
            opacity: 0.55
            elide: Text.ElideMiddle
            textFormat: Text.PlainText
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
        }

        Text {
          text: modelData.status
          color: Color.popups.text
          opacity: 0.7
          font.family: Style.font.family
          font.pixelSize: Style.font.bodySmall
        }
      }

      MouseArea {
        anchors.fill: parent
        cursorShape: Qt.PointingHandCursor
        onClicked: root.pickTarget(modelData)
      }
    }
  }

  Process {
    id: modelsProc
    command: [root.diktor, "model", "list", "--json"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.models = root.parse(text, []) }
  }
  Process {
    id: voicesProc
    command: [root.diktor, "say", "--list-voices", "--json"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.voices = root.parse(text, []) }
  }
  Process {
    id: glossaryProc
    command: [root.diktor, "glossary", "list", "--json"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.glossary = root.parse(text, []) }
  }
  Process {
    id: missesProc
    command: [root.diktor, "misses", "--json"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.misses = root.parse(text, []).slice(0, 6) }
  }
  Process {
    id: hotkeysProc
    command: [root.diktor, "hotkeys", "--json"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.applyHotkeys(text) }
    stderr: StdioCollector { waitForEnd: true }
  }
  // The delivery choice for the next run: commit the panel state only when
  // the daemon accepted it, and show its own refusal otherwise.
  Process {
    id: deliveryProc
    property string pendingMode: "window"
    property var pendingTarget: null
    stdout: StdioCollector { waitForEnd: true }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (String(text).trim()) root.dictationHint = String(text).trim()
    }
    onExited: function(code) {
      if (code !== 0) {
        if (root.dictationHint === "") root.dictationHint = "не удалось выбрать доставку"
        return
      }
      root.dictationMode = pendingMode
      root.dictationTarget = pendingMode === "session" ? pendingTarget : null
      root.dictationHint = ""
      root.pickingDictationTarget = false
    }
  }
  Process {
    id: phrasesProc
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.phrases = root.parse(text, []) }
  }
  Process {
    id: targetsProc
    command: [root.diktor, "live", "targets", "--json"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.liveTargets = root.asList(root.parse(text, [])) }
  }
  Process {
    id: sinksProc
    command: [root.diktor, "live", "sinks", "--json"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.liveSinks = root.asList(root.parse(text, [])) }
    // pw-dump / pactl noise is not a panel error.
    stderr: StdioCollector { waitForEnd: true }
  }
  Process {
    id: devicesProc
    command: [root.diktor, "devices"]
    stdout: StdioCollector { waitForEnd: true; onStreamFinished: root.liveDevices = root.parseDevices(text) }
    // ALSA prints unknown-PCM lines even on success.
    stderr: StdioCollector { waitForEnd: true }
  }
  Process {
    id: liveStatusProc
    command: [root.diktor, "live", "status", "--json"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var reply = root.parse(text, null)
        // A dead daemon prints one text line and exits non-zero: live is off.
        root.applyLive(reply && reply.state ? reply : { state: "off", tracks: [] })
      }
    }
    stderr: StdioCollector { waitForEnd: true }
  }
  // `live copy` and `xdg-open` say nothing on success: exit 0 is the result.
  Process {
    id: liveCopyProc
    command: [root.diktor, "live", "copy"]
    stdout: StdioCollector { waitForEnd: true }
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (String(text).trim()) root.panelError = String(text).trim()
    }
    onExited: function(code) {
      if (code !== 0) return
      root.liveCopied = true
      liveCopiedTimer.restart()
    }
  }
  Timer {
    id: liveCopiedTimer
    interval: 1600
    onTriggered: root.liveCopied = false
  }
  Process {
    id: openJournalProc
    command: ["xdg-open", root.liveJournal]
    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: if (String(text).trim()) root.panelError = String(text).trim()
    }
  }
  // Status every second, and only while the panel shows a running live run.
  Timer {
    id: livePoll
    interval: 1000
    repeat: true
    running: root.panelOpen && root.liveActive
    onTriggered: liveStatusProc.running = true
    onRunningChanged: if (!running) liveStatusProc.running = false
  }
  Process {
    id: ttsProc
    command: [root.diktor, "tts", "set", "--json"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var reply = root.parse(text, {})
        if (reply.voice) root.ttsVoice = reply.voice
        if (reply.speed) root.ttsSpeed = reply.speed
      }
    }
    Component.onCompleted: running = true
  }
  // A download reports one JSON line per update.
  Process {
    id: downloadProc
    stdout: SplitParser {
      onRead: function(line) {
        var progress = root.parse(line, {})
        if (progress.total) root.downloadText = Math.floor(100 * progress.bytes / progress.total) + "%"
        if (progress.ok) root.downloadText = "готово"
      }
    }
    stderr: StdioCollector { waitForEnd: true; onStreamFinished: if (String(text).trim()) root.panelError = String(text).trim() }
    onExited: if (root.panelOpen) modelsProc.running = true
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: "󰍬"
    dimmed: root.iconMode === "off"
    active: root.iconMode !== "off"
    activeColor: root.iconMode === "error" ? Color.urgent : Color.accent
    tooltipText: (root.language ? "Diktor · " + root.language.toUpperCase() : "Diktor")
      + (root.liveActive ? "\nLive: " + root.liveSub() : "")
      + (root.tooltip ? "\n" + root.tooltip : "")
    onPressed: function(b) {
      if (b === Qt.RightButton) root.run(["copy"])
      else if (b === Qt.LeftButton) root.run(["panel", "open"])
    }
  }

  // Two dots beside the icon while live runs (mock case 4); the second is
  // quieter, as in the approved mock.
  Row {
    visible: root.liveActive
    anchors.right: button.right
    anchors.rightMargin: Style.space(2)
    anchors.verticalCenter: button.verticalCenter
    spacing: Style.space(2)

    Rectangle {
      width: Style.space(3)
      height: width
      radius: width / 2
      color: Color.accent
    }
    Rectangle {
      width: Style.space(3)
      height: width
      radius: width / 2
      color: Color.accent
      opacity: 0.35
    }
  }

  // The only animation: a subtle breath while speech is heard.
  SequentialAnimation on opacity {
    running: root.iconMode === "speech"
    loops: Animation.Infinite
    alwaysRunToEnd: true
    NumberAnimation { to: 0.6; duration: 650; easing.type: Easing.InOutSine }
    NumberAnimation { to: 1; duration: 650; easing.type: Easing.InOutSine }
  }

  // Text that could not be inserted. "hover" mode: no focus grab, so the
  // popup never takes keyboard focus from the window voice mode types into.
  PopupCard {
    id: popup
    anchorItem: button
    bar: root.bar
    owner: root
    triggerMode: "hover"
    open: root.onFocusedMonitor && !root.panelOpen && root.rescue !== null && root.rescue.id !== root.hiddenRescueId
    contentWidth: Style.space(380)
    contentHeight: fittedContentHeight(body.implicitHeight, Style.space(360))

    ColumnLayout {
      id: body
      anchors.fill: parent
      spacing: Style.space(8)

      Text {
        Layout.fillWidth: true
        text: root.rescueCopied ? "✓ Скопировано" : (root.rescue ? "⚠ " + root.rescue.title : "")
        color: root.rescueCopied ? Color.accent : Color.urgent
        font.family: Style.font.family
        font.pixelSize: Style.font.title
        font.bold: true
      }

      Text {
        Layout.fillWidth: true
        visible: !root.rescueCopied
        text: root.rescue ? root.rescue.reason : ""
        color: Color.popups.text
        opacity: 0.7
        wrapMode: Text.Wrap
        font.family: Style.font.family
        font.pixelSize: Style.font.bodySmall
      }

      Flickable {
        id: scroller
        Layout.fillWidth: true
        Layout.fillHeight: true
        visible: !root.rescueCopied
        Layout.preferredHeight: Math.min(phrase.implicitHeight, Style.space(200))
        contentHeight: phrase.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds

        Text {
          id: phrase
          width: scroller.width
          text: root.rescue ? root.rescue.text : ""
          color: Color.popups.text
          wrapMode: Text.Wrap
          textFormat: Text.PlainText
          font.family: Style.font.family
          font.pixelSize: Style.font.body
        }
      }

      RowLayout {
        Layout.alignment: Qt.AlignRight
        spacing: Style.space(8)

        Button {
          text: root.rescue ? root.rescue.close : ""
          bordered: true
          onClicked: {
            root.rescueCopied = false
            root.close()
            root.run(["dismiss"])
          }
        }

        Button {
          text: root.rescue ? root.rescue.copy : ""
          bordered: true
          visible: !root.rescueCopied
          onClicked: {
            root.rescueCopied = true
            root.run(["copy"])
          }
        }
      }
    }
  }

  // The Diktor panel: model, voice, glossary, journal. Click mode: it takes
  // input (text fields), a click outside closes it.
  PopupCard {
    id: panel
    anchorItem: button
    bar: root.bar
    owner: root
    triggerMode: "click"
    open: root.panelOpen
    contentWidth: fittedContentWidth(Style.space(460))
    contentHeight: cappedContentHeight(Style.space(640))

    Flickable {
      id: panelScroll
      anchors.fill: parent
      contentHeight: sections.implicitHeight
      clip: true
      boundsBehavior: Flickable.StopAtBounds
      // The panel is capped by the screen; the thin indicator appears only
      // when the content is taller than the visible area.
      ScrollBar.vertical: ScrollBar {
        id: panelScrollBar
        policy: ScrollBar.AsNeeded
        width: Style.space(5)
        padding: 0
        background: null
        // Above the rows: opaque controls would otherwise hide the handle.
        z: 1
        contentItem: Rectangle {
          implicitWidth: Style.space(3)
          radius: width / 2
          color: Color.popups.text
          opacity: panelScrollBar.pressed ? 0.7 : 0.4
        }
      }

      ColumnLayout {
        id: sections
        width: panelScroll.width
        spacing: Style.space(8)

        Text {
          Layout.fillWidth: true
          visible: root.panelError !== ""
          text: root.panelError
          color: Color.urgent
          wrapMode: Text.Wrap
          textFormat: Text.PlainText
          font.family: Style.font.family
          font.pixelSize: Style.font.bodySmall
        }

        // ---- Panel head: language, and LIVE while live runs (mock case 4)
        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)

          Text {
            Layout.fillWidth: true
            text: "diktor"
            color: Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.subtitle
            font.bold: true
          }
          Text {
            text: (root.language ? root.language.toUpperCase() : "DIKTOR") + (root.liveActive ? " · LIVE" : "")
            color: Color.popups.text
            opacity: 0.55
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
          }
        }

        PanelSeparator { Layout.fillWidth: true }

        // ---- Mode: dictation delivery and live (mock cases 1-4)
        PanelSectionHeader { text: "Режим" }

        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)
          opacity: root.liveActive ? 0.5 : 1

          ColumnLayout {
            Layout.fillWidth: true
            spacing: Style.space(1)

            Text {
              text: "Диктовка"
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }
            Text {
              Layout.fillWidth: true
              text: root.liveActive
                ? "недоступна — идёт live"
                : (root.dictationMode === "session" && !root.dictationTarget
                  ? "выберите сессию: без неё диктовка в сессию не стартует"
                  : root.dictationSub())
              color: Color.popups.text
              opacity: 0.6
              wrapMode: Text.Wrap
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
          }

          Repeater {
            model: [{ value: "window", label: "в окно" }, { value: "session", label: "в сессию" }]
            Button {
              required property var modelData
              text: modelData.label
              bordered: true
              selected: root.dictationMode === modelData.value
              enabled: !root.liveActive && !root.dictationRunning
              onClicked: root.chooseDictationMode(modelData.value)
            }
          }
        }

        Text {
          Layout.fillWidth: true
          visible: root.dictationHint !== ""
          text: root.dictationHint
          color: Color.urgent
          wrapMode: Text.Wrap
          textFormat: Text.PlainText
          font.family: Style.font.family
          font.pixelSize: Style.font.bodySmall
        }

        // The chosen dictation target, and the same session list as a picker.
        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)
          visible: (root.dictationMode === "session" || root.pickingDictationTarget) && !root.liveActive

          Text {
            Layout.fillWidth: true
            text: root.dictationTarget ? "→ " + root.dictationTarget.name : "→ сессия не выбрана"
            color: Color.popups.text
            elide: Text.ElideRight
            textFormat: Text.PlainText
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
          Text {
            text: root.dictationTarget ? root.targetStatus(root.dictationTarget.sessionId) : ""
            color: Color.popups.text
            opacity: 0.55
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
          Button {
            text: root.pickingDictationTarget ? "отмена" : "сменить"
            bordered: true
            onClicked: root.pickingDictationTarget = !root.pickingDictationTarget
          }
        }

        Repeater {
          model: root.pickingDictationTarget ? root.liveTargets : []
          delegate: targetRow
        }

        ColumnLayout {
          Layout.fillWidth: true
          visible: root.pickingDictationTarget && root.liveTargets.length === 0
          spacing: Style.space(2)

          Text {
            text: "Нет живых сессий Claude"
            color: Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.body
          }
          Text {
            Layout.fillWidth: true
            text: "открой Claude Code в нужной папке и нажми «Обновить»"
            color: Color.popups.text
            opacity: 0.6
            wrapMode: Text.Wrap
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
          Button {
            text: "Обновить список"
            bordered: true
            onClicked: root.refreshLive()
          }
        }

        PanelSeparator { Layout.fillWidth: true }

        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)
          opacity: root.dictationRunning ? 0.5 : 1

          ColumnLayout {
            Layout.fillWidth: true
            spacing: Style.space(1)

            Text {
              text: "Live"
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }
            Text {
              Layout.fillWidth: true
              text: root.dictationRunning ? "недоступно, пока идёт диктовка" : root.liveSub()
              color: Color.popups.text
              opacity: 0.6
              wrapMode: Text.Wrap
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
          }

          Repeater {
            model: [{ value: "off", label: "выкл" }, { value: "on", label: "вкл" }]
            Button {
              required property var modelData
              text: modelData.label
              bordered: true
              selected: (modelData.value === "on") === root.liveActive
              enabled: !root.dictationRunning && !root.liveBusy
              onClicked: {
                if (modelData.value === "on") {
                  if (!root.liveActive) root.liveHint = "выберите сессию в списке ниже"
                } else if (root.liveActive) {
                  root.stopLive()
                }
              }
            }
          }
        }

        Text {
          Layout.fillWidth: true
          visible: root.liveHint !== "" && !root.liveActive
          text: root.liveHint
          color: Color.popups.text
          opacity: 0.6
          wrapMode: Text.Wrap
          font.family: Style.font.family
          font.pixelSize: Style.font.bodySmall
        }

        // ---- Live running: two tracks, the bound target, stop (mock case 4)
        ColumnLayout {
          Layout.fillWidth: true
          visible: root.liveActive
          spacing: Style.space(4)

          Repeater {
            model: root.liveTracks
            ColumnLayout {
              required property var modelData
              Layout.fillWidth: true
              spacing: Style.space(1)

              RowLayout {
                Layout.fillWidth: true
                spacing: Style.space(6)

                Text {
                  text: root.trackLabel(modelData)
                    + (modelData.channel === "mic" && root.liveMic !== "" ? " · " + root.liveMic : "")
                  color: Color.popups.text
                  textFormat: Text.PlainText
                  font.family: Style.font.family
                  font.pixelSize: Style.font.body
                }
                Item { Layout.fillWidth: true }
                Text {
                  text: root.trackHealth(modelData)
                    + (modelData.dropped > 0 ? " · пропущено " + modelData.dropped : "")
                  color: modelData.health === "failed" ? Color.urgent : Color.popups.text
                  opacity: modelData.health === "failed" ? 1 : 0.55
                  font.family: Style.font.family
                  font.pixelSize: Style.font.bodySmall
                }
              }

              Text {
                Layout.fillWidth: true
                text: root.trackTail(modelData) || "…"
                color: Color.popups.text
                opacity: 0.55
                elide: Text.ElideLeft
                textFormat: Text.PlainText
                font.family: Style.font.family
                font.pixelSize: Style.font.bodySmall
              }
            }
          }

          Text {
            Layout.fillWidth: true
            visible: root.liveError !== ""
            text: "⚠ " + root.liveError
            color: Color.urgent
            wrapMode: Text.Wrap
            textFormat: Text.PlainText
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }

          Text {
            Layout.fillWidth: true
            text: "наушники: с колонками дорожки слышат друг друга"
            color: Color.popups.text
            opacity: 0.7
            wrapMode: Text.Wrap
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }

          RowLayout {
            Layout.fillWidth: true
            spacing: Style.space(6)

            Text {
              Layout.fillWidth: true
              text: root.liveTarget ? "→ " + root.liveTarget.name : "→ сессия"
              color: Color.popups.text
              elide: Text.ElideRight
              textFormat: Text.PlainText
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
            Text {
              text: root.liveTarget ? root.targetStatus(root.liveTarget.sessionId) : ""
              color: Color.popups.text
              opacity: 0.55
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
          }

          // The mock's footer: stop takes the width, the ghost ellipsis sits
          // beside it and opens the secondary menu under itself.
          RowLayout {
            Layout.fillWidth: true
            spacing: Style.space(6)

            Button {
              Layout.fillWidth: true
              text: root.liveBusy ? "Останавливаю…" : "Остановить live"
              bordered: true
              enabled: !root.liveBusy
              onClicked: root.stopLive()
            }

            Button {
              id: liveMoreButton
              text: "…"
              bordered: true
              tooltipText: "Ещё"
              onClicked: liveMenu.opened ? liveMenu.close() : liveMenu.open()

              Popup {
                id: liveMenu
                x: liveMoreButton.width - width
                y: liveMoreButton.height + Style.space(2)
                width: Style.space(230)
                padding: Style.space(4)
                focus: true
                closePolicy: Popup.CloseOnEscape | Popup.CloseOnPressOutside

                background: Rectangle {
                  color: Color.popups.background
                  radius: Style.cornerRadius
                  border.color: Color.popups.border
                  border.width: Style.normalBorderWidth
                }

                contentItem: ColumnLayout {
                  spacing: Style.space(1)

                  Button {
                    Layout.fillWidth: true
                    leftAlign: true
                    bordered: false
                    text: root.liveCopied ? "✓ Скопировано" : "Копировать транскрипт"
                    opacity: root.liveCopyBlocked ? 0.4 : 1
                    tooltipText: root.copyBlockedReason()
                    onClicked: {
                      if (root.liveCopyBlocked) return
                      root.copyLive()
                      liveMenu.close()
                    }
                  }

                  Button {
                    Layout.fillWidth: true
                    leftAlign: true
                    bordered: false
                    text: "Открыть журнал"
                    opacity: root.liveJournal === "" ? 0.4 : 1
                    tooltipText: root.liveJournal === "" ? "журнал ещё не создан" : ""
                    onClicked: {
                      if (root.liveJournal === "") return
                      root.openJournal()
                      liveMenu.close()
                    }
                  }
                }
              }
            }
          }
        }

        // ---- Live off: the session list, or the empty state (mock cases 1, 5)
        ColumnLayout {
          Layout.fillWidth: true
          visible: !root.liveActive && !root.pickingDictationTarget
          spacing: Style.space(2)

          Repeater {
            model: root.liveTargets
            delegate: targetRow
          }

          ColumnLayout {
            Layout.fillWidth: true
            visible: root.liveTargets.length === 0
            spacing: Style.space(2)

            Text {
              text: "Нет живых сессий Claude"
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }
            Text {
              Layout.fillWidth: true
              text: "открой Claude Code в нужной папке и нажми «Обновить»"
              color: Color.popups.text
              opacity: 0.6
              wrapMode: Text.Wrap
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
            Button {
              text: "Обновить список"
              bordered: true
              onClicked: root.refreshLive()
            }
          }
        }

        // ---- Delivery failure: the journal keeps the text (mock case 6)
        ColumnLayout {
          Layout.fillWidth: true
          visible: root.deliveryError() !== ""
          spacing: Style.space(2)

          RowLayout {
            Layout.fillWidth: true
            spacing: Style.space(6)

            Text {
              Layout.fillWidth: true
              text: "⚠ Не отправлено. Текст сохранён в журнале."
              color: Color.urgent
              wrapMode: Text.Wrap
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
            Button {
              text: root.liveCopied ? "✓ Скопировано" : "Скопировать"
              bordered: true
              // The live tail, not the dictation journal: this row reports a
              // live delivery failure.
              onClicked: root.copyLive()
            }
            // The mock's ghost button: bordered, muted, its own width.
            Button {
              text: "Повторить"
              bordered: true
              foreground: Color.muted
              enabled: !root.liveBusy
              onClicked: root.retryLive()
            }
          }
          Text {
            Layout.fillWidth: true
            text: root.deliveryError()
            color: Color.urgent
            opacity: 0.7
            wrapMode: Text.Wrap
            textFormat: Text.PlainText
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
          }
        }

        // ---- Live sources: chosen before start; the line says why they are
        // gone once live runs (mock case 4 shows no source controls then).
        Text {
          Layout.fillWidth: true
          visible: root.liveActive
          text: "источники меняются только до старта live"
          color: Color.popups.text
          opacity: 0.7
          wrapMode: Text.Wrap
          font.family: Style.font.family
          font.pixelSize: Style.font.bodySmall
        }

        ColumnLayout {
          Layout.fillWidth: true
          visible: !root.liveActive
          spacing: Style.space(8)

          PanelSeparator { Layout.fillWidth: true }
          PanelSectionHeader { text: "Источники live" }

          Dropdown {
            Layout.fillWidth: true
            label: "Микрофон"
            options: root.micOptions()
            value: root.liveMic
            onChanged: function(value) { root.liveMic = value }
          }

          Dropdown {
            Layout.fillWidth: true
            label: "Системный звук"
            options: root.sinkOptions()
            value: root.liveSink
            onChanged: function(value) { root.liveSink = value }
          }

          Text {
            Layout.fillWidth: true
            visible: root.liveSinks.length === 0
            text: "нет доступных выходов PipeWire (pw-dump)"
            color: Color.popups.text
            opacity: 0.6
            wrapMode: Text.Wrap
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
        }

        // ---- Hotkeys: display only, the file belongs to Hyprland (mock case 8)
        PanelSeparator { Layout.fillWidth: true }
        PanelSectionHeader { text: "Клавиши" }

        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)

          ColumnLayout {
            Layout.fillWidth: true
            spacing: Style.space(1)

            Text {
              text: "Диктовка"
              color: Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }
            Text {
              text: "нажал — говорю, нажал — стоп"
              color: Color.popups.text
              opacity: 0.6
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
          }

          Text {
            text: root.hotkeyBinding !== "" ? root.hotkeyBinding : "не найдено"
            color: Color.popups.text
            textFormat: Text.PlainText
            font.family: Style.font.family
            font.pixelSize: Style.font.bodySmall
          }
        }

        Text {
          Layout.fillWidth: true
          visible: root.hotkeyFile !== ""
          text: "Источник: " + root.hotkeyFile
          color: Color.popups.text
          opacity: 0.45
          elide: Text.ElideMiddle
          textFormat: Text.PlainText
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
        }

        Text {
          Layout.fillWidth: true
          text: "Живёт в Hyprland; диктор только показывает значение."
          color: Color.popups.text
          opacity: 0.5
          wrapMode: Text.Wrap
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
        }

        PanelSeparator { Layout.fillWidth: true }

        // ---- Recognition
        PanelSectionHeader { text: "Распознавание" }

        Dropdown {
          Layout.fillWidth: true
          label: "Модель"
          options: root.models.filter(function(m) { return m.installed }).map(function(m) {
            return { value: m.file, label: m.name + (m.quant ? " " + m.quant : "") }
          })
          value: {
            var current = root.models.filter(function(m) { return m.current })
            return current.length ? current[0].file : ""
          }
          onChanged: function(value) { root.call(["model", "use", value, "--json"], true) }
        }

        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)
          Text {
            text: "Язык"
            color: Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.body
          }
          Item { Layout.fillWidth: true }
          Repeater {
            model: ["auto", "ru", "en"]
            Button {
              required property string modelData
              text: modelData
              bordered: true
              selected: root.language === modelData
              onClicked: root.call(["lang", modelData], false)
            }
          }
        }

        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)
          Dropdown {
            id: catalogPick
            Layout.fillWidth: true
            label: "Скачать"
            options: root.models.filter(function(m) { return !m.installed && m.catalog }).map(function(m) {
              return { value: m.file, label: m.name + " " + m.quant + " · " + Math.round(m.size_bytes / 1e6) + " МБ" }
            })
            onChanged: function(value) { root.downloadFile = value }
          }
          Button {
            text: downloadProc.running ? root.downloadText || "…" : "Скачать"
            bordered: true
            enabled: !downloadProc.running && root.downloadFile !== ""
            onClicked: {
              root.downloadText = ""
              downloadProc.command = [root.diktor, "model", "download", root.downloadFile, "--json"]
              downloadProc.running = true
            }
          }
        }

        PanelSeparator { Layout.fillWidth: true }

        // ---- Voice (diktor say)
        PanelSectionHeader { text: "Голос" }

        Dropdown {
          Layout.fillWidth: true
          label: "Голос"
          options: root.voices.map(function(v) { return { value: v.id, label: v.id + " · " + v.language } })
          value: root.ttsVoice
          onChanged: function(value) {
            root.ttsVoice = value
            root.call(["tts", "set", "--voice", value, "--json"], false)
          }
        }

        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)
          Text {
            text: "Скорость " + root.ttsSpeed.toFixed(2)
            color: Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.body
          }
          PanelSlider {
            Layout.fillWidth: true
            bar: root.bar
            minimum: 0.5
            maximum: 1.5
            step: 0.05
            value: root.ttsSpeed
            onReleased: function(value) {
              root.ttsSpeed = value
              root.call(["tts", "set", "--speed", value.toFixed(2), "--json"], false)
            }
          }
          Button {
            text: "Прослушать"
            bordered: true
            onClicked: root.call(["say", "--preview", "--voice", root.ttsVoice], false)
          }
        }

        PanelSeparator { Layout.fillWidth: true }

        // ---- Glossary
        PanelSectionHeader { text: "Словарь" }

        RowLayout {
          Layout.fillWidth: true
          spacing: Style.space(6)
          TextField { id: spokenField; Layout.fillWidth: true; placeholderText: "как слышит" }
          TextField { id: writtenField; Layout.fillWidth: true; placeholderText: "как писать" }
          Button {
            id: stemToggle
            property bool checked: false
            text: "падежи"
            bordered: true
            selected: checked
            tooltipText: "имя: берёт падежи и приклеенный предлог (с хабом → с xhub'ом)"
            onClicked: checked = !checked
          }
          Button {
            text: "Добавить"
            bordered: true
            enabled: spokenField.text.trim() !== "" && writtenField.text.trim() !== ""
            onClicked: {
              var args = ["glossary", "add", spokenField.text.trim(), writtenField.text.trim(), "--json"]
              if (stemToggle.checked) args.push("--stem")
              root.call(args, true)
              spokenField.text = ""
              writtenField.text = ""
            }
          }
        }

        Repeater {
          model: root.misses
          RowLayout {
            required property var modelData
            Layout.fillWidth: true
            Text {
              Layout.fillWidth: true
              text: "не в словаре: " + modelData.token + " ×" + modelData.count
              color: Color.popups.text
              opacity: 0.7
              elide: Text.ElideRight
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
            Button {
              text: "в поле"
              onClicked: spokenField.text = modelData.token.toLowerCase()
            }
          }
        }

        Repeater {
          model: root.glossary
          RowLayout {
            required property var modelData
            Layout.fillWidth: true
            spacing: Style.space(6)
            Text {
              Layout.fillWidth: true
              text: (modelData.kind === "stem" ? "~" : "") + modelData.from + " → " + modelData.to
                + (modelData.enabled ? "" : "  (ждёт)") + (modelData.source === "claude" ? "  · claude" : "")
              color: Color.popups.text
              elide: Text.ElideRight
              textFormat: Text.PlainText
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }
            Button {
              visible: !modelData.enabled
              text: "Принять"
              bordered: true
              onClicked: root.call(["glossary", "approve", modelData.from, "--json"], true)
            }
            Button {
              text: "Убрать"
              onClicked: {
                var args = ["glossary", "remove", modelData.from, "--json"]
                args.push(modelData.kind === "stem" ? "--stem" : "--word")
                root.call(args, true)
              }
            }
          }
        }

        PanelSeparator { Layout.fillWidth: true }

        // ---- Journal
        PanelSectionHeader { text: "Журнал" }

        TextField {
          id: searchField
          Layout.fillWidth: true
          placeholderText: "поиск по фразам"
          onTextChanged: searchDelay.restart()
        }
        Timer {
          id: searchDelay
          interval: 300
          onTriggered: if (root.panelOpen) root.loadPhrases()
        }

        Repeater {
          model: root.phrases
          ColumnLayout {
            required property var modelData
            Layout.fillWidth: true
            spacing: Style.space(2)
            Text {
              Layout.fillWidth: true
              text: (modelData.corrected || modelData.text)
              color: modelData.status === "delivered" ? Color.popups.text : Color.urgent
              wrapMode: Text.Wrap
              textFormat: Text.PlainText
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }
            Text {
              Layout.fillWidth: true
              visible: modelData.raw !== modelData.text
              text: "распознано: " + modelData.raw
              color: Color.popups.text
              opacity: 0.6
              wrapMode: Text.Wrap
              textFormat: Text.PlainText
              font.family: Style.font.family
              font.pixelSize: Style.font.bodySmall
            }
            RowLayout {
              Layout.fillWidth: true
              spacing: Style.space(6)
              TextField {
                id: correctionField
                Layout.fillWidth: true
                visible: root.editingPhrase === modelData.id
                text: modelData.corrected || modelData.text
              }
              Item { Layout.fillWidth: true; visible: root.editingPhrase !== modelData.id }
              Button {
                text: "Копировать"
                onClicked: root.call(["copy", "--id", modelData.id], false)
              }
              Button {
                text: root.editingPhrase === modelData.id ? "Сохранить" : "Исправить"
                onClicked: {
                  if (root.editingPhrase === modelData.id) {
                    root.call(["phrases", "correct", modelData.id, correctionField.text, "--json"], true)
                    root.editingPhrase = -1
                  } else {
                    root.editingPhrase = modelData.id
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}
