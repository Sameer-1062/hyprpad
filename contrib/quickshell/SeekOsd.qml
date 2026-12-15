// Minimal fluid bottom-edge media seek ribbon for hyprpad.
//
// Primary transport: Unix socket $XDG_RUNTIME_DIR/hyprpad-seek-osd.sock (0.02ms, strictly ordered)
// Manual CLI test:   qs -p ~/shell/shell.qml ipc call seek update 135 630 12 0.5

import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Hyprland
import Quickshell.Wayland

Scope {
    id: root

    property bool shown: false
    property bool scrubbing: false
    property real posSec: -1
    property real totalSec: 0
    property int netDelta: 0
    property string targetScreen: ""

    property real lastSessionId: -1
    property real lastSeq: -1

    readonly property bool hasPos: posSec >= 0
    readonly property string monoFont: Qt.fontFamilies().indexOf("JetBrains Mono") >= 0
        ? "JetBrains Mono"
        : "monospace"

    readonly property real targetRatio: (hasPos && totalSec > 1)
        ? Math.max(0.0, Math.min(1.0, posSec / totalSec))
        : 0.5

    // Signal fired whenever a new session starts or valid totalSec arrives for the first time
    signal snapRequested()

    // Catppuccin Mocha palette
    readonly property color cGlassPill: "#cc0e101a"
    readonly property color cEndPill: "#b80b0d14"
    readonly property color cBorder: "#2f3450"
    readonly property color cText: "#cdd6f4"
    readonly property color cPeakText: "#eef2ff"
    readonly property color cSubtext: "#a6adc8"
    readonly property color cBlue: "#89b4fa"
    readonly property color cMauve: "#cba6f7"

    function formatTime(secs) {
        const s = Math.max(0, Math.round(secs))
        const h = Math.floor(s / 3600)
        const m = Math.floor((s % 3600) / 60)
        const r = s % 60
        const pad = n => (n < 10 ? "0" + n : "" + n)
        return h > 0 ? `${h}:${pad(m)}:${pad(r)}` : `${pad(m)}:${pad(r)}`
    }

    function applyUpdate(pos, total, delta, isScrubbing, isNewSession) {
        const safePos = (Number.isFinite(pos) && pos >= 0) ? Math.min(864000, pos) : -1
        const safeTotal = Number.isFinite(total) ? Math.max(0, Math.min(864000, total)) : 0
        const safeDelta = Number.isFinite(delta)
            ? Math.max(-86400, Math.min(86400, Math.round(delta)))
            : 0
        const hadDuration = root.hasPos && root.totalSec > 1
        const hasDurationNow = safePos >= 0 && safeTotal > 1

        root.posSec = safePos
        root.totalSec = safeTotal
        root.netDelta = safeDelta

        if (!root.shown) {
            root.targetScreen = Hyprland.focusedMonitor ? Hyprland.focusedMonitor.name : ""
        }
        if (isNewSession || (!hadDuration && hasDurationNow)) {
            root.snapRequested()
        }

        root.scrubbing = isScrubbing
        root.shown = true
        if (isScrubbing) {
            settleTimer.restart()
        }
        // Fallback timeout slightly longer than hyprpad's explicit H hide packet
        hideTimer.restart()
    }

    function applyHide() {
        settleTimer.stop()
        hideTimer.stop()
        root.scrubbing = false
        root.shown = false
    }

    function handleSocketLine(rawLine) {
        if (!rawLine || rawLine.length > 256) return
        const line = rawLine.trim()
        if (line.length === 0) return
        const parts = line.split(/\s+/)
        const kind = parts[0]

        if (kind === "U" && parts.length >= 7) {
            const seq = Number(parts[1])
            const sid = Number(parts[2])
            if (!Number.isFinite(seq) || !Number.isFinite(sid)) return

            const isNewSession = sid !== root.lastSessionId
            if (!isNewSession && seq <= root.lastSeq) return

            root.lastSessionId = sid
            root.lastSeq = seq

            const pos = Number(parts[3])
            const total = Number(parts[4])
            const delta = Number(parts[5])
            const isScrubbing = parts[6] !== "0"
            applyUpdate(pos, total, delta, isScrubbing, isNewSession || !root.shown)
        } else if (kind === "H" && parts.length >= 3) {
            const seq = Number(parts[1])
            const sid = Number(parts[2])
            if (!Number.isFinite(seq) || !Number.isFinite(sid)) return
            if (sid !== root.lastSessionId) return
            if (seq <= root.lastSeq) return
            root.lastSeq = seq
            applyHide()
        }
    }

    // Relaxes the pinched crest height slightly after finger pauses
    Timer {
        id: settleTimer
        interval: 260
        onTriggered: root.scrubbing = false
    }

    // Safety fallback timer in case daemon stops mid-session
    Timer {
        id: hideTimer
        interval: 1400
        onTriggered: root.applyHide()
    }

    // Primary zero-overhead, strictly ordered Unix domain socket server (only inside private XDG_RUNTIME_DIR)
    readonly property string runtimeDir: Quickshell.env("XDG_RUNTIME_DIR") || ""
    SocketServer {
        active: root.runtimeDir.length > 0
        path: root.runtimeDir + "/hyprpad-seek-osd.sock"
        handler: Socket {
            parser: SplitParser {
                onRead: line => root.handleSocketLine(line)
            }
        }
    }

    // Secondary CLI IPC handler for quick manual testing
    IpcHandler {
        target: "seek"
        function update(pos: real, total: real, delta: int, fingerX: real): void {
            root.applyUpdate(pos, total, delta, true, !root.shown)
        }
        function hide(): void {
            root.applyHide()
        }
    }

    Variants {
        model: Quickshell.screens

        PanelWindow {
            id: win
            required property var modelData
            screen: modelData

            readonly property bool isTarget: root.targetScreen !== ""
                ? modelData.name === root.targetScreen
                : modelData === Quickshell.screens[0]
            readonly property bool active: root.shown && isTarget

            readonly property real reveal: container.reveal
            readonly property real lift: container.lift
            property real smoothRatio: 0.5
            property real trailRatio: 0.5
            property real scrubBoost: root.scrubbing ? 1.0 : 0.0

            readonly property real clampedSmooth: Math.max(0.0, Math.min(1.0, smoothRatio))
            readonly property real clampedTrail: Math.max(0.0, Math.min(1.0, trailRatio))
            readonly property real cxPx: Math.max(10, Math.min(Math.max(10, width - 10), width * clampedSmooth))
            readonly property real txPx: Math.max(10, Math.min(Math.max(10, width - 10), width * clampedTrail))
            readonly property real velNorm: Math.max(-1.0, Math.min(1.0, (cxPx - txPx) / 48.0))
            readonly property real currentBaseH: 3.5 * Math.min(1.0, reveal * 1.35)
            readonly property real effectiveAmp: Math.max(
                0.0,
                lift * (13.5 + 9.5 * scrubBoost + Math.min(6.5, Math.abs(velNorm) * 6.5))
            )

            // Pixel-space convergence check (never stalls on long 2-3 hour videos!)
            readonly property bool ratioNeedsLerp:
                Math.abs(root.targetRatio - smoothRatio) * Math.max(1, width) > 0.15
                || Math.abs(root.targetRatio - trailRatio) * Math.max(1, width) > 0.25

            Behavior on scrubBoost {
                enabled: win.visible
                NumberAnimation { duration: 260; easing.type: Easing.OutCubic }
            }

            Connections {
                target: root
                function onSnapRequested() {
                    win.smoothRatio = root.targetRatio
                    win.trailRatio = root.targetRatio
                    if (win.visible) waveCanvas.requestPaint()
                }
                function onTotalSecChanged() {
                    if (win.visible) waveCanvas.requestPaint()
                }
            }

            // Smooth 60fps exponential smoothing via Timer (immune to Wayland layer-shell
            // FrameAnimation throttling; sleeps at 0% CPU once settled or hidden)
            Timer {
                interval: 16
                repeat: true
                running: win.visible && win.ratioNeedsLerp
                onTriggered: {
                    const dt = 0.016
                    const kSmooth = 1.0 - Math.exp(-24.0 * dt)
                    const kTrail = 1.0 - Math.exp(-9.5 * dt)
                    win.smoothRatio += (root.targetRatio - win.smoothRatio) * kSmooth
                    win.trailRatio += (root.targetRatio - win.trailRatio) * kTrail

                    if (!win.ratioNeedsLerp) {
                        win.smoothRatio = root.targetRatio
                        win.trailRatio = root.targetRatio
                    }
                    waveCanvas.requestPaint()
                }
            }

            onRevealChanged: if (visible) waveCanvas.requestPaint()
            onLiftChanged: if (visible) waveCanvas.requestPaint()
            onScrubBoostChanged: if (visible) waveCanvas.requestPaint()
            onWidthChanged: if (visible) waveCanvas.requestPaint()
            onVisibleChanged: {
                if (visible) {
                    win.smoothRatio = root.targetRatio
                    win.trailRatio = root.targetRatio
                    waveCanvas.requestPaint()
                }
            }

            visible: active || reveal > 0.01
            color: "transparent"
            exclusionMode: ExclusionMode.Ignore

            WlrLayershell.namespace: "qs-seek-osd"
            WlrLayershell.layer: WlrLayer.Overlay
            WlrLayershell.keyboardFocus: WlrKeyboardFocus.None

            // Completely click-through
            mask: Region {}

            anchors {
                left: true
                right: true
                bottom: true
            }

            implicitHeight: 78

            Item {
                id: container
                anchors.fill: parent

                property real reveal: 0.0
                property real lift: 0.0

                states: [
                    State {
                        name: "shown"
                        when: win.active
                        PropertyChanges {
                            container.reveal: 1.0
                            container.lift: 1.0
                        }
                    },
                    State {
                        name: "hidden"
                        when: !win.active
                        PropertyChanges {
                            container.reveal: 0.0
                            container.lift: 0.0
                        }
                    }
                ]

                transitions: [
                    Transition {
                        to: "shown"
                        NumberAnimation {
                            property: "reveal"
                            duration: 180
                            easing.type: Easing.OutCubic
                        }
                        NumberAnimation {
                            property: "lift"
                            duration: 250
                            easing.type: Easing.OutBack
                            easing.overshoot: 1.3
                        }
                    },
                    Transition {
                        to: "hidden"
                        NumberAnimation {
                            property: "reveal"
                            duration: 260
                            easing.type: Easing.InOutCubic
                        }
                        NumberAnimation {
                            property: "lift"
                            duration: 210
                            easing.type: Easing.InOutCubic
                        }
                    }
                ]

                // Fluid liquid bottom ribbon + velocity-reactive pinched crest
                Canvas {
                    id: waveCanvas
                    anchors.fill: parent
                    antialiasing: true

                    onPaint: {
                        const ctx = getContext("2d")
                        const w = width
                        const h = height
                        if (w <= 0 || h <= 0) return

                        ctx.clearRect(0, 0, w, h)

                        const rev = Math.max(0.0, Math.min(1.0, win.reveal))
                        if (rev <= 0.002) return

                        const baseH = win.currentBaseH
                        const baseY = h - baseH
                        const cx = win.cxPx
                        const amp = Math.max(0.0, win.effectiveAmp)
                        const vel = win.velNorm
                        const sigma = 46.0 + Math.abs(vel) * 6.0
                        const invTwoSigma2 = 1.0 / (2.0 * sigma * sigma)
                        const invTwoCore2 = 1.0 / (2.0 * (sigma * 0.56) * (sigma * 0.56))
                        const tiltPx = vel * 16.0

                        function pinchAt(x) {
                            if (amp <= 0.01) return 0.0
                            const d = x - cx
                            const gRough = Math.exp(-(d * d) * invTwoSigma2)
                            const dWake = d + tiltPx * (1.0 - gRough)
                            const d2 = dWake * dWake
                            return amp * (0.76 * Math.exp(-d2 * invTwoSigma2) + 0.24 * Math.exp(-d2 * invTwoCore2))
                        }

                        // Pre-sample curve points ONCE per frame (~5-6x faster than recomputing per pass)
                        const span = 260
                        const curveL = Math.max(0, cx - span)
                        const curveR = Math.min(w, cx + span)
                        const step = 3
                        const ptsX = []
                        const ptsY = []
                        for (let x = curveL; x < curveR; x += step) {
                            ptsX.push(x)
                            ptsY.push(baseY - pinchAt(x))
                        }
                        ptsX.push(curveR)
                        ptsY.push(baseY - pinchAt(curveR))
                        const nPts = ptsX.length

                        function traceWaveFill() {
                            ctx.beginPath()
                            ctx.moveTo(0, h)
                            if (curveL > 0) {
                                ctx.lineTo(0, baseY)
                                ctx.lineTo(curveL, baseY)
                            } else {
                                ctx.lineTo(ptsX[0], ptsY[0])
                            }
                            for (let i = 0; i < nPts; i++) {
                                ctx.lineTo(ptsX[i], ptsY[i])
                            }
                            if (curveR < w) {
                                ctx.lineTo(w, baseY)
                            }
                            ctx.lineTo(w, h)
                            ctx.closePath()
                        }

                        function traceTopContour(x0, x1) {
                            ctx.beginPath()
                            let started = false
                            if (x0 < curveL) {
                                ctx.moveTo(x0, baseY)
                                started = true
                                if (x1 <= curveL) {
                                    ctx.lineTo(x1, baseY)
                                    return
                                }
                                ctx.lineTo(curveL, baseY)
                            }
                            for (let i = 0; i < nPts; i++) {
                                const px = ptsX[i]
                                if (px < x0) continue
                                if (px > x1) break
                                if (!started) {
                                    ctx.moveTo(px, ptsY[i])
                                    started = true
                                } else {
                                    ctx.lineTo(px, ptsY[i])
                                }
                            }
                            if (x1 > curveR) {
                                if (!started) {
                                    ctx.moveTo(Math.max(x0, curveR), baseY)
                                }
                                ctx.lineTo(x1, baseY)
                            }
                        }

                        // 1. Soft ambient floor bloom beneath the pinched crest
                        if (amp > 0.4) {
                            const glowR = 88
                            const glow = ctx.createRadialGradient(cx, baseY - amp * 0.35, 2, cx, baseY + 2, glowR)
                            glow.addColorStop(0.0, `rgba(137, 180, 250, ${(0.28 * rev).toFixed(3)})`)
                            glow.addColorStop(0.45, `rgba(203, 166, 247, ${(0.12 * rev).toFixed(3)})`)
                            glow.addColorStop(1.0, "rgba(137, 180, 250, 0.0)")
                            ctx.fillStyle = glow
                            ctx.fillRect(Math.max(0, cx - glowR), 0, glowR * 2, h)
                        }

                        // 2. Full-width Obsidian smoked-glass base ribbon
                        traceWaveFill()
                        const glassGrad = ctx.createLinearGradient(0, Math.max(0, baseY - amp), 0, h)
                        glassGrad.addColorStop(0.0, `rgba(30, 32, 48, ${(0.82 * rev).toFixed(3)})`)
                        glassGrad.addColorStop(1.0, `rgba(11, 13, 20, ${(0.94 * rev).toFixed(3)})`)
                        ctx.fillStyle = glassGrad
                        ctx.fill()

                        // 3. Clipped active liquid fill
                        ctx.save()
                        traceWaveFill()
                        ctx.clip()

                        if (root.hasPos && root.totalSec > 1) {
                            // Sapphire -> Blue -> Lavender -> Mauve progress ribbon up to cx
                            const fillW = Math.max(cx, 1)
                            const prog = ctx.createLinearGradient(0, 0, fillW, 0)
                            prog.addColorStop(0.0, `rgba(116, 199, 236, ${(0.76 * rev).toFixed(3)})`)
                            prog.addColorStop(0.58, `rgba(137, 180, 250, ${(0.90 * rev).toFixed(3)})`)
                            prog.addColorStop(0.90, `rgba(180, 190, 254, ${(0.95 * rev).toFixed(3)})`)
                            prog.addColorStop(1.0, `rgba(203, 166, 247, ${(0.98 * rev).toFixed(3)})`)
                            ctx.fillStyle = prog
                            ctx.fillRect(0, 0, cx, h)

                            // Vertical liquid depth sheen
                            const sheen = ctx.createLinearGradient(0, Math.max(0, baseY - amp), 0, h)
                            sheen.addColorStop(0.0, `rgba(255, 255, 255, ${(0.20 * rev).toFixed(3)})`)
                            sheen.addColorStop(0.45, "rgba(255, 255, 255, 0.0)")
                            sheen.addColorStop(1.0, `rgba(9, 11, 18, ${(0.26 * rev).toFixed(3)})`)
                            ctx.fillStyle = sheen
                            ctx.fillRect(0, 0, cx, h)

                            // Luminous meniscus feather across the playhead seam
                            const menL = Math.max(0, cx - 10)
                            const menR = Math.min(w, cx + 6)
                            const meniscus = ctx.createLinearGradient(menL, 0, menR, 0)
                            meniscus.addColorStop(0.0, "rgba(203, 166, 247, 0.0)")
                            meniscus.addColorStop(0.62, `rgba(245, 224, 220, ${(0.45 * rev).toFixed(3)})`)
                            meniscus.addColorStop(1.0, "rgba(203, 166, 247, 0.0)")
                            ctx.fillStyle = meniscus
                            ctx.fillRect(menL, 0, menR - menL, h)
                        } else {
                            // Unknown duration / stream: bioluminescent pool centered at crest
                            const auraSpan = 190
                            const aura = ctx.createLinearGradient(cx - auraSpan, 0, cx + auraSpan, 0)
                            aura.addColorStop(0.0, "rgba(116, 199, 236, 0.0)")
                            aura.addColorStop(0.28, `rgba(116, 199, 236, ${(0.42 * rev).toFixed(3)})`)
                            aura.addColorStop(0.50, `rgba(203, 166, 247, ${(0.96 * rev).toFixed(3)})`)
                            aura.addColorStop(0.72, `rgba(137, 180, 250, ${(0.42 * rev).toFixed(3)})`)
                            aura.addColorStop(1.0, "rgba(116, 199, 236, 0.0)")
                            ctx.fillStyle = aura
                            const fillL = Math.max(0, cx - auraSpan)
                            const fillR = Math.min(w, cx + auraSpan)
                            ctx.fillRect(fillL, 0, Math.max(0, fillR - fillL), h)
                        }

                        // Subtle hydrodynamic wake refraction streak while moving
                        if (Math.abs(vel) > 0.04 && amp > 2.0) {
                            const tx = win.txPx
                            const wL = Math.max(0, Math.min(tx, cx) - 36)
                            const wR = Math.min(w, Math.max(tx, cx) + 24)
                            if (wR > wL + 2) {
                                const wake = ctx.createLinearGradient(wL, 0, wR, 0)
                                const wakeA = Math.min(0.30, Math.abs(vel) * 0.30) * rev
                                wake.addColorStop(0.0, "rgba(255, 255, 255, 0.0)")
                                wake.addColorStop(vel >= 0 ? 0.65 : 0.35, `rgba(238, 242, 255, ${wakeA.toFixed(3)})`)
                                wake.addColorStop(1.0, "rgba(255, 255, 255, 0.0)")
                                ctx.fillStyle = wake
                                ctx.fillRect(wL, 0, wR - wL, h)
                            }
                        }

                        ctx.restore()

                        // 4. Soft specular bloom along the crest shoulder
                        if (amp > 1.0) {
                            const bloomSpan = 135
                            traceTopContour(Math.max(0, cx - bloomSpan), Math.min(w, cx + bloomSpan))
                            const bloomRim = ctx.createLinearGradient(cx - bloomSpan, 0, cx + bloomSpan, 0)
                            bloomRim.addColorStop(0.0, "rgba(137, 180, 250, 0.0)")
                            bloomRim.addColorStop(0.5, `rgba(203, 166, 247, ${(0.36 * rev).toFixed(3)})`)
                            bloomRim.addColorStop(1.0, "rgba(137, 180, 250, 0.0)")
                            ctx.strokeStyle = bloomRim
                            ctx.lineWidth = 3.2
                            ctx.stroke()
                        }

                        // 5. Crisp specular liquid rim along the entire top contour
                        traceTopContour(0, w)
                        const rim = ctx.createLinearGradient(cx - 150, 0, cx + 150, 0)
                        rim.addColorStop(0.0, `rgba(205, 214, 244, ${(0.20 * rev).toFixed(3)})`)
                        rim.addColorStop(0.35, `rgba(137, 180, 250, ${(0.55 * rev).toFixed(3)})`)
                        rim.addColorStop(0.50, `rgba(255, 255, 255, ${(0.92 * rev).toFixed(3)})`)
                        rim.addColorStop(0.65, `rgba(203, 166, 247, ${(0.55 * rev).toFixed(3)})`)
                        rim.addColorStop(1.0, `rgba(205, 214, 244, ${(0.20 * rev).toFixed(3)})`)
                        ctx.strokeStyle = rim
                        ctx.lineWidth = 1.4
                        ctx.stroke()

                        // 6. Luminous crest pearl that emerges and dissolves into the rim
                        if (amp > 0.8) {
                            const dotScale = Math.min(1.0, amp / 8.0) * rev
                            const peakY = baseY - amp + 0.4
                            const haloR = 11.0 * Math.min(1.0, amp / 6.0)
                            const dotGlow = ctx.createRadialGradient(cx, peakY, 0.4, cx, peakY, Math.max(1.0, haloR))
                            dotGlow.addColorStop(0.0, `rgba(255, 255, 255, ${(0.92 * dotScale).toFixed(3)})`)
                            dotGlow.addColorStop(0.38, `rgba(203, 166, 247, ${(0.52 * dotScale).toFixed(3)})`)
                            dotGlow.addColorStop(1.0, "rgba(203, 166, 247, 0.0)")
                            ctx.fillStyle = dotGlow
                            ctx.beginPath()
                            ctx.arc(cx, peakY, haloR, 0, Math.PI * 2)
                            ctx.fill()

                            ctx.fillStyle = `rgba(255, 255, 255, ${dotScale.toFixed(3)})`
                            ctx.beginPath()
                            ctx.arc(cx, peakY, 2.4 * Math.min(1.0, amp / 7.0), 0, Math.PI * 2)
                            ctx.fill()
                        }
                    }
                }

                // Total duration at bottom-left, just above the thin strip
                Rectangle {
                    id: endTimeBadge
                    visible: root.totalSec > 1
                    opacity: Math.max(0.0, Math.min(1.0, (win.reveal - 0.1) / 0.9))
                    anchors.left: parent.left
                    anchors.leftMargin: 14
                    anchors.bottom: parent.bottom
                    anchors.bottomMargin: 9
                    transform: Translate { y: (1.0 - win.reveal) * 5 }

                    width: endTimeText.implicitWidth + 14
                    height: endTimeText.implicitHeight + 6
                    radius: height / 2
                    color: root.cEndPill
                    border.width: 1
                    border.color: Qt.alpha(root.cBorder, 0.72)

                    Text {
                        id: endTimeText
                        anchors.centerIn: parent
                        text: root.formatTime(root.totalSec)
                        color: root.cSubtext
                        font.family: root.monoFont
                        font.pixelSize: 11
                        font.weight: Font.Medium
                        font.letterSpacing: 0.3
                        font.features: ({ "tnum": 1 })
                    }
                }

                // Current timestamp floating directly above the pinched crest
                Rectangle {
                    id: timePill
                    opacity: Math.max(0.0, Math.min(1.0, (win.reveal - 0.1) / 0.9))

                    readonly property real rawX: win.cxPx - width / 2
                    readonly property real minX: endTimeBadge.visible
                        ? (endTimeBadge.x + endTimeBadge.width + 10)
                        : 14
                    readonly property real maxX: Math.max(minX, container.width - width - 14)

                    x: Math.max(minX, Math.min(maxX, rawX))
                    y: Math.max(4, container.height - win.currentBaseH - win.effectiveAmp - height - 10 + (1.0 - win.reveal) * 4)

                    width: timeRow.implicitWidth + 18
                    height: timeRow.implicitHeight + 8
                    radius: height / 2
                    color: root.cGlassPill
                    border.width: 1
                    border.color: root.scrubbing
                        ? Qt.alpha(root.cBlue, 0.42)
                        : Qt.alpha(root.cMauve, 0.24)

                    Behavior on width {
                        enabled: win.visible
                        NumberAnimation { duration: 110; easing.type: Easing.OutCubic }
                    }
                    Behavior on border.color {
                        enabled: win.visible
                        ColorAnimation { duration: 200 }
                    }

                    // Soft dark halo for crisp contrast over bright windows
                    Rectangle {
                        z: -1
                        anchors.fill: parent
                        anchors.margins: -3
                        radius: parent.radius + 3
                        color: "#3305070c"
                    }

                    Row {
                        id: timeRow
                        anchors.centerIn: parent
                        spacing: 6

                        Text {
                            visible: root.hasPos
                            anchors.verticalCenter: parent.verticalCenter
                            text: root.formatTime(root.posSec)
                            color: root.cPeakText
                            font.family: root.monoFont
                            font.pixelSize: 12
                            font.weight: Font.DemiBold
                            font.letterSpacing: 0.3
                            font.features: ({ "tnum": 1 })
                        }

                        Rectangle {
                            visible: root.hasPos && root.netDelta !== 0
                            anchors.verticalCenter: parent.verticalCenter
                            width: 1
                            height: 10
                            color: "#38cdd6f4"
                        }

                        Text {
                            visible: root.netDelta !== 0 || !root.hasPos
                            anchors.verticalCenter: parent.verticalCenter
                            text: (root.netDelta > 0 ? "+" : "") + root.netDelta + "s"
                            color: root.netDelta >= 0 ? root.cBlue : root.cMauve
                            font.family: root.monoFont
                            font.pixelSize: 11
                            font.weight: Font.Medium
                            font.letterSpacing: 0.2
                            font.features: ({ "tnum": 1 })
                        }
                    }
                }
            }
        }
    }
}
