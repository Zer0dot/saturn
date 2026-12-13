import AppKit
import WebKit

private struct Chord: Decodable {
    let key: String
    let ctrl, shift, alt: Bool

    // Translate KeyboardEvent.key names to AppKit menu equivalents.
    var equivalent: String {
        switch key {
        case "Enter": return "\r"
        case "Tab": return "\t"
        case "Backspace": return "\u{7f}"
        case "Escape": return "\u{1b}"
        case "ArrowUp": return "\u{f700}"
        case "ArrowDown": return "\u{f701}"
        case "ArrowLeft": return "\u{f702}"
        case "ArrowRight": return "\u{f703}"
        case "Delete": return "\u{f728}"
        case "Home": return "\u{f729}"
        case "End": return "\u{f72b}"
        case "PageUp": return "\u{f72c}"
        case "PageDown": return "\u{f72d}"
        default:
            if key.first == "F", let n = Int(key.dropFirst()), (1...35).contains(n) {
                return String(UnicodeScalar(0xf703 + n)!)
            }
            return key.unicodeScalars.count == 1 ? key : ""
        }
    }

    @MainActor func apply(to item: NSMenuItem, capture: Bool, editing: Bool) {
        item.keyEquivalent = capture || (editing && !ctrl) ? "" : equivalent
        var flags = NSEvent.ModifierFlags()
        if ctrl { flags.insert(.command) }
        if shift { flags.insert(.shift) }
        if alt { flags.insert(.option) }
        item.keyEquivalentModifierMask = flags
    }

    @MainActor func matches(_ event: NSEvent, editing: Bool) -> Bool {
        let flags = event.modifierFlags
        guard (!editing || ctrl), ctrl == !flags.intersection([.command, .control]).isEmpty,
              shift == flags.contains(.shift), alt == flags.contains(.option) else { return false }
        // Strip Control's ASCII control codes, preserving Shift/Option punctuation.
        var text = (alt ? event.characters(byApplyingModifiers: flags.subtracting([.command, .control])) : nil)
            ?? event.charactersIgnoringModifiers ?? ""
        if text.count == 1, let letter = text.first, letter.isASCII && letter.isLetter {
            text = text.lowercased()
        }
        return !text.isEmpty && text == equivalent
    }
}

@MainActor
final class WindowShortcuts: NSObject, WKScriptMessageHandler {
    let newItem = NSMenuItem(title: "New Window", action: #selector(Saturn.newWindow), keyEquivalent: "t")
    let closeItem = NSMenuItem(title: "Close Window", action: #selector(NSWindow.performClose(_:)), keyEquivalent: "w")
    private let origin: URL
    private let capturing = NSHashTable<NSWindow>.weakObjects()
    private let plainKeysAllowed = NSHashTable<NSWindow>.weakObjects()
    private var new = Chord(key: "t", ctrl: true, shift: false, alt: false)
    private var close = Chord(key: "w", ctrl: true, shift: false, alt: false)

    init(origin: URL) { self.origin = origin }

    // Isolated-world settings mirror only. Pages cannot issue window commands.
    func install(in controller: WKUserContentController) {
        let source = """
        (() => {
            if (location.origin !== '\(origin)' || (location.pathname !== '/' && !/^[/]c[/][A-Za-z0-9_-]+[/]?$/.test(location.pathname))) return;
            const root = document.documentElement;
            const state = () => {
                const el = document.activeElement;
                window.webkit.messageHandlers.shortcuts.postMessage({
                    capture: root.hasAttribute('data-saturn-key-capture'),
                    editing: !!(el?.isContentEditable || el?.matches('input,textarea,select,iframe'))
                });
            };
            const sync = () => {
                let map = root.getAttribute('data-saturn-keymap');
                if (map == null) {
                    try { map = localStorage.getItem('saturn_settings_keymap'); } catch {}
                }
                window.webkit.messageHandlers.shortcuts.postMessage(map || '{}');
                state();
            };
            new MutationObserver(state).observe(root, {attributeFilter: ['data-saturn-key-capture']});
            new MutationObserver(sync).observe(root, {
                attributeFilter: ['data-saturn-keymap']
            });
            addEventListener('focusin', state, true);
            addEventListener('focusout', state, true);
            addEventListener('pageshow', sync);
            sync();
        })();
        """
        controller.add(self, contentWorld: .defaultClient, name: "shortcuts")
        controller.addUserScript(WKUserScript(source: source, injectionTime: .atDocumentEnd,
                                               forMainFrameOnly: true, in: .defaultClient))
    }

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        let frame = message.frameInfo
        guard frame.isMainFrame, frame.securityOrigin.protocol == origin.scheme,
              frame.securityOrigin.host == origin.host, frame.securityOrigin.port == origin.port,
              let window = message.webView?.window else { return }
        if let raw = message.body as? String {
            let map = try? JSONDecoder().decode([String: Chord].self, from: Data(raw.utf8))
            new = map?["NewWindow"] ?? Chord(key: "t", ctrl: true, shift: false, alt: false)
            close = map?["CloseWindow"] ?? Chord(key: "w", ctrl: true, shift: false, alt: false)
        } else if let state = message.body as? [String: Bool] {
            if state["capture"] == true { capturing.add(window) } else { capturing.remove(window) }
            if state["editing"] == false { plainKeysAllowed.add(window) } else { plainKeysAllowed.remove(window) }
        }
        refresh(NSApp.keyWindow ?? window)
    }

    // Treat unreported pages (notably GitHub login) as editable until the canvas reports focus.
    func didCommit(in window: NSWindow) {
        plainKeysAllowed.remove(window)
        capturing.remove(window)
        refresh(NSApp.keyWindow ?? window)
    }

    func refresh(_ window: NSWindow?) {
        let capture = window.map { capturing.contains($0) } ?? false
        let editable = window.map { !plainKeysAllowed.contains($0) } ?? true
        new.apply(to: newItem, capture: capture, editing: editable)
        close.apply(to: closeItem, capture: capture, editing: editable)
    }

    func handle(_ event: NSEvent, in window: NSWindow, app: Saturn) -> Bool {
        guard !capturing.contains(window) else { return false }
        if new.matches(event, editing: !plainKeysAllowed.contains(window)) {
            if !event.isARepeat { app.newWindow() }
        } else if close.matches(event, editing: !plainKeysAllowed.contains(window)) {
            if !event.isARepeat { window.performClose(nil) }
        } else { return false }
        return true
    }
}
