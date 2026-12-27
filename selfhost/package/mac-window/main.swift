import AppKit
import WebKit

@MainActor
final class Saturn: NSObject, NSApplicationDelegate, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate, WKDownloadDelegate {
    let session: Session
    private lazy var shortcuts = WindowShortcuts(origin: session.origin)
    var monitors: [WKWebView: WindowHealth] = [:]
    private let focusPort: CFMessagePort
    private(set) var windows: [NSWindow] = []
    private var nextPoint = NSPoint.zero
    private var relaunch: Process?
    private let github = NSHashTable<WKWebView>.weakObjects()
    var openBrowser: (URL) -> Void = { _ = NSWorkspace.shared.open($0) }
    private var popups = Set<WKWebView>()

    init(session: Session, focusPort: CFMessagePort) {
        self.session = session
        self.focusPort = focusPort
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        if let icon = Bundle.main.url(forResource: "saturn", withExtension: "svg") {
            NSApp.applicationIconImage = NSImage(contentsOf: icon)
        }
        NSWindow.allowsAutomaticWindowTabbing = false
        let menu = NSMenu()
        func submenu(_ name: String) -> NSMenu {
            let sub = NSMenu(title: name)
            menu.addItem(withTitle: name, action: nil, keyEquivalent: "").submenu = sub
            return sub
        }
        submenu("Saturn").addItem(withTitle: "Quit Saturn", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        let file = submenu("File")
        shortcuts.newItem.target = self
        file.addItem(shortcuts.newItem)
        file.addItem(shortcuts.closeItem)
        let edit = submenu("Edit")
        for (name, action, key) in [("Undo", "undo:", "z"), ("Cut", "cut:", "x"), ("Copy", "copy:", "c"),
                                    ("Paste", "paste:", "v"), ("Select All", "selectAll:", "a")] {
            edit.addItem(withTitle: name, action: NSSelectorFromString(action), keyEquivalent: key)
        }
        NSApp.mainMenu = menu
        NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .scrollWheel]) { [weak self] event in
            guard let self, let window = event.window, window.contentView is WKWebView,
                  window.attachedSheet == nil,
                  self.shortcuts.handle(event, in: window, app: self) else { return event }
            return nil
        }
        startHealthChecks()
        show(makeView()).load(URLRequest(url: session.bootstrap!))
        session.bootstrap = nil
        DistributedNotificationCenter.default().postNotificationName(
            Notification.Name(name), object: nil, userInfo: nil, deliverImmediately: true)
        FileHandle.standardOutput.write(Data("READY\n".utf8))
        #if SMOKE
        exerciseWindows(self)
        #endif
    }

    func windowDidBecomeKey(_ notification: Notification) {
        shortcuts.refresh(notification.object as? NSWindow)
    }

    func windowWillClose(_ notification: Notification) {
        guard let window = notification.object as? NSWindow else { return }
        if let view = window.contentView as? WKWebView { monitors.removeValue(forKey: view) }
        windows.removeAll { $0 === window }
        guard windows.isEmpty else { return }
        shortcuts.refresh(nil)
        // Idle apps relinquish focus so a new launcher can authorize via stdin.
        DistributedNotificationCenter.default().addObserver(
            self, selector: #selector(retire(_:)), name: Notification.Name(name),
            object: nil, suspensionBehavior: .deliverImmediately)
        CFMessagePortInvalidate(focusPort)
    }

    @objc private func retire(_ notification: Notification) {
        if windows.isEmpty { NSApp.terminate(nil) }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        if let window = windows.first(where: \.isKeyWindow) ?? windows.last {
            if window.isMiniaturized { window.deminiaturize(nil) }
            focus(window)
        } else {
            newWindow()
        }
        return false
    }

    @objc func newWindow() {
        if !windows.isEmpty {
            show(makeView()).load(URLRequest(url: session.origin))
            return
        }
        guard relaunch == nil else { return }
        // Retire AppKit normally; the backend must not inherit the READY socket.
        let launcher = Process()
        launcher.executableURL = launcherURL
        launcher.standardInput = FileHandle.nullDevice
        launcher.standardOutput = FileHandle.nullDevice
        launcher.terminationHandler = { _ in
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }
        do {
            try launcher.run()
            relaunch = launcher
        } catch {
            NSApp.presentError(error)
        }
    }

    private func makeView(_ config: WKWebViewConfiguration? = nil) -> WKWebView {
        let configuration = config ?? WKWebViewConfiguration()
        if config == nil {
            configuration.applicationNameForUserAgent = "SaturnDesktop/1"
            shortcuts.install(in: configuration.userContentController)
            installHealth(in: configuration.userContentController)
        }
        let view = WKWebView(frame: .zero, configuration: configuration)
        view.navigationDelegate = self
        view.uiDelegate = self
        return view
    }

    @discardableResult private func show(_ view: WKWebView) -> WKWebView {
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1200, height: 800),
                              styleMask: [.titled, .closable, .miniaturizable, .resizable],
                              backing: .buffered, defer: false)
        window.title = github.contains(view) ? "Saturn – GitHub" : "Saturn"
        windows.append(window)
        window.delegate = self
        window.isReleasedWhenClosed = false
        window.isRestorable = false
        window.contentView = view
        monitors[view] = WindowHealth(view, session: session)
        window.center()
        nextPoint = window.cascadeTopLeft(from: nextPoint)
        focus(window)
        return view
    }

    private func focus(_ window: NSWindow) {
        NSApp.activate()
        if !NSApp.isActive { window.orderFrontRegardless() }
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(window.contentView)
    }

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping (Bool) -> Void) {
        guard frame.isMainFrame, let window = webView.window else { return completionHandler(false) }
        let alert = NSAlert()
        alert.messageText = message
        alert.addButton(withTitle: "OK")
        alert.addButton(withTitle: "Cancel")
        alert.beginSheetModal(for: window) { completionHandler($0 == .alertFirstButtonReturn) }
    }

    func webView(_ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters,
                 initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping ([URL]?) -> Void) {
        guard frame.isMainFrame, let window = webView.window else { return completionHandler(nil) }
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = parameters.allowsMultipleSelection
        panel.canChooseDirectories = parameters.allowsDirectories
        panel.beginSheetModal(for: window) { completionHandler($0 == .OK ? panel.urls : nil) }
    }

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                 for action: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        guard action.sourceFrame.isMainFrame, !github.contains(webView) else { return nil }
        // window.open needs a non-null handle for OAuth polling to start.
        let popup = makeView(configuration)
        popups.insert(popup)
        return popup
    }

    private func allowsFrame(_ url: URL, in view: WKWebView) -> Bool {
        if session.web(url) { return true }
        guard url.absoluteString == "about:srcdoc", let source = view.url else { return false }
        return session.local(source)
    }

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
        guard let url = action.request.url else { return decisionHandler(.cancel) }
        if github.contains(webView) {
            let allowed = action.targetFrame != nil && session.allowsGitHub(url)
            return decisionHandler(allowed ? .allow : .cancel)
        }
        if action.targetFrame?.isMainFrame == false {
            return decisionHandler(allowsFrame(url, in: webView) ? .allow : .cancel)
        }
        guard action.sourceFrame.isMainFrame else { return decisionHandler(.cancel) }
        if session.startsMCPOAuth(url) {
            if action.navigationType == .linkActivated, let source = webView.url, session.canvasPage(source) {
                openBrowser(url)
            }
            return decisionHandler(.cancel)
        }
        if session.localBlob(url) {
            return decisionHandler(action.shouldPerformDownload ? .download : .cancel)
        }
        if action.targetFrame == nil {
            return decisionHandler(session.web(url) ? .allow : .cancel)
        }
        // GitHub requires a form POST and a callback bound to WebKit cookies.
        if session.startsGitHub(url) {
            guard action.request.httpMethod == "GET" else { return decisionHandler(.cancel) }
            popups.remove(webView)
            let popup = makeView()
            github.add(popup)
            show(popup).load(action.request)
            return decisionHandler(.cancel)
        }
        if !session.local(url) {
            popups.remove(webView)
            if session.web(url),
               !url.absoluteString.contains("operator=") {
                NSWorkspace.shared.open(url)
            }
            return decisionHandler(.cancel)
        }
        decisionHandler(action.shouldPerformDownload ? .download : .allow)
    }

    func webView(_ webView: WKWebView, decidePolicyFor response: WKNavigationResponse,
                 decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void) {
        guard let url = response.response.url else { return decisionHandler(.cancel) }
        if github.contains(webView) {
            return decisionHandler(session.allowsGitHub(url) ? .allow : .cancel)
        }
        if !response.isForMainFrame {
            return decisionHandler(allowsFrame(url, in: webView) ? .allow : .cancel)
        }
        if session.localBlob(url) { return decisionHandler(.download) }
        guard session.local(url) else { return decisionHandler(.cancel) }
        decisionHandler(response.canShowMIMEType ? .allow : .download)
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        monitors[webView]?.navigating(navigation)
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        monitors[webView]?.terminated()
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        if github.contains(webView), let url = webView.url, session.local(url), url.path == "/" {
            github.remove(webView)
            webView.window?.title = "Saturn"
        }
        if popups.remove(webView) != nil { show(webView) }
        monitors[webView]?.commit()
        if let window = webView.window { shortcuts.didCommit(in: window) }
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        monitors[webView]?.failed(navigation)
        popups.remove(webView)
    }

    func webViewDidClose(_ webView: WKWebView) {
        popups.remove(webView)
        webView.window?.close()
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        popups.remove(webView)
        download.delegate = self
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        popups.remove(webView)
        download.delegate = self
    }

    func download(_ download: WKDownload, decideDestinationUsing response: URLResponse,
                  suggestedFilename: String, completionHandler: @escaping (URL?) -> Void) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = suggestedFilename
        saving(true)
        panel.begin { result in
            self.saving(false)
            completionHandler(result == .OK ? panel.url : nil)
        }
    }
}

let dist = Bundle.main.bundleURL.deletingLastPathComponent().deletingLastPathComponent()
let launcherURL: URL = {
    let parent = Bundle.main.bundleURL.deletingLastPathComponent()
    let adjacent = dist.appendingPathComponent("bin/saturn")
    if parent.lastPathComponent == "libexec", FileManager.default.isExecutableFile(atPath: adjacent.path) {
        return adjacent
    }
    // The installer's copy in ~/Applications has no launcher beside it.
    return URL(fileURLWithPath: NSHomeDirectory())
        .appendingPathComponent(".local/share/saturn-selfhost/app/bin/saturn")
}()
// No terminal shows the launcher's errors: it raises an alert instead.
setenv("SATURN_FROM_APP", "1", 1)
if !CommandLine.arguments.dropFirst().contains("--window") {
    launcherURL.path.withCString { path in
        var args: [UnsafeMutablePointer<CChar>?] = [UnsafeMutablePointer(mutating: path), nil]
        _ = execv(path, &args)
    }
    let reason = String(cString: strerror(errno))
    MainActor.assumeIsolated {
        NSApplication.shared.setActivationPolicy(.regular)
        NSApp.activate()
        let alert = NSAlert()
        alert.messageText = "Saturn could not start"
        alert.informativeText = "\(launcherURL.path): \(reason). Install Saturn again."
        alert.runModal()
    }
    exit(1)
}
guard let session = Session(readLine() ?? "") else { exit(2) }
// Only a focus signal crosses processes. Keep the bootstrap on the launch pipe.
let name = "com.zer0dot.saturn.focus.\(getuid()).\(session.origin.port!)"
let focus: CFMessagePortCallBack = { _, _, _, _ in
    DispatchQueue.main.async {
        if let saturn = NSApp.delegate as? Saturn, !saturn.windows.isEmpty {
            _ = saturn.applicationShouldHandleReopen(NSApp, hasVisibleWindows: true)
        }
    }
    return nil
}
guard let port = CFMessagePortCreateLocal(nil, name as CFString, focus, nil, nil) else {
    guard let peer = CFMessagePortCreateRemote(nil, name as CFString),
          CFMessagePortSendRequest(peer, 1, nil, 1, 0, nil, nil) == kCFMessagePortSuccess else { exit(1) }
    FileHandle.standardOutput.write(Data("READY\n".utf8))
    exit(0)
}
CFMessagePortSetDispatchQueue(port, .main)
MainActor.assumeIsolated {
    let app = NSApplication.shared
    let delegate = Saturn(session: session, focusPort: port)
    app.delegate = delegate
    app.setActivationPolicy(.regular)
    withExtendedLifetime(delegate) { app.run() }
}
