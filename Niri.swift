// The niri side: what's on the desktop, from one long-lived `niri msg -j event-stream` over
// ssh, and actions sent back the same way. niri doesn't say where a tiled window sits on the
// screen (tile_pos_in_workspace_view is null for them), so to show one, deskview focuses it
// and has niri centre its column: then it's in the middle, as wide as its tile.

import Foundation

struct NiriWindow {
    var id: Int
    var title: String
    var appID: String
    var workspace: Int
    var column: Int // pos_in_scrolling_layout's column; Int.max for floating windows
    var row: Int
    var width: Double
    var height: Double
}

struct NiriWorkspace {
    var id: Int
    var idx: Int
    var name: String?
    var output: String
    var active: Bool // shown on its output
    var focused: Bool // and that output has focus
    /// What `niri msg action focus-workspace` takes: the name when it has one.
    var ref: String { name ?? "\(idx)" }
}

final class Niri {
    let host: String
    private(set) var windows: [Int: NiriWindow] = [:]
    private(set) var workspaces: [Int: NiriWorkspace] = [:]
    private(set) var focused: Int?
    /// Main thread, after any change.
    var onChange: (() -> Void)?
    /// Main thread, when focus moves to another window.
    var onFocus: ((Int) -> Void)?
    private var stream: Process?

    init(host: String) { self.host = host }

    /// A command for the desktop's login shell (fish), through sh so the niri socket can be
    /// found: a Tailscale SSH login doesn't have NIRI_SOCKET.
    private func remote(_ script: String) -> String {
        let pre = "export NIRI_SOCKET=$(ls /run/user/$(id -u)/niri.*.sock | head -1); "
        return "sh -c '" + (pre + script).replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private func ssh(_ script: String) -> Process {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/ssh")
        // Its own shared connection, opened by the event stream: a jump to a window then costs
        // a round trip, not a new Tailscale SSH login. Not in ~/.ssh/config for the desktop,
        // where it would get in the way of nix's ssh-ng store copies.
        p.arguments = ["-o", "ConnectTimeout=5", "-o", "ServerAliveInterval=15",
                       "-o", "ControlMaster=auto", "-o", "ControlPath=~/.ssh/deskview-%C", "-o", "ControlPersist=60",
                       host, remote(script)]
        p.standardInput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        return p
    }

    func start() {
        let p = ssh("exec niri msg -j event-stream")
        let pipe = Pipe()
        p.standardOutput = pipe
        p.terminationHandler = { [weak self] _ in
            // Dropped (sleep, network): try again in a while.
            DispatchQueue.main.asyncAfter(deadline: .now() + 5) { self?.start() }
        }
        do { try p.run() } catch { return }
        stream = p
        Thread {
            var pending = Data()
            let h = pipe.fileHandleForReading
            while true {
                let chunk = h.availableData
                if chunk.isEmpty { break }
                pending.append(chunk)
                while let nl = pending.firstIndex(of: 0x0A) {
                    let line = pending[pending.startIndex..<nl]
                    pending = Data(pending[(nl + 1)...])
                    if let obj = try? JSONSerialization.jsonObject(with: line) as? [String: Any] {
                        DispatchQueue.main.async { self.handle(obj) }
                    }
                }
            }
        }.start()
    }

    func stop() { stream?.terminationHandler = nil; stream?.terminate() }

    /// niri msg action ARGS, one after the other, in one ssh. Each argument is quoted: a
    /// workspace name may have spaces.
    func actions(_ list: [[String]], then done: (() -> Void)? = nil) {
        func q(_ a: String) -> String { "'" + a.replacingOccurrences(of: "'", with: "'\\''") + "'" }
        let script = list.map { "niri msg action " + $0.map(q).joined(separator: " ") }.joined(separator: "; ")
        let p = ssh(script)
        p.standardOutput = FileHandle.nullDevice
        p.terminationHandler = { _ in if let done { DispatchQueue.main.async(execute: done) } }
        try? p.run()
    }

    /// The focused output's workspace's windows, left to right (floating ones last).
    var columns: [NiriWindow] {
        guard let ws = workspaces.values.first(where: { $0.focused }) ?? workspaces.values.first(where: { $0.active }) else { return [] }
        return windows.values.filter { $0.workspace == ws.id }.sorted { ($0.column, $0.row, $0.id) < ($1.column, $1.row, $1.id) }
    }

    /// By output, then position on it.
    var sortedWorkspaces: [NiriWorkspace] { workspaces.values.sorted { ($0.output, $0.idx) < ($1.output, $1.idx) } }

    // MARK: events

    private func window(_ d: [String: Any]) -> NiriWindow? {
        guard let id = d["id"] as? Int else { return nil }
        let layout = d["layout"] as? [String: Any] ?? [:]
        let pos = layout["pos_in_scrolling_layout"] as? [Int]
        let size = layout["tile_size"] as? [Double] ?? [0, 0]
        return NiriWindow(
            id: id, title: d["title"] as? String ?? "", appID: d["app_id"] as? String ?? "",
            workspace: d["workspace_id"] as? Int ?? -1,
            column: pos?.first ?? Int.max, row: pos?.last ?? 0,
            width: size.first ?? 0, height: size.last ?? 0)
    }

    private func handle(_ ev: [String: Any]) {
        let oldFocus = focused
        if let e = ev["WindowsChanged"] as? [String: Any], let list = e["windows"] as? [[String: Any]] {
            windows = [:]
            for d in list {
                if let w = window(d) { windows[w.id] = w }
                if d["is_focused"] as? Bool == true { focused = d["id"] as? Int }
            }
        } else if let e = ev["WindowOpenedOrChanged"] as? [String: Any], let d = e["window"] as? [String: Any] {
            if let w = window(d) { windows[w.id] = w }
            if d["is_focused"] as? Bool == true { focused = d["id"] as? Int }
        } else if let e = ev["WindowClosed"] as? [String: Any], let id = e["id"] as? Int {
            windows[id] = nil
        } else if let e = ev["WindowFocusChanged"] as? [String: Any] {
            focused = e["id"] as? Int
        } else if let e = ev["WindowLayoutsChanged"] as? [String: Any], let changes = e["changes"] as? [[Any]] {
            for c in changes {
                guard c.count == 2, let id = c[0] as? Int, var w = windows[id], let l = c[1] as? [String: Any] else { continue }
                if let pos = l["pos_in_scrolling_layout"] as? [Int] { w.column = pos.first ?? w.column; w.row = pos.last ?? w.row }
                if let size = l["tile_size"] as? [Double] { w.width = size.first ?? w.width; w.height = size.last ?? w.height }
                windows[id] = w
            }
        } else if let e = ev["WorkspacesChanged"] as? [String: Any], let list = e["workspaces"] as? [[String: Any]] {
            workspaces = [:]
            for d in list {
                guard let id = d["id"] as? Int else { continue }
                workspaces[id] = NiriWorkspace(
                    id: id, idx: d["idx"] as? Int ?? 0, name: d["name"] as? String, output: d["output"] as? String ?? "",
                    active: d["is_active"] as? Bool ?? false, focused: d["is_focused"] as? Bool ?? false)
            }
        } else if let e = ev["WorkspaceActivated"] as? [String: Any], let id = e["id"] as? Int, let out = workspaces[id]?.output {
            // It replaces the one shown on its output; with focus, it takes focus from all.
            for k in workspaces.keys where workspaces[k]?.output == out { workspaces[k]?.active = (k == id) }
            if e["focused"] as? Bool == true { for k in workspaces.keys { workspaces[k]?.focused = (k == id) } }
        } else {
            return
        }
        onChange?()
        if let f = focused, f != oldFocus { onFocus?(f) }
    }
}
