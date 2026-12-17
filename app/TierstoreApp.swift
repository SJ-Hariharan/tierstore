// Tierstore.app — a small native front end for the installed `tier` CLI and daemon.
//
// Menu bar: honest space summary (uploaded-still-local / quarantined / reclaimed are separate),
// cloud state labelled as cached or freshly checked, and read-only actions (check Drive now, scan,
// dry-run plan). The Dashboard window embeds the daemon's local UI (127.0.0.1 + bearer token).
// Nothing destructive runs from the menu: evict / reclaim / clean stay behind the dashboard's
// review-and-confirm screens or the CLI.

import AppKit
import SwiftUI
import WebKit

// MARK: - CLI bridge

enum Tier {
    static var binary: String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        for p in ["\(home)/.local/bin/tier", "/opt/homebrew/bin/tier", "/usr/local/bin/tier"] where FileManager.default.isExecutableFile(atPath: p) {
            return p
        }
        return "\(home)/.local/bin/tier"
    }

    struct Result { let status: Int32; let stdout: String; let stderr: String }

    static func run(_ args: [String], timeout: TimeInterval = 120) async -> Result {
        await withCheckedContinuation { cont in
            DispatchQueue.global(qos: .userInitiated).async {
                let p = Process()
                p.executableURL = URL(fileURLWithPath: binary)
                p.arguments = args
                var env = ProcessInfo.processInfo.environment
                // GUI apps get a minimal PATH; rclone lives in Homebrew.
                env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:" + (env["PATH"] ?? "")
                p.environment = env
                let out = Pipe(), err = Pipe()
                p.standardOutput = out
                p.standardError = err
                do { try p.run() } catch {
                    cont.resume(returning: Result(status: -1, stdout: "", stderr: "cannot run \(binary): \(error.localizedDescription)"))
                    return
                }
                let killer = DispatchWorkItem { if p.isRunning { p.terminate() } }
                DispatchQueue.global().asyncAfter(deadline: .now() + timeout, execute: killer)
                let o = out.fileHandleForReading.readDataToEndOfFile()
                let e = err.fileHandleForReading.readDataToEndOfFile()
                p.waitUntilExit()
                killer.cancel()
                cont.resume(returning: Result(status: p.terminationStatus, stdout: String(decoding: o, as: UTF8.self), stderr: String(decoding: e, as: UTF8.self)))
            }
        }
    }

    static func json(_ args: [String], timeout: TimeInterval = 120) async -> ([String: Any]?, String) {
        let r = await run(["--json"] + args, timeout: timeout)
        if let d = r.stdout.data(using: .utf8), let obj = try? JSONSerialization.jsonObject(with: d) as? [String: Any] {
            return (obj, r.stderr)
        }
        return (nil, r.stderr.isEmpty ? r.stdout : r.stderr)
    }
}

func bytes(_ v: Any?) -> String {
    guard let n = (v as? NSNumber)?.int64Value else { return "—" }
    return ByteCountFormatter.string(fromByteCount: n, countStyle: .file)
}

func ago(_ secs: Int) -> String {
    switch secs {
    case ..<90: return "\(secs)s ago"
    case ..<5400: return "\(secs / 60) min ago"
    case ..<172800: return "\(secs / 3600) h ago"
    default: return "\(secs / 86400) d ago"
    }
}

// MARK: - Model

@MainActor
final class Store: ObservableObject {
    @Published var diskFree = "—"
    @Published var uploadedLocal = "—"
    @Published var quarantined = "—"
    @Published var purgeableNow = "—"
    @Published var reclaimed = "—"
    @Published var cloud = "Cloud: unknown"
    @Published var cloudOK: Bool? = nil
    @Published var roots: [String] = []
    @Published var daemon = "Daemon: unknown"
    @Published var version = ""
    @Published var busy: String? = nil
    @Published var lastMessage: String? = nil
    @Published var uiURL: URL? = nil
    @Published var pendingApprovals = 0
    @Published var automationPaused = false
    @Published var reviewApprovals = false

    private var timer: Timer?

    init(autoRefresh: Bool = true) {
        guard autoRefresh else { return }
        Task { await refresh() }
        timer = Timer.scheduledTimer(withTimeInterval: 60, repeats: true) { [weak self] _ in
            Task { await self?.refresh() }
        }
    }

    func refresh() async {
        let (s, err) = await Tier.json(["status"], timeout: 60)
        guard let s else {
            daemon = "tier unavailable: \(err.prefix(120))"
            return
        }
        if let budgets = s["budgets"] as? [String: Any], let automation = budgets["automation"] as? [String: Any] {
            automationPaused = (automation["paused"] as? Bool) ?? false
        }
        let approvals = await Tier.run(["approvals", "--json"], timeout: 60)
        if approvals.status == 0, let data = approvals.stdout.data(using: .utf8), let rows = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            pendingApprovals = rows.filter { ($0["state"] as? String) == "pending" }.count
        }
        if let disk = s["disk"] as? [String: Any] { diskFree = bytes(disk["avail"]) }
        if let space = s["space"] as? [String: Any] {
            uploadedLocal = bytes(space["uploaded_still_local_bytes"])
            reclaimed = bytes(space["reclaimed_bytes"])
            if let q = space["quarantine"] as? [String: Any] {
                quarantined = "\(bytes(q["alloc_bytes"])) (\((q["items"] as? NSNumber)?.intValue ?? 0) items)"
                purgeableNow = bytes(q["purgeable_now_bytes"])
            }
        }
        if let c = s["cloud"] as? [String: Any] {
            let ok = (c["available"] as? Bool) ?? false
            cloudOK = ok
            let age = (c["age_s"] as? NSNumber)?.intValue
            let src = (c["source"] as? String) == "cached" ? "cached \(age.map(ago) ?? "")" : "checked just now"
            if ok {
                cloud = "Cloud: reachable, \(bytes(c["free"])) free (\(src))"
            } else {
                cloud = "Cloud: unreachable (\(src))"
            }
        }
        if let d = s["daemon"] as? [String: Any] {
            let running = (d["running"] as? Bool) ?? false
            let stale = (d["stale_build"] as? Bool) ?? false
            daemon = running ? (stale ? "Daemon: running an OLD build — run scripts/install.sh" : "Daemon: running \(d["version"] as? String ?? "")") : "Daemon: not running"
        }
        if let m = s["managed"] as? [String: Any], let r = m["roots"] as? [Any] {
            roots = r.compactMap { ($0 as? String) ?? (($0 as? [String: Any])?["path"] as? String) }
        }
    }

    func checkDriveNow() async {
        busy = "Checking Google Drive…"
        let (r, err) = await Tier.json(["doctor"], timeout: 120)
        busy = nil
        guard let r, let b = r["backend"] as? [String: Any] else {
            lastMessage = "doctor failed: \(err.prefix(200))"
            return
        }
        if let v = b["verified"] as? [String: Any], let ok = v["ok"] as? Bool {
            let ms = (v["elapsed_ms"] as? NSNumber)?.intValue ?? 0
            cloudOK = ok
            lastMessage = ok ? "Drive reachable and authorised (\(ms) ms). Ready: \(r["ready"] as? Bool ?? false)"
                : "Drive check FAILED: \(v["category"] as? String ?? "?") — \(String((v["message"] as? String ?? "").suffix(160)))"
        }
        await refresh()
    }

    func scan() async {
        busy = "Scanning managed folders (read-only)…"
        let r = await Tier.run(["scan"], timeout: 900)
        busy = nil
        lastMessage = r.status == 0 ? String(r.stdout.split(separator: "\n").last ?? "scan done") : "scan failed: \(r.stderr.prefix(200))"
        await refresh()
    }

    func plan() async {
        busy = "Building dry-run plan…"
        let r = await Tier.run(["plan"], timeout: 300)
        busy = nil
        lastMessage = r.status == 0 ? "Plan ready (dry run; nothing moved). Review it in the Dashboard." : "plan failed: \(r.stderr.prefix(200))"
    }

    func dashboardURL() async -> URL? {
        let r = await Tier.run(["ui", "--start"], timeout: 30)
        let line = r.stdout.split(separator: "\n").map(String.init).first { $0.hasPrefix("http") }
        uiURL = line.flatMap(URL.init(string:))
        if reviewApprovals, let base = uiURL, var components = URLComponents(url: base, resolvingAgainstBaseURL: false) {
            components.fragment = "approvals"
            uiURL = components.url
            reviewApprovals = false
        }
        if uiURL == nil { lastMessage = "dashboard unavailable: \(r.stderr.prefix(200))" }
        return uiURL
    }

    func toggleAutomation() async {
        let r = automationPaused
            ? await Tier.run(["resume"], timeout: 60)
            : await Tier.run(["pause", "--reason", "menu bar"], timeout: 60)
        if r.status != 0 { lastMessage = "automation command failed: \(r.stderr.prefix(200))" }
        await refresh()
    }
}

// MARK: - Views

struct MenuContent: View {
    @EnvironmentObject var store: Store
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Text("Free on disk: \(store.diskFree)")
        Text("Uploaded, still local: \(store.uploadedLocal)")
        Text("In quarantine: \(store.quarantined)")
        Text("Purgeable now: \(store.purgeableNow)")
        Text("Reclaimed: \(store.reclaimed)")
        Divider()
        Text(store.cloud)
        Text(store.daemon)
        if store.pendingApprovals > 0 {
            Text("\(store.pendingApprovals) approvals pending")
            Button("Review approvals…") {
                store.reviewApprovals = true
                Task {
                    openWindow(id: "dashboard")
                    NSApp.activate(ignoringOtherApps: true)
                }
            }
        }
        if !store.roots.isEmpty {
            Text("Managed: " + store.roots.map { ($0 as NSString).abbreviatingWithTildeInPath }.joined(separator: ", "))
        }
        if let b = store.busy { Text(b) }
        if let m = store.lastMessage { Text(m) }
        Divider()
        Button("Open Dashboard…") {
            openWindow(id: "dashboard")
            NSApp.activate(ignoringOtherApps: true)
        }.keyboardShortcut("d")
        Button(store.automationPaused ? "Resume automation" : "Pause automation") { Task { await store.toggleAutomation() } }
        Button("Check Google Drive now") { Task { await store.checkDriveNow() } }
        Button("Scan managed folders") { Task { await store.scan() } }
        Button("Build dry-run plan") { Task { await store.plan() } }
        Button("Refresh") { Task { await store.refresh() } }.keyboardShortcut("r")
        Divider()
        Text("Evict, reclaim and clean need review in the Dashboard.").font(.caption)
        Button("Quit Tierstore") { NSApp.terminate(nil) }.keyboardShortcut("q")
    }
}

struct WebView: NSViewRepresentable {
    let url: URL
    func makeNSView(context: Context) -> WKWebView {
        let v = WKWebView(frame: .zero, configuration: WKWebViewConfiguration())
        v.load(URLRequest(url: url))
        return v
    }
    func updateNSView(_ v: WKWebView, context: Context) {
        if v.url?.absoluteString.hasPrefix(url.absoluteString.components(separatedBy: "#").first ?? "") != true {
            v.load(URLRequest(url: url))
        }
    }
}

struct DashboardView: View {
    @EnvironmentObject var store: Store
    @State private var url: URL?
    @State private var reloadKey = UUID()

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 14) {
                Label(store.diskFree + " free", systemImage: "internaldrive")
                Label(store.cloud.replacingOccurrences(of: "Cloud: ", with: ""), systemImage: store.cloudOK == false ? "icloud.slash" : "icloud")
                    .foregroundStyle(store.cloudOK == false ? .red : .primary)
                Spacer()
                if let b = store.busy { ProgressView().controlSize(.small); Text(b).foregroundStyle(.secondary) }
                Button { Task { await store.checkDriveNow() } } label: { Label("Check Drive", systemImage: "checkmark.icloud") }
                Button { reloadKey = UUID() } label: { Label("Reload", systemImage: "arrow.clockwise") }
            }
            .font(.callout)
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .background(.bar)
            Divider()
            if let url {
                WebView(url: url).id(reloadKey)
            } else {
                VStack(spacing: 10) {
                    ProgressView()
                    Text(store.lastMessage ?? "Starting the tierstore daemon…").foregroundStyle(.secondary)
                }.frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(minWidth: 900, minHeight: 600)
        .task { url = await store.dashboardURL() }
        .onChange(of: store.reviewApprovals) { requested in
            if requested { Task { url = await store.dashboardURL() } }
        }
    }
}

/// `Tierstore --selftest`: run the same code paths headlessly and print what the menu would show.
@MainActor
func selfTest() async -> Int32 {
    let s = Store(autoRefresh: false)
    await s.refresh()
    print("tier binary:", Tier.binary)
    print("free:", s.diskFree, "| uploaded-local:", s.uploadedLocal, "| quarantine:", s.quarantined, "| reclaimed:", s.reclaimed)
    print(s.cloud)
    print(s.daemon)
    print("roots:", s.roots)
    let url = await s.dashboardURL()
    print("dashboard:", url.map { $0.absoluteString.components(separatedBy: "#").first ?? "" } ?? "UNAVAILABLE")
    await s.checkDriveNow()
    print(s.lastMessage ?? "no drive message")
    return (url != nil && s.daemon.hasPrefix("Daemon: running")) ? 0 : 1
}

@main
struct TierstoreMain {
    static func main() async {
        if CommandLine.arguments.contains("--selftest") {
            exit(await selfTest())
        }
        TierstoreApp.main()
    }
}

struct TierstoreApp: App {
    @StateObject private var store = Store()

    var body: some Scene {
        MenuBarExtra {
            MenuContent().environmentObject(store)
        } label: {
            Image(systemName: store.cloudOK == false ? "externaldrive.badge.xmark" : "externaldrive.badge.icloud")
        }
        Window("Tierstore", id: "dashboard") {
            DashboardView().environmentObject(store)
        }
        .defaultSize(width: 1180, height: 820)
    }
}
