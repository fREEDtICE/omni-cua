// Isolated macOS target for live-device tests. Only events delivered to this window count.
import AppKit
import WebKit

let mode = CommandLine.arguments.dropFirst().first ?? "actions"

final class TestWindow: NSWindow {
    override var canBecomeKey: Bool { true }
}

// Count Return key events independently of the final string (e.g. a paste).
final class Editor: NSTextView {
    private let prefixes = ["alpha", "alpha\nbeta", "alpha\nbeta\ngamma"]
    private(set) var returns: [Int] = []
    private(set) var returnSequenceOK = true
    // Record only ordinal progress against the known fixture. Never log text.
    private(set) var changeTimes: [[Int]] = []
    var prefixIndex: Int {
        ["", "alpha", "alpha\n", "alpha\nbeta", "alpha\nbeta\n", "alpha\nbeta\ngamma",
         "alpha\nbeta\ngamma\n"].firstIndex(of: string) ?? -1
    }
    override func didChangeText() {
        super.didChangeText()
        if changeTimes.count < 64 {
            changeTimes.append([Int(Date().timeIntervalSince1970 * 1_000_000), prefixIndex])
        }
    }

    override func keyDown(with event: NSEvent) {
        guard event.keyCode == 36 || event.keyCode == 76 else {
            super.keyDown(with: event)
            return
        }
        let index = returns.count
        let offset = string.utf16.count
        let matches = prefixes.indices.contains(index) && string == prefixes[index]
            && selectedRange() == NSRange(location: offset, length: 0)
        returns.append(offset)
        super.keyDown(with: event)
        // Only report offsets and a verdict. A later paste cannot repair an earlier Return.
        if !matches || string != prefixes[index] + "\n" { returnSequenceOK = false }
    }
}

final class Canvas: NSView, WKScriptMessageHandler {
    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }
    var ink = [[CGPoint]]()
    var selected = Set<Int>()
    var slider = 0.2
    var text = ""
    var editor: Editor?

    func showEditor() {
        let view = Editor(frame: bounds)
        view.isRichText = false
        view.font = .systemFont(ofSize: 32)
        view.textContainerInset = NSSize(width: 50, height: 60)
        view.isAutomaticSpellingCorrectionEnabled = false
        view.isAutomaticTextReplacementEnabled = false
        addSubview(view)
        editor = view
        window?.makeFirstResponder(view)
    }
    var scrolled = false
    var down = false
    var shift = false
    var color = NSColor.darkGray
    var label = ""
    var armed = false
    var form: [String: Any] = [:]

    // This is the target page. Observe WebKit's trusted events; never set a control for the model.
    func showForm() {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.userContentController.add(self, name: "observation")
        let view = WKWebView(frame: bounds, configuration: config)
        addSubview(view)
        window?.makeFirstResponder(view)
        if mode == "scroll" {
            view.loadHTMLString("""
            <!doctype html><meta charset="utf-8"><title>阅读页</title>
            <style>body{margin:0;font:36px sans-serif;text-align:center}
            section{height:100vh;display:grid;place-items:center;background:#e9f1ff}
            section:nth-child(even){background:#f7f7f7}footer{padding:32px;background:#beefcc}</style>
            <section>页面顶部 · 1 / 3</section><section>2 / 3</section><section>3 / 3</section>
            <footer>已到页面底部</footer>
            <script>
            let scrolled = false;
            function report() {
              const e = document.scrollingElement;
              window.webkit.messageHandlers.observation.postMessage({
                top:e.scrollTop, limit:e.scrollHeight-e.clientHeight, scrolled
              });
            }
            document.addEventListener("scroll", e => { if(e.isTrusted) scrolled=true; report() });
            window.addEventListener("resize", report);
            requestAnimationFrame(report);
            </script>
            """, baseURL: nil)
            return
        }
        view.loadHTMLString("""
        <!doctype html><meta charset="utf-8"><title>设置</title>
        <style>body{font:32px sans-serif;margin:14% 20%;background:#f6f7f9;color:#132241}
        input{font:34px sans-serif;padding:16px;margin:14px}
        input[type=range]{width:78%;padding:0}</style>
        <h2>设置</h2><label>名称 <input id=f placeholder="输入名称"></label>
        <p>进度 <output id=o>20%</output></p><input type=range id=s min=0 max=100 value=20>
        <script>
        const field=document.querySelector('#f'), slider=document.querySelector('#s');
        const state={starts:0,ends:0,cancelled:false,values:[],typed:false};
        function report() {
          state.nameMatches=field.value==='测试';
          state.percent=slider.valueAsNumber;
          window.webkit.messageHandlers.observation.postMessage(state);
        }
        field.oninput=e=>{if(e.isTrusted){state.typed=true; report()}};
        slider.onpointerdown=e=>{
          if(!e.isTrusted)return;
          state.starts++; state.initial=slider.valueAsNumber;
          state.pointer=e.pointerId; report();
        };
        slider.oninput=e=>{
          document.querySelector('#o').textContent=slider.value+'%';
          if(e.isTrusted) {
            state.lastInput=slider.valueAsNumber;
            if(state.starts>state.ends) state.values.push(state.lastInput);
          }
          report();
        };
        document.onpointerup=e=>{
          if(e.isTrusted && state.pointer===e.pointerId){state.ends++; delete state.pointer; report()}
        };
        document.onpointercancel=e=>{if(e.pointerId===state.pointer){state.cancelled=true;report()}};
        report();
        </script>
        """, baseURL: nil)
    }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        form = message.body as? [String: Any] ?? [:]
    }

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
        if mode == "actions" && event.keyCode == 53 { NSApp.terminate(nil) }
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
        if mode == "launcher" {
            NSColor.windowBackgroundColor.setFill()
            bounds.fill()
            return
        }
        if mode == "paper" {
            NSColor.white.setFill()
            bounds.fill()
            ("画板" as NSString).draw(at: NSPoint(x: 40,y: 40), withAttributes: [
                .foregroundColor: NSColor.darkGray, .font: NSFont.systemFont(ofSize: 28)
            ])
            NSColor.black.setStroke()
            drawInk()
            return
        }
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
        drawInk()
        (text as NSString).draw(at: NSPoint(x: 60, y: 50), withAttributes: [
            .foregroundColor: NSColor.white, .font: NSFont.systemFont(ofSize: 40)
        ])
    }

    func drawInk() {
        for stroke in ink {
            let path = NSBezierPath()
            path.lineWidth = 5
            path.move(to: stroke[0])
            for point in stroke.dropFirst() { path.line(to: point) }
            path.stroke()
        }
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
        // Read aggregate physical state, never record which keys the user held.
        let keysDown = (0...127).contains { CGEventSource.keyState(.combinedSessionState, key: CGKeyCode($0)) }
        let buttonsDown = [CGMouseButton.left, .right, .center].contains {
            CGEventSource.buttonState(.combinedSessionState, button: $0)
        }
        let state: [String: Any] = [
            "keysDown": keysDown, "buttonsDown": buttonsDown,
            "form": form,
            "visible": window?.occlusionState.contains(.visible) == true,
            "focused": NSApp.isActive && window?.isKeyWindow == true,
            "width": bounds.width, "height": bounds.height,
            "shift": shift || CGEventSource.keyState(.combinedSessionState, key: 56),
            "down": down || CGEventSource.buttonState(.combinedSessionState, button: .left),
            "pressed": down, "selected": selected.count, "slider": slider,
            "scrolled": scrolled, "text": editor?.string ?? text, "strokes": ink.count,
            "prefixIndex": editor?.prefixIndex ?? -1, "changeTimes": editor?.changeTimes ?? [],
            "returns": editor?.returns ?? [], "returnSequenceOK": editor?.returnSequenceOK ?? false,
            "editing": editor != nil && window?.firstResponder === editor,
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
window.level = mode == "actions" ? .floating : .normal
window.makeKeyAndOrderFront(nil)
window.makeFirstResponder(canvas)
if mode == "combo" || mode == "scroll" { canvas.showForm() }
if mode == "editor" { canvas.showEditor() }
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
