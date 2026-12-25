// Read-only evidence for E2E-01, E2E-11 and E2E-23. Return only the result of the checks.
import AppKit

func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    AXUIElementCopyAttributeValue(element, name as CFString, &value)
    return value
}

func readDisplay(_ element: AXUIElement, _ depth: Int = 0) -> [String] {
    guard depth < 16 else { return [] }
    let role = attribute(element, "AXRole") as? String
    if role == "AXButton" || role == "AXTable" || role == "AXList" { return [] }
    if role == "AXStaticText" || role == "AXTextField",
       let value = attribute(element, "AXValue") {
        // Calculator may include bidirectional controls and a localized label.
        let digits = String(describing: value).filter { $0.isNumber || "+−-×÷.,".contains($0) }
        if !digits.isEmpty { return [digits] }
    }
    let children = attribute(element, "AXChildren") as? [AXUIElement] ?? []
    return children.flatMap { readDisplay($0, depth + 1) }
}

func calculator(before: Bool) -> Bool {
    let id = "com.apple.calculator"
    guard let app = NSRunningApplication.runningApplications(withBundleIdentifier: id).first else {
        return before
    }
    let ax = AXUIElementCreateApplication(app.processIdentifier)
    AXUIElementSetMessagingTimeout(ax, 1)
    guard let windows = attribute(ax, "AXWindows") as? [AXUIElement] else { return false }
    if before { return windows.allSatisfy { !readDisplay($0).contains("46") } }
    guard app.isActive, let window = attribute(ax, "AXFocusedWindow") else { return false }
    let values = readDisplay(window as! AXUIElement)
    return values.contains("12+34") && values.contains("46")
}

// Inspect only the focused window and its rendered page, never a tab title or URL field.
func renderedPage(_ element: AXUIElement, board: URL?, depth: Int = 0) -> Bool {
    guard depth < 32 else { return false }
    if attribute(element, "AXRole") as? String == "AXWebArea" {
        let url = attribute(element, "AXURL")
        let address = (url as? URL)?.absoluteString ?? url as? String
        guard (attribute(element, "AXLoaded") as? Bool) != false,
              (attribute(element, "AXBusy") as? Bool) != true else { return false }
        if let board = board { return address == board.absoluteString }
        let title = attribute(element, "AXTitle") as? String
        return (address == "https://example.com/" || address == "https://example.com")
            && title == "Example Domain"
    }
    let children = attribute(element, "AXChildren") as? [AXUIElement] ?? []
    return children.contains { renderedPage($0, board: board, depth: depth + 1) }
}

func browser(safari: Bool, board: URL? = nil) -> Bool {
    let workspace = NSWorkspace.shared
    guard AXIsProcessTrusted(), let app = workspace.frontmostApplication,
          let id = app.bundleIdentifier, !app.isHidden else { return false }
    if safari {
        guard id == "com.apple.Safari" else { return false }
    } else if let board = board {
        guard workspace.urlsForApplications(toOpen: board).contains(where: {
            Bundle(url: $0)?.bundleIdentifier == id
        }) else { return false }
    } else {
        guard let site = URL(string: "https://example.com/"),
              let handler = workspace.urlForApplication(toOpen: site),
              Bundle(url: handler)?.bundleIdentifier == id else { return false }
    }
    let ax = AXUIElementCreateApplication(app.processIdentifier)
    AXUIElementSetMessagingTimeout(ax, 1)
    guard let focused = attribute(ax, "AXFocusedWindow") else { return false }
    let window = focused as! AXUIElement
    return attribute(window, "AXRole") as? String == "AXWindow"
        && attribute(window, "AXMinimized") as? Bool == false
        && (safari || renderedPage(window, board: board)) && app.isActive
}

let check = CommandLine.arguments.last
let ok: Bool
switch check {
case "baseline": ok = AXIsProcessTrusted() && calculator(before: true)
case "calculator": ok = AXIsProcessTrusted() && calculator(before: false)
case "safari": ok = browser(safari: true)
case "browser": ok = browser(safari: false)
case let arg? where arg.hasPrefix("http://127.0.0.1:"):
    guard let url = URL(string: arg), url.host == "127.0.0.1",
          url.port != nil, url.path == "/number-shuffle.html" else { exit(1) }
    ok = browser(safari: false, board: url)
default: ok = false
}
exit(ok ? 0 : 1)
