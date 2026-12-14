import Foundation

final class Session {
    let origin: URL
    var bootstrap: URL?

    init?(_ line: String) {
        guard let url = URL(string: line), let port = url.port, (1...65535).contains(port),
              let fragment = url.fragment, fragment.hasPrefix("operator="),
              let base = URL(string: "http://localhost:\(port)"),
              line == "\(base)#\(fragment)" else { return nil }
        let token = fragment.dropFirst("operator=".count)
        guard (32...1024).contains(token.utf8.count), token.allSatisfy({
            $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "_" || $0 == "-")
        }) else { return nil }
        origin = base
        bootstrap = url
    }

    func local(_ url: URL) -> Bool {
        url.scheme == origin.scheme && url.host == origin.host && url.port == origin.port
            && url.user == nil && url.password == nil
    }

    func web(_ url: URL) -> Bool {
        (url.scheme == "http" || url.scheme == "https") && url.user == nil && url.password == nil
    }

    func localBlob(_ url: URL) -> Bool {
        url.absoluteString.hasPrefix("blob:\(origin)/")
    }

    func canvasPage(_ url: URL) -> Bool {
        local(url) && (url.path.isEmpty || url.path.range(
            of: #"^/(c/[A-Za-z0-9_-]{1,64}/?)?\z"#, options: .regularExpression) != nil)
    }

    func startsMCPOAuth(_ url: URL) -> Bool {
        let base = origin.absoluteString
        guard url.absoluteString.hasPrefix(base) else { return false }
        return String(url.absoluteString.dropFirst(base.count)).range(
            of: #"^/(c/[A-Za-z0-9_-]{1,64}/)?api/v1/mcp/oauth/launch#[0-9a-f]{64}\z"#,
            options: .regularExpression) != nil
    }

    func startsGitHub(_ url: URL) -> Bool {
        local(url) && ["/api/v1/auth/github/start", "/api/v1/auth/github/app/new"].contains(url.path)
    }

    func allowsGitHub(_ url: URL) -> Bool {
        if local(url) {
            return startsGitHub(url) || ["/api/v1/auth/github/callback", "/api/v1/auth/github/app/callback", "/", ""].contains(url.path)
        }
        return url.scheme == "https" && url.host == "github.com" && (url.port == nil || url.port == 443)
            && url.user == nil && url.password == nil
    }
}
