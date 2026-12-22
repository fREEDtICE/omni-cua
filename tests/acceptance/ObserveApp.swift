// Read-only evidence for E2E-01 and E2E-11. Return only the result of the checks.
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

func browser() -> Bool {
    guard let app = NSWorkspace.shared.frontmostApplication, let id = app.bundleIdentifier else { return false }
    // A visible link alone does not prove scroll position. No changes to browser settings.
    let js = """
    (()=>{const e=document.scrollingElement;
    return location.href==='https://example.com/' && document.title==='Example Domain' &&
      document.readyState==='complete' && e.scrollTop>0 && e.scrollHeight>e.clientHeight &&
      Math.abs(e.scrollHeight-e.clientHeight-e.scrollTop)<=1})()
    """.replacingOccurrences(of: "\n", with: " ")
    let command: String
    switch id {
    case "com.apple.Safari":
        command = "do JavaScript \"\(js)\" in front document"
    case "company.thebrowser.Browser":
        command = "execute active tab of front window javascript \"\(js)\""
    default:
        return false
    }
    let script = NSAppleScript(source: "tell application id \"\(id)\" to \(command)")
    var error: NSDictionary?
    let result = script?.executeAndReturnError(&error)
    return error == nil && result?.booleanValue == true && app.isActive
}

let check = CommandLine.arguments.last
let ok: Bool
switch check {
case "baseline": ok = AXIsProcessTrusted() && calculator(before: true)
case "calculator": ok = AXIsProcessTrusted() && calculator(before: false)
case "browser": ok = browser()
default: ok = false
}
exit(ok ? 0 : 1)
