import SwiftUI
import WebKit
import os

/// The whole app: the bundled web app in a WKWebView, with Bluetooth
/// (BLEBridge), logger HTTP (AppScheme) and downloads (share sheet) native.
struct WebScreen: UIViewControllerRepresentable {
    func makeUIViewController(context: Context) -> WebViewController { WebViewController() }
    func updateUIViewController(_ vc: WebViewController, context: Context) {}
}

final class WebViewController: UIViewController, WKNavigationDelegate, WKUIDelegate, WKDownloadDelegate {
    private let scheme = AppScheme()
    private let ble = BLEBridge()
    private var webView: WKWebView!
    private var downloads: [ObjectIdentifier: URL] = [:]

    override func loadView() {
        let config = WKWebViewConfiguration()
        config.setURLSchemeHandler(scheme, forURLScheme: AppScheme.scheme)
        config.websiteDataStore = .default()  // IndexedDB keeps DBCs, profiles, workbooks

        let ucc = config.userContentController
        if let url = Bundle.main.url(forResource: "bridge", withExtension: "js"), let js = try? String(contentsOf: url, encoding: .utf8) {
            ucc.addUserScript(WKUserScript(source: js, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        }
        ucc.addScriptMessageHandler(ble, contentWorld: .page, name: "ble")
        ucc.add(PageLog(), name: "log")

        webView = WKWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = self
        webView.uiDelegate = self
        webView.isInspectable = true  // Safari → Develop → <iPhone> for the console
        webView.allowsBackForwardNavigationGestures = false
        webView.scrollView.contentInsetAdjustmentBehavior = .never  // the page pads with env(safe-area-inset-*)
        webView.isOpaque = false
        webView.backgroundColor = UIColor(named: "LaunchBackground")
        webView.underPageBackgroundColor = UIColor(named: "LaunchBackground")
        ble.webView = webView
        view = webView
        // the files are in the bundle: drop WebKit's HTTP caches so an app update
        // never runs yesterday's JS (IndexedDB and local storage are kept)
        let caches: Set<String> = [WKWebsiteDataTypeDiskCache, WKWebsiteDataTypeMemoryCache, WKWebsiteDataTypeFetchCache]
        config.websiteDataStore.removeData(ofTypes: caches, modifiedSince: .distantPast) { [weak self] in
            self?.webView.load(URLRequest(url: AppScheme.start))
        }
    }

    // MARK: navigation

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        ble.reset()
    }

    #if DEBUG
    /// Development only: CANLOG_TEST=<js> (simctl launch with SIMCTL_CHILD_CANLOG_TEST)
    /// runs an async script after load and logs its result.
    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        guard let js = ProcessInfo.processInfo.environment["CANLOG_TEST"] else { return }
        webView.callAsyncJavaScript(js, arguments: [:], in: nil, in: .page) { r in
            Logger(subsystem: Bundle.main.bundleIdentifier ?? "", category: "test").error("TEST RESULT: \(String(describing: r), privacy: .public)")
        }
    }
    #endif

    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
        if action.shouldPerformDownload {
            decisionHandler(.download)
            return
        }
        guard let url = action.request.url else { return decisionHandler(.cancel) }
        switch url.scheme {
        case AppScheme.scheme, "blob", "about", "data":
            decisionHandler(.allow)
        default:
            // links out (docs, GitHub) open in Safari
            if action.targetFrame?.isMainFrame ?? true { UIApplication.shared.open(url) }
            decisionHandler(.cancel)
        }
    }

    func webView(_ webView: WKWebView, decidePolicyFor response: WKNavigationResponse,
                 decisionHandler: @escaping (WKNavigationResponsePolicy) -> Void) {
        decisionHandler(response.canShowMIMEType ? .allow : .download)
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        Logger(subsystem: Bundle.main.bundleIdentifier ?? "canlogger", category: "page").error("web content process terminated: reloading")
        webView.reload()
    }

    // window.open / target=_blank
    func webView(_ webView: WKWebView, createWebViewWith config: WKWebViewConfiguration, for action: WKNavigationAction,
                 windowFeatures: WKWindowFeatures) -> WKWebView? {
        if let url = action.request.url, url.scheme != AppScheme.scheme { UIApplication.shared.open(url) }
        return nil
    }

    // MARK: downloads -> share sheet

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        download.delegate = self
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        download.delegate = self
    }

    func download(_ download: WKDownload, decideDestinationUsing response: URLResponse, suggestedFilename: String,
                  completionHandler: @escaping (URL?) -> Void) {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("downloads/\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let url = dir.appendingPathComponent(suggestedFilename.isEmpty ? "download" : suggestedFilename)
        downloads[ObjectIdentifier(download)] = url
        completionHandler(url)
    }

    func downloadDidFinish(_ download: WKDownload) {
        guard let url = downloads.removeValue(forKey: ObjectIdentifier(download)) else { return }
        let share = UIActivityViewController(activityItems: [url], applicationActivities: nil)
        share.popoverPresentationController?.sourceView = view
        share.popoverPresentationController?.sourceRect = CGRect(x: view.bounds.midX, y: view.bounds.midY, width: 1, height: 1)
        share.completionWithItemsHandler = { _, _, _, _ in try? FileManager.default.removeItem(at: url.deletingLastPathComponent()) }
        var top: UIViewController = self
        while let next = top.presentedViewController { top = next }
        top.present(share, animated: true)
    }

    func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
        downloads.removeValue(forKey: ObjectIdentifier(download))
        let alert = UIAlertController(title: "Download failed", message: error.localizedDescription, preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: "OK", style: .default))
        present(alert, animated: true)
    }

    // MARK: alert / confirm / prompt (in case the page uses them)

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String, initiatedByFrame frame: WKFrameInfo,
                 completionHandler: @escaping () -> Void) {
        let a = UIAlertController(title: nil, message: message, preferredStyle: .alert)
        a.addAction(UIAlertAction(title: "OK", style: .default) { _ in completionHandler() })
        present(a, animated: true)
    }

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String, initiatedByFrame frame: WKFrameInfo,
                 completionHandler: @escaping (Bool) -> Void) {
        let a = UIAlertController(title: nil, message: message, preferredStyle: .alert)
        a.addAction(UIAlertAction(title: "Cancel", style: .cancel) { _ in completionHandler(false) })
        a.addAction(UIAlertAction(title: "OK", style: .default) { _ in completionHandler(true) })
        present(a, animated: true)
    }
}

/// console.warn/error and uncaught errors from the page (see bridge.js).
final class PageLog: NSObject, WKScriptMessageHandler {
    private let log = Logger(subsystem: Bundle.main.bundleIdentifier ?? "canlogger", category: "page")
    func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage) {
        log.error("\(String(describing: message.body), privacy: .public)")
    }
}
