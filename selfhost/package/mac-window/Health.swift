import AppKit
import WebKit

private func wireValue(_ body: Any?) -> String? {
    guard let value = body as? NSString, value.length <= 256 else { return nil }
    let text = value as String
    return text.utf8.allSatisfy { (32...126).contains($0) } ? text : nil
}

extension Saturn: WKScriptMessageHandler {
    func installHealth(in controller: WKUserContentController) {
        guard let source = health_script(session.origin.absoluteString) else { return }
        defer { free(source) }
        controller.add(self, contentWorld: .defaultClient, name: "saturnHealth")
        controller.addUserScript(WKUserScript(source: String(cString: source), injectionTime: .atDocumentStart,
                                               forMainFrameOnly: true, in: .defaultClient))
    }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        let frame = message.frameInfo, origin = frame.securityOrigin
        guard frame.isMainFrame, origin.protocol == session.origin.scheme,
              origin.host == session.origin.host, (origin.port == 0 ? 80 : origin.port) == session.origin.port,
              let view = message.webView, let monitor = monitors[view],
              let value = wireValue(message.body) else { return }
        monitor.receive(value)
    }

    func startHealthChecks() {
        let timer = Timer(timeInterval: 1, target: self, selector: #selector(checkHealth), userInfo: nil, repeats: true)
        RunLoop.main.add(timer, forMode: .common)
        for name in [NSApplication.willResignActiveNotification, NSApplication.willHideNotification,
                     NSWindow.willBeginSheetNotification, NSWindow.willMiniaturizeNotification] {
            NotificationCenter.default.addObserver(self, selector: #selector(pauseHealth), name: name, object: nil)
        }
        for name in [NSWorkspace.willSleepNotification, NSWorkspace.didWakeNotification,
                     NSWorkspace.screensDidSleepNotification, NSWorkspace.screensDidWakeNotification] {
            NSWorkspace.shared.notificationCenter.addObserver(self, selector: #selector(powerChanged), name: name, object: nil)
        }
    }

    @objc private func powerChanged(_ notification: Notification) {
        WindowHealth.sleeping = notification.name == NSWorkspace.willSleepNotification
            || notification.name == NSWorkspace.screensDidSleepNotification
        pauseHealth(notification)
    }

    func saving(_ started: Bool) {
        WindowHealth.savePanels += started ? 1 : -1
        if started {
            for monitor in monitors.values { monitor.tick(paused: true) }
        }
    }

    @objc private func pauseHealth(_ notification: Notification) {
        if let window = notification.object as? NSWindow {
            if let view = window.contentView as? WKWebView { monitors[view]?.tick(paused: true) }
        } else {
            for monitor in monitors.values { monitor.tick(paused: true) }
        }
    }

    @objc private func checkHealth(_ timer: Timer) {
        for monitor in monitors.values { monitor.tick() }
    }

    func windowDidChangeOcclusionState(_ notification: Notification) {
        guard let window = notification.object as? NSWindow, let view = window.contentView as? WKWebView else { return }
        monitors[view]?.tick()
    }
}

@MainActor
final class WindowHealth: NSObject {
    fileprivate static var sleeping = false
    fileprivate static var savePanels = 0
    private let state: OpaquePointer
    private weak var view: WKWebView?
    private let session: Session
    private var epoch: UInt64 = 0
    private var navigation: WKNavigation?
    private var banner: NSTitlebarAccessoryViewController?
    private var now: TimeInterval { ProcessInfo.processInfo.systemUptime }

    #if SMOKE
    static let pasteboard = NSPasteboard.withUniqueName()
    #else
    static let pasteboard = NSPasteboard.general
    #endif

    init?(_ view: WKWebView, session: Session) {
        #if SMOKE
        let base = dist
        #else
        let base = URL.applicationSupportDirectory.appending(path: "com.zer0dot.saturn")
        #endif
        let profile = base.appending(path: String(session.origin.port!))
        try? FileManager.default.createDirectory(at: profile, withIntermediateDirectories: true,
                                                 attributes: [.posixPermissions: 0o700])
        guard let state = health_new(profile.path) else { return nil }
        self.state = state
        self.view = view
        self.session = session
    }

    deinit { health_free(state) }

    private var canvas: Bool {
        guard let url = view?.url, session.local(url) else { return false }
        let path = url.path(percentEncoded: true)
        return path.isEmpty || path.range(of: #"^/(c/[A-Za-z0-9_-]{1,64}/?)?\z"#, options: .regularExpression) != nil
    }

    func navigating(_ navigation: WKNavigation?) {
        self.navigation = navigation
        tick(paused: true)
    }

    func failed(_ navigation: WKNavigation?) {
        if self.navigation === navigation { self.navigation = nil }
    }

    func commit() {
        navigation = nil
        epoch = health_commit(state, canvas)
        tick()
    }

    func terminated() {
        guard epoch != 0 else { return }
        health_terminated(state, now)
        refresh()
    }

    private var foreground: Bool {
        guard !Self.sleeping, Self.savePanels == 0, navigation == nil, canvas, let window = view?.window else { return false }
        return NSApp.isActive && !NSApp.isHidden && NSApp.modalWindow == nil && window.attachedSheet == nil
            && window.isVisible && !window.isMiniaturized && window.occlusionState.contains(.visible)
    }

    func tick(paused: Bool = false) {
        defer { refresh() }
        guard epoch != 0, let view, let script = health_tick(state, now, !paused && foreground) else { return }
        view.evaluateJavaScript(String(cString: script), in: nil, in: .defaultClient) { [weak self, epoch] result in
            guard let self, self.epoch == epoch else { return }
            if !self.foreground { self.tick(paused: true) }
            let reply = wireValue(try? result.get()) ?? ""
            health_reply(self.state, epoch, self.now, reply)
            self.refresh()
        }
    }

    func receive(_ message: String) {
        guard navigation == nil, canvas, epoch != 0 else { return }
        if health_message(state, now, message) { copyReport() }
        refresh()
    }

    private func refresh() {
        guard let window = view?.window else { return }
        let warning = health_warning(state)
        guard warning != (banner != nil) else { return }
        if !warning {
            let previous = banner
            banner = nil
            previous?.removeFromParent()
            return
        }
        let accessory = NSTitlebarAccessoryViewController()
        let stack = NSStackView(views: [
            NSTextField(labelWithString: "Canvas not responding"),
            NSButton(title: "Copy diagnostics", target: self, action: #selector(copyReport)),
            NSButton(title: "Reload…", target: self, action: #selector(confirmReload))
        ])
        stack.frame = NSRect(x: 0, y: 0, width: window.frame.width, height: 36)
        stack.autoresizingMask = [.width]
        stack.distribution = .gravityAreas
        stack.edgeInsets = NSEdgeInsets(top: 0, left: 12, bottom: 0, right: 12)
        accessory.view = stack
        banner = accessory
        window.addTitlebarAccessoryViewController(accessory)
    }

    @objc private func copyReport() {
        guard let report = health_copy(state) else { return }
        defer { free(report) }
        Self.pasteboard.clearContents()
        Self.pasteboard.setString(String(cString: report), forType: .string)
    }

    @objc private func confirmReload() {
        guard let window = view?.window, window.attachedSheet == nil else { return }
        let alert = NSAlert()
        alert.messageText = "Reload this canvas?"
        alert.informativeText = "Unsaved drafts may be lost."
        alert.addButton(withTitle: "Cancel")
        alert.addButton(withTitle: "Reload")
        alert.beginSheetModal(for: window) { [weak self, epoch] response in
            guard response == .alertSecondButtonReturn, let self, self.epoch == epoch,
                  self.navigation == nil else { return }
            self.view?.reload()
        }
    }
}
