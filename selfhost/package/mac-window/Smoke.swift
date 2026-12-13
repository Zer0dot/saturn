import AppKit
import WebKit

@MainActor
func exerciseWindows(_ app: Saturn) {
    let session = app.session
    for length in [31, 32, 64, 1024, 1025] {
        let token = String(repeating: "_", count: length)
        let accepted = Session("\(session.origin)#operator=\(token)") != nil
        precondition(accepted == (32...1024).contains(length))
    }
    precondition(session.localBlob(URL(string: "blob:\(session.origin)/sample")!))
    precondition(!session.localBlob(URL(string: "blob:\(session.origin)@example.invalid/sample")!))
    precondition(!session.web(URL(string: "file:///tmp/test")!))
    precondition(session.startsGitHub(session.origin.appendingPathComponent("api/v1/auth/github/start")))
    precondition(session.allowsGitHub(URL(string: "https://github.com/login")!))
    for other in ["https://github.com.evil.invalid", "https://github.com:9443", "http://github.com",
                  "https://github.com@evil.invalid", "file:///tmp/test", "http://localhost:0/"] {
        let url = URL(string: other)!
        precondition(!session.local(url) && !session.allowsGitHub(url))
    }

    @MainActor func focusedWindow() -> NSWindow? {
        if let keyWindow = NSApp.keyWindow { return keyWindow }
        // Background CI sessions may not grant global keyboard focus.
        guard !NSApp.isActive else { return nil }
        return NSApp.orderedWindows.first { $0.isVisible && app.windows.contains($0) }
    }

    @MainActor func key(_ key: String, _ modifier: NSEvent.ModifierFlags, in window: NSWindow) {
        precondition(window === focusedWindow() && window.isVisible)
        let event = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: modifier,
                                    timestamp: ProcessInfo.processInfo.systemUptime,
                                    windowNumber: window.windowNumber, context: nil,
                                    characters: key, charactersIgnoringModifiers: key,
                                    isARepeat: false, keyCode: key == "t" ? 17 : 13)!
        NSApp.sendEvent(event)
    }

    @MainActor func ready(_ count: Int, _ title: String) async -> NSWindow {
        let deadline = Date().addingTimeInterval(10)
        while Date() < deadline {
            if app.windows.count == count, let window = focusedWindow(), window.isVisible,
               let view = window.contentView as? WKWebView, !view.isLoading, view.title == title {
                return window
            }
            await Task.yield()
        }
        let state = app.windows.map { window in
            let view = window.contentView as? WKWebView
            return "#\(window.windowNumber) visible=\(window.isVisible) key=\(window.isKeyWindow) "
                + "loading=\(view?.isLoading ?? false) title=\(view?.title ?? "nil")"
        }
        fatalError("Expected \(count) windows, focused \(title); active=\(NSApp.isActive) windows=\(state)")
    }

    Task { @MainActor in
        let first = await ready(1, "Authorized")
        var opened: [URL] = []
        app.openBrowser = { opened.append($0) }
        let view = first.contentView as! WKWebView
        view.evaluateJavaScript("if (navigator.userAgent.includes('SaturnDesktop/1')) document.getElementById('setup').click()", completionHandler: nil)
        let setupDeadline = Date().addingTimeInterval(10)
        while opened.isEmpty && Date() < setupDeadline { await Task.yield() }
        precondition(opened.map { $0.absoluteString } == ["\(session.origin)/#mcp-setup"])
        for modifier: NSEvent.ModifierFlags in [.control, .command] {
            key("t", modifier, in: first)
            let second = await ready(2, "Shared")
            precondition(first !== second)
            key("w", modifier, in: second)
            let restored = await ready(1, "Authorized")
            precondition(first === restored)
        }
        first.orderOut(nil)
        let child = Process()
        let input = Pipe(), output = Pipe()
        child.executableURL = URL(fileURLWithPath: CommandLine.arguments.last!)
        child.arguments = ["--window"]
        child.standardInput = input
        child.standardOutput = output
        try! child.run()
        precondition(session.bootstrap == nil)
        let bootstrap = "\(session.origin)#operator=" + String(repeating: "a", count: 64)
        input.fileHandleForWriting.write(Data("\(bootstrap)\n".utf8))
        input.fileHandleForWriting.closeFile()
        let deadline = Date().addingTimeInterval(10)
        while child.isRunning && Date() < deadline { await Task.yield() }
        if child.isRunning {
            child.terminate()
            fatalError("Duplicate app did not exit")
        }
        precondition(child.terminationStatus == 0)
        precondition(output.fileHandleForReading.readDataToEndOfFile() == Data("READY\n".utf8))
        let reactivated = await ready(1, "Authorized")
        precondition(reactivated === first && first.isVisible)
        key("w", .command, in: reactivated)
        precondition(app.windows.isEmpty)
        _ = app.applicationShouldHandleReopen(NSApp, hasVisibleWindows: false)
    }
}
