import Foundation
import WebKit

/// Serves the bundled web app at canlog://app/ and forwards
/// canlog://app/__logger/<host[:port]>/<path> to http://<host>/<path>.
///
/// The page and the logger API then share one origin: no CORS, no mixed
/// content, and URLSession reaches the hotspot (ATS allows local networking).
/// Request bodies arrive base64 in `x-canlog-body` (see bridge.js); responses
/// are streamed through as they arrive, which the live frame stream needs.
final class AppScheme: NSObject, WKURLSchemeHandler, URLSessionDataDelegate {
    static let scheme = "canlog"
    static let start = URL(string: "canlog://app/index.html")!

    private let root = Bundle.main.resourceURL!.appendingPathComponent("web", isDirectory: true).standardizedFileURL
    private let proxyPrefix = "/__logger/"

    private lazy var session: URLSession = {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 15   // idle time between bytes, not the whole transfer
        c.requestCachePolicy = .reloadIgnoringLocalCacheData
        c.httpMaximumConnectionsPerHost = 6
        return URLSession(configuration: c, delegate: self, delegateQueue: .main)
    }()

    /// URLSession task id -> the WebKit task it answers
    private var tasks: [Int: Proxied] = [:]

    private final class Proxied {
        let scheme: WKURLSchemeTask
        var responded = false
        var stopped = false
        init(_ t: WKURLSchemeTask) { scheme = t }
    }

    // MARK: WKURLSchemeHandler

    func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
        guard let url = task.request.url else { return }
        if url.path.hasPrefix(proxyPrefix) {
            proxy(task, url)
        } else {
            serveFile(task, url)
        }
    }

    func webView(_ webView: WKWebView, stop task: WKURLSchemeTask) {
        for (id, p) in tasks where p.scheme === task {
            p.stopped = true
            tasks[id] = nil
            session.getAllTasks { all in all.first { $0.taskIdentifier == id }?.cancel() }
        }
    }

    // MARK: bundled files

    private func serveFile(_ task: WKURLSchemeTask, _ url: URL) {
        var path = url.path
        if path.isEmpty || path == "/" { path = "/index.html" }
        let file = root.appendingPathComponent(String(path.dropFirst())).standardizedFileURL
        guard file.path.hasPrefix(root.path + "/"), let data = try? Data(contentsOf: file) else {
            respond(task, url: url, status: 404, type: "text/plain", body: Data("not found".utf8))
            return
        }
        respond(task, url: url, status: 200, type: Self.mime(file.pathExtension), body: data)
    }

    private func respond(_ task: WKURLSchemeTask, url: URL, status: Int, type: String, body: Data) {
        let r = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1",
                                headerFields: ["Content-Type": type, "Content-Length": "\(body.count)", "Cache-Control": "no-store"])!
        task.didReceive(r)
        task.didReceive(body)
        task.didFinish()
    }

    private static func mime(_ ext: String) -> String {
        switch ext.lowercased() {
        case "html": "text/html; charset=utf-8"
        case "js", "mjs": "text/javascript; charset=utf-8"
        case "css": "text/css; charset=utf-8"
        case "wasm": "application/wasm"
        case "json": "application/json"
        case "webmanifest": "application/manifest+json"
        case "svg": "image/svg+xml"
        case "png": "image/png"
        case "txt", "license": "text/plain; charset=utf-8"
        default: "application/octet-stream"
        }
    }

    // MARK: logger proxy

    private func proxy(_ task: WKURLSchemeTask, _ url: URL) {
        let s = url.absoluteString
        guard let r = s.range(of: proxyPrefix), let target = URL(string: "http://" + s[r.upperBound...]) else {
            fail(task, url: url, message: "bad logger address")
            return
        }
        var req = URLRequest(url: target)
        req.httpMethod = task.request.httpMethod ?? "GET"
        for (k, v) in task.request.allHTTPHeaderFields ?? [:] {
            switch k.lowercased() {
            case "x-canlog-body": req.httpBody = Data(base64Encoded: v)
            case "origin", "referer", "user-agent", "accept-encoding", "host", "cookie": break
            default: req.setValue(v, forHTTPHeaderField: k)
            }
        }
        if req.httpBody == nil, let b = task.request.httpBody { req.httpBody = b }
        let dt = session.dataTask(with: req)
        tasks[dt.taskIdentifier] = Proxied(task)
        dt.resume()
    }

    /// A failure becomes a 502 with the app's usual JSON error, so the page
    /// shows why (logger.js reads `error`) instead of a bare "Load failed".
    private func fail(_ task: WKURLSchemeTask, url: URL, message: String) {
        let body = (try? JSONSerialization.data(withJSONObject: ["ok": false, "error": message])) ?? Data()
        respond(task, url: url, status: 502, type: "application/json", body: body)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
        guard let p = tasks[dataTask.taskIdentifier], !p.stopped, let url = p.scheme.request.url else {
            completionHandler(.cancel)
            return
        }
        let http = response as? HTTPURLResponse
        var headers: [String: String] = [:]
        for (k, v) in http?.allHeaderFields ?? [:] {
            guard let k = k as? String, let v = v as? String else { continue }
            // URLSession has already decoded any transfer/content encoding
            if ["content-encoding", "content-length", "transfer-encoding", "connection"].contains(k.lowercased()) { continue }
            headers[k] = v
        }
        let r = HTTPURLResponse(url: url, statusCode: http?.statusCode ?? 200, httpVersion: "HTTP/1.1", headerFields: headers)!
        p.responded = true
        p.scheme.didReceive(r)
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        guard let p = tasks[dataTask.taskIdentifier], !p.stopped else { return }
        p.scheme.didReceive(data)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        guard let p = tasks.removeValue(forKey: task.taskIdentifier), !p.stopped else { return }
        guard let error else {
            p.scheme.didFinish()
            return
        }
        if p.responded {
            p.scheme.didFailWithError(error)
        } else if let url = p.scheme.request.url {
            fail(p.scheme, url: url, message: Self.explain(error, host: task.originalRequest?.url?.host ?? "the logger"))
        }
    }

    private static func explain(_ error: Error, host: String) -> String {
        let ns = error as NSError
        let detail = "\(ns.userInfo)"
        if detail.contains("Local network prohibited") {
            return "Local network access is off for CAN Logger: allow it in Settings → Apps → CAN Logger (or Privacy & Security → Local Network)."
        }
        switch (error as? URLError)?.code {
        case .timedOut?: return "\(host) did not answer. Join the logger's Wi-Fi (ET-18)."
        case .notConnectedToInternet?, .cannotConnectToHost?, .cannotFindHost?, .networkConnectionLost?:
            return "Cannot reach \(host): \(error.localizedDescription) Join the logger's Wi-Fi (ET-18)."
        default: return "Cannot reach \(host): \(error.localizedDescription)"
        }
    }
}
