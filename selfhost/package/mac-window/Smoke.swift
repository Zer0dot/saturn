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
    let ticket = String(repeating: "ab09", count: 16)
    let launch = "/api/v1/mcp/oauth/launch#\(ticket)"
    precondition(session.startsMCPOAuth(URL(string: "\(session.origin)\(launch)")!))
    for path in ["/c/a.b\(launch)", "/c/\(String(repeating: "a", count: 65))\(launch)",
                 "/other\(launch)", "\(launch.dropLast())", "\(launch)0", "\(launch.dropLast())A",
                 "/api/v1/mcp/oauth/launch?extra#\(ticket)", "/mcp-setup"] {
        precondition(!session.startsMCPOAuth(URL(string: "\(session.origin)\(path)")!))
    }
    precondition(!session.startsMCPOAuth(URL(string: "https://example.invalid\(launch)")!))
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
                                    isARepeat: false, keyCode: ["t": 17, "w": 13, "n": 45, "k": 40,
                                                               "+": 24, "=": 24, "-": 27, "0": 29][key]!)!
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
        view.evaluateJavaScript("if (navigator.userAgent.includes('SaturnDesktop/1')) document.getElementById('connect').click()", completionHandler: nil)
        let launchDeadline = Date().addingTimeInterval(10)
        while opened.isEmpty && Date() < launchDeadline { await Task.yield() }
        precondition(opened.map { $0.absoluteString } == ["\(session.origin)/c/team_1-\(launch)"])
        for modifier: NSEvent.ModifierFlags in [.control, .command] {
            key("0", modifier, in: first)
            key("=", modifier, in: first)
            precondition(abs(view.pageZoom - 1.1) < 0.001)
            key("+", [modifier, .shift], in: first)
            precondition(abs(view.pageZoom - 1.2) < 0.001)
            key("-", modifier, in: first)
            precondition(abs(view.pageZoom - 1.1) < 0.001)
            key("t", modifier, in: first)
            let second = await ready(2, "Shared")
            precondition(first !== second)
            let peer = second.contentView as! WKWebView
            precondition(abs(peer.pageZoom - 1.1) < 0.001)
            key("0", modifier, in: second)
            precondition(view.pageZoom == 1 && peer.pageZoom == 1)
            key("w", modifier, in: second)
            let restored = await ready(1, "Authorized")
            precondition(first === restored)
        }
        @MainActor func waitForMenu(_ new: String, _ close: String) async {
            let file = NSApp.mainMenu!.item(withTitle: "File")!.submenu!
            let until = Date().addingTimeInterval(10)
            while Date() < until {
                if file.item(at: 0)?.keyEquivalent == new,
                   file.item(at: 1)?.keyEquivalent == close { return }
                await Task.yield()
            }
            fatalError("Expected File menu shortcuts \(new), \(close)")
        }
        _ = try! await view.evaluateJavaScript("""
            const map = JSON.stringify({
                NewWindow: {key:'n', ctrl:true, shift:false, alt:false},
                CloseWindow: {key:'k', ctrl:true, shift:false, alt:false}
            });
            localStorage.setItem('saturn_settings_keymap', map);
            document.documentElement.setAttribute('data-saturn-keymap', map);
            true
            """)
        await waitForMenu("n", "k")
        key("t", .command, in: first)
        precondition(app.windows.count == 1)
        key("n", .control, in: first)
        let second = await ready(2, "Shared")
        key("w", .command, in: second)
        precondition(app.windows.count == 2)
        let other = second.contentView as! WKWebView
        _ = try! await other.evaluateJavaScript("document.documentElement.setAttribute('data-saturn-key-capture', ''); true")
        await waitForMenu("", "")
        key("k", .command, in: second)
        precondition(app.windows.count == 2)
        _ = try! await other.evaluateJavaScript("document.documentElement.removeAttribute('data-saturn-key-capture'); true")
        await waitForMenu("n", "k")
        key("k", .command, in: second)
        _ = await ready(1, "Authorized")

        key("n", .command, in: first)
        let popup = await ready(2, "Shared")
        let login = popup.contentView as! WKWebView
        _ = try! await login.evaluateJavaScript("""
            document.documentElement.setAttribute('data-saturn-keymap', JSON.stringify({
                CloseWindow: {key:'k', ctrl:false, shift:false, alt:false}
            }));
            true
            """)
        await waitForMenu("t", "k")
        login.load(URLRequest(url: session.origin.appendingPathComponent("preview")))
        _ = await ready(2, "Sign in")
        _ = try! await login.evaluateJavaScript("document.querySelector('input').focus(); true")
        await waitForMenu("t", "")
        key("k", [], in: popup)
        precondition(app.windows.count == 2)
        popup.performClose(nil)
        _ = await ready(1, "Authorized")
        _ = try! await view.evaluateJavaScript("""
            localStorage.removeItem('saturn_settings_keymap');
            document.documentElement.setAttribute('data-saturn-keymap', '{}');
            true
            """)
        await waitForMenu("t", "w")
        key("n", .command, in: first)
        precondition(app.windows.count == 1)
        let clickScene = "document.getElementById('scene').click()"
        view.evaluateJavaScript(clickScene, completionHandler: nil)
        let scene = await ready(2, "Scene drawn")
        (scene.contentView as! WKWebView).evaluateJavaScript(clickScene, completionHandler: nil)
        _ = await ready(1, "Redocked")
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
        let reactivated = await ready(1, "Redocked")
        precondition(reactivated === first && first.isVisible)
        await exerciseRecovery(first, view)
        _ = await ready(1, "Shared")
        app.webViewWebContentProcessDidTerminate(view)
        copyDiagnostics(first, expecting: ["web_content_terminated"])
        WindowHealth.pasteboard.releaseGlobally()
        key("w", .command, in: reactivated)
        precondition(app.windows.isEmpty)
        _ = app.applicationShouldHandleReopen(NSApp, hasVisibleWindows: false)
    }
}

@MainActor
private func recoveryButton(_ window: NSWindow, _ title: String) -> NSButton? {
    let stack = window.titlebarAccessoryViewControllers.last?.view as? NSStackView
    return stack?.views.compactMap { $0 as? NSButton }.first { $0.title == title }
}

@MainActor
private func copyDiagnostics(_ window: NSWindow, expecting markers: [String]) {
    recoveryButton(window, "Copy diagnostics")!.performClick(nil)
    let text = WindowHealth.pasteboard.string(forType: .string)!
    for marker in markers { precondition(text.contains(marker)) }
    for secret in ["operator", String(repeating: "a", count: 64), "secret-draft", "fixture=local"] {
        precondition(!text.contains(secret))
    }
}

@MainActor
private func exerciseRecovery(_ window: NSWindow, _ view: WKWebView) async {
    let isolated = try! await view.evaluateJavaScript("""
        !window.webkit?.messageHandlers?.saturnHealth && document.documentElement.hasAttribute('data-saturn-desktop')
        """)
    precondition(isolated as? Bool == true)
    var finished = false
    view.evaluateJavaScript("""
        (() => {
            const root = document.documentElement;
            const button = document.body.appendChild(document.createElement('button'));
            button.id = 'saturn-copy-live';
            button.click();
            root.setAttribute('data-saturn-health', 'abcdef123456,5,7,50,1,128,20');
            for (const signal of ['panic,secret-draft', 'page', 'panic,42,11,9']) {
                root.setAttribute('data-saturn-signal', signal);
                document.dispatchEvent(new Event('saturn-health'));
            }
            const deadline = performance.now() + 6000;
            while (performance.now() < deadline) {}
        })()
        """) { _, _ in finished = true }
    let deadline = Date().addingTimeInterval(10)
    while recoveryButton(window, "Copy diagnostics") == nil && Date() < deadline { await Task.yield() }
    precondition(WindowHealth.pasteboard.string(forType: .string) == nil)
    copyDiagnostics(window, expecting: ["wasm_panic", "source=42:11:9", "last_begin=pagination", "abcdef123456"])
    precondition(!finished)
    recoveryButton(window, "Reload…")!.performClick(nil)
    window.endSheet(window.attachedSheet!, returnCode: .alertSecondButtonReturn)
}
