// Isolated macOS target for live-device tests. Only events delivered to this window count.
import AppKit

final class TestWindow: NSWindow {
    override var canBecomeKey: Bool { true }
}

final class Canvas: NSView {
    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    var ink = [[CGPoint]]()
    var selected = Set<Int>()
    var slider = 0.2
    var text = ""
    var scrolled = false
    var down = false
    var shift = false
    var color = NSColor.darkGray
    var label = ""
    var armed = false

    // Last resort only, after the assertions or if the Rust parent disappears mid-batch.
    func cleanUpInput() {
        guard armed else { return }
        if down || CGEventSource.buttonState(.combinedSessionState, button: .left),
           let p = CGEvent(source: nil)?.location {
            CGEvent(mouseEventSource: nil, mouseType: .leftMouseUp, mouseCursorPosition: p,
                    mouseButton: .left)?.post(tap: .cghidEventTap)
        }
        for key: CGKeyCode in [36, 56] where CGEventSource.keyState(.combinedSessionState, key: key) || (key == 56 && shift) {
            CGEvent(keyboardEventSource: nil, virtualKey: key, keyDown: false)?.post(tap: .cghidEventTap)
        }
    }

    override func keyDown(with event: NSEvent) {
        if event.keyCode == 53 { NSApp.terminate(nil) }
        text += event.keyCode == 36 ? "\n" : (event.characters ?? "")
        needsDisplay = true
    }

    override func flagsChanged(with event: NSEvent) {
        shift = event.modifierFlags.contains(.shift)
    }

    override func scrollWheel(with event: NSEvent) {
        if event.scrollingDeltaY != 0 { scrolled = true }
    }

    override func mouseDown(with event: NSEvent) {
        let p = convert(event.locationInWindow, from: nil)
        if event.modifierFlags.contains(.shift) && abs(p.y / bounds.height - 0.25) < 0.04 {
            for i in 1...3 where abs(p.x / bounds.width - CGFloat(i) * 0.25) < 0.04 {
                selected.insert(i)
            }
        }
        down = true
        ink.append([p])
        needsDisplay = true
    }

    override func mouseDragged(with event: NSEvent) {
        guard down else { return }
        let p = convert(event.locationInWindow, from: nil)
        if abs(ink.last![0].y / bounds.height - 0.8) < 0.03 {
            slider = p.x / bounds.width
        }
        ink[ink.count - 1].append(p)
        needsDisplay = true
    }

    override func mouseUp(with event: NSEvent) { down = false }

    override func draw(_ rect: NSRect) {
        color.setFill()
        bounds.fill()
        let w = bounds.width, h = bounds.height
        let font = NSFont.boldSystemFont(ofSize: w * 0.23)
        let banner = NSAttributedString(string: label, attributes: [.font: font, .foregroundColor: NSColor.white])
        banner.draw(at: NSPoint(x: (w - banner.size().width)/2, y: (h - banner.size().height)/2))
        for i in 1...3 {
            (selected.contains(i) ? NSColor.green : NSColor.white).setFill()
            NSBezierPath(ovalIn: NSRect(x: w * CGFloat(i) / 4 - 20, y: h / 4 - 20, width: 40, height: 40)).fill()
        }
        NSColor.white.set()
        NSRect(x: 0, y: h * 0.8, width: w, height: 2).fill()
        NSRect(x: slider * w - 10, y: h * 0.8 - 12, width: 20, height: 24).fill()
        for stroke in ink {
            let path = NSBezierPath()
            path.lineWidth = 5
            path.move(to: stroke[0])
            for point in stroke.dropFirst() { path.line(to: point) }
            path.stroke()
        }
        (text as NSString).draw(at: NSPoint(x: 60, y: 50), withAttributes: [
            .foregroundColor: NSColor.white, .font: NSFont.systemFont(ofSize: 40)
        ])
    }

    func report(_ command: String) {
        if command == "arm" { armed = true }
        if command == "reset" {
            ink.removeAll()
            text = ""
            needsDisplay = true
        }
        if ["red","blue"].contains(command) { label = command.uppercased() }
        if command == "red" { color = NSColor(srgbRed: 1, green: 0.22, blue: 0.22, alpha: 1); needsDisplay = true }
        if command == "blue" { color = NSColor(srgbRed: 0, green: 0.1, blue: 0.8, alpha: 1); needsDisplay = true }
        displayIfNeeded()
        let state: [String: Any] = [
            "visible": window?.occlusionState.contains(.visible) == true,
            "focused": NSApp.isActive && window?.isKeyWindow == true,
            "width": bounds.width, "height": bounds.height,
            "shift": shift || CGEventSource.keyState(.combinedSessionState, key: 56),
            "down": down || CGEventSource.buttonState(.combinedSessionState, button: .left),
            "pressed": down, "selected": selected.count, "slider": slider,
            "scrolled": scrolled, "text": text, "strokes": ink.count,
            "points": (ink.last ?? []).map { [$0.x, $0.y] }
        ]
        let data = try! JSONSerialization.data(withJSONObject: state)
        FileHandle.standardOutput.write(data + Data([10]))
    }
}

let app = NSApplication.shared
guard AXIsProcessTrusted(), CGPreflightScreenCaptureAccess(),
      let screen = NSScreen.screens.first, NSEvent.pressedMouseButtons == 0,
      NSEvent.modifierFlags.intersection([.shift,.control,.command,.option]).isEmpty
else { fatalError("Requires screen recording, Accessibility and an idle desktop") }
let cursor = CGEvent(source: nil)?.location
let previous = NSWorkspace.shared.frontmostApplication
app.setActivationPolicy(.regular)
let window = TestWindow(contentRect: screen.frame, styleMask: .borderless, backing: .buffered, defer: false)
let canvas = Canvas(frame: window.contentView!.bounds)
let cleanup = NotificationCenter.default.addObserver(
    forName: NSApplication.willTerminateNotification, object: app, queue: .main
) { _ in canvas.cleanUpInput() }
window.contentView = canvas
window.level = .floating
window.makeKeyAndOrderFront(nil)
window.makeFirstResponder(canvas)
app.activate(ignoringOtherApps: true)
DispatchQueue.global().async {
    while let command = readLine() {
        DispatchQueue.main.sync { canvas.report(command) }
    }
    DispatchQueue.main.async {
        canvas.cleanUpInput()
        canvas.armed = false
        if NSApp.isActive {
            if let p = cursor { CGWarpMouseCursorPosition(p) }
            previous?.activate(options: [])
        }
        NSApp.terminate(nil)
    }
}
app.run()
