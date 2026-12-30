import AppKit
import WebKit

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("webkit-shot: \(message)\n".utf8))
    exit(1)
}

let usage = "Usage: swift webkit-shot.swift URL OUTPUT.png [WIDTH,HEIGHT]"
let arguments = Array(CommandLine.arguments.dropFirst())
if arguments == ["--help"] {
    print(usage)
    exit(0)
}
guard (2...3).contains(arguments.count) else { fail(usage) }

guard let url = URL(string: arguments[0]), let scheme = url.scheme,
      ["http", "https", "file"].contains(scheme.lowercased()) else {
    fail("expected an HTTP(S) or file URL")
}
let dimensions = (arguments.count == 3 ? arguments[2] : "1280,900")
    .split(separator: ",", omittingEmptySubsequences: false)
guard dimensions.count == 2, let width = Int(dimensions[0]), let height = Int(dimensions[1]),
      (1...8192).contains(width), (1...8192).contains(height) else {
    fail("window size must be WIDTH,HEIGHT, each between 1 and 8192")
}

let files = FileManager.default
let workspace = URL(fileURLWithPath: ProcessInfo.processInfo.environment["MACRUN_WORKSPACE"] ?? files.currentDirectoryPath)
    .resolvingSymlinksInPath().standardizedFileURL
func isInWorkspace(_ path: URL) -> Bool {
    path.pathComponents.starts(with: workspace.pathComponents)
}

let requestedOutput = URL(fileURLWithPath: arguments[1])
let outputDirectory = requestedOutput.deletingLastPathComponent().resolvingSymlinksInPath().standardizedFileURL
guard isInWorkspace(outputDirectory) else { fail("output must be inside the task directory") }
let output = outputDirectory.appendingPathComponent(requestedOutput.lastPathComponent)
if let type = (try? files.attributesOfItem(atPath: output.path))?[.type] as? FileAttributeType,
   type != .typeRegular {
    fail("output must be a regular file path")
}

@MainActor
final class Capture: NSObject, WKNavigationDelegate {
    private let view: WKWebView
    private let output: URL

    init(width: Int, height: Int, output: URL) {
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = .nonPersistent()
        // A hidden view may suspend animation frames even after didFinish.
        // Give hidden documents a timer fallback, preserving cancellation.
        let frames = """
        (() => {
          const request = window.requestAnimationFrame.bind(window);
          const cancel = window.cancelAnimationFrame.bind(window);
          const pending = new Map();
          window.requestAnimationFrame = callback => {
            if (!document.hidden || typeof callback !== "function") return request(callback);
            const deliver = timestamp => {
              if (!pending.has(id)) return;
              window.cancelAnimationFrame(id);
              callback(timestamp);
            };
            const id = request(deliver);
            pending.set(id, setTimeout(() => deliver(performance.now()), 32));
            return id;
          };
          window.cancelAnimationFrame = id => {
            if (pending.has(id)) {
              clearTimeout(pending.get(id));
              pending.delete(id);
            }
            cancel(id);
          };
        })();
        """
        configuration.userContentController.addUserScript(WKUserScript(
            source: frames, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        view = WKWebView(frame: CGRect(x: 0, y: 0, width: width, height: height), configuration: configuration)
        self.output = output
        super.init()
        view.navigationDelegate = self
    }

    func start(_ url: URL) {
        if url.isFileURL {
            let file = url.resolvingSymlinksInPath().standardizedFileURL
            guard isInWorkspace(file) else { fail("local HTML must be inside the task directory") }
            // Resolve the path for access checks without dropping the page route.
            guard let input = URLComponents(url: url, resolvingAgainstBaseURL: false),
                  var target = URLComponents(url: file, resolvingAgainstBaseURL: false) else {
                fail("invalid local URL")
            }
            target.percentEncodedQuery = input.percentEncodedQuery
            target.percentEncodedFragment = input.percentEncodedFragment
            guard let page = target.url else { fail("invalid local URL") }
            view.loadFileURL(page, allowingReadAccessTo: file.deletingLastPathComponent())
        } else {
            view.load(URLRequest(url: url, timeoutInterval: 25))
        }
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        webView.callAsyncJavaScript("""
            await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
            await document.fonts.ready;
            """, arguments: [:], in: nil, in: .page) { result in
            if case .failure(let error) = result { fail(error.localizedDescription) }
            self.snapshot()
        }
    }

    private func snapshot() {
        view.takeSnapshot(with: nil) { image, error in
            if let error { fail(error.localizedDescription) }
            guard let tiff = image?.tiffRepresentation,
                  let png = NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:]) else {
                fail("WebKit did not produce a PNG")
            }
            do {
                try png.write(to: self.output, options: .atomic)
                print(self.output.path)
                exit(0)
            } catch {
                fail(error.localizedDescription)
            }
        }
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        fail(error.localizedDescription)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        fail(error.localizedDescription)
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        fail("WebKit content process terminated")
    }
}

MainActor.assumeIsolated {
    let app = NSApplication.shared
    app.setActivationPolicy(.prohibited)
    let capture = Capture(width: width, height: height, output: output)
    DispatchQueue.main.asyncAfter(deadline: .now() + 30) { fail("timed out waiting for the snapshot") }
    capture.start(url)
    withExtendedLifetime(capture) { app.run() }
}
