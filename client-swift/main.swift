// deskview: the niri desktop on the Mac, fitted to the window and zoomable, with a strip of
// its workspaces and windows to jump to. `desk` (modules/ssh.nix) starts wayvnc there and
// the ssh tunnel, then this; DeskView.swift has the keys and gestures.
//
//   deskview [--port 5901] [--host desktop]
//     --port  the local end of the tunnel to wayvnc
//     --host  ssh name of the desktop, for niri's window list and actions

import AppKit

var port: UInt16 = 5901
var host = "desktop"
do {
    var args = CommandLine.arguments.dropFirst()
    while let a = args.popFirst() {
        switch a {
        case "--port": port = UInt16(args.popFirst() ?? "") ?? port
        case "--host": host = args.popFirst() ?? host
        default:
            FileHandle.standardError.write("usage: deskview [--port N] [--host SSH-NAME]\n".data(using: .utf8)!)
            exit(2)
        }
    }
}

/// Workspaces, then the active one's windows left to right: click one to go there.
final class Strip: NSView {
    private let stack = NSStackView()
    var onWorkspace: ((NiriWorkspace) -> Void)?
    var onWindow: ((NiriWindow) -> Void)?
    private var spaces: [NiriWorkspace] = []
    private var wins: [NiriWindow] = []

    override init(frame: NSRect) {
        super.init(frame: frame)
        stack.orientation = .horizontal
        stack.spacing = 4
        stack.edgeInsets = NSEdgeInsets(top: 0, left: 8, bottom: 0, right: 8)
        stack.translatesAutoresizingMaskIntoConstraints = false
        addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: leadingAnchor),
            stack.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor),
            stack.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError() }

    private func button(_ title: String, on: Bool, tag: Int, action: Selector) -> NSButton {
        let b = NSButton(title: title, target: self, action: action)
        b.bezelStyle = .recessed
        b.setButtonType(.pushOnPushOff)
        b.state = on ? .on : .off
        b.tag = tag
        b.lineBreakMode = .byTruncatingTail
        b.font = .systemFont(ofSize: 11)
        b.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        return b
    }

    func update(_ niri: Niri) {
        spaces = niri.sortedWorkspaces
        wins = niri.columns
        stack.arrangedSubviews.forEach { $0.removeFromSuperview() }
        // With more than one monitor, each one's workspaces after its name.
        let outputs = Set(spaces.map(\.output))
        var last: String?
        for (i, ws) in spaces.enumerated() {
            if outputs.count > 1, ws.output != last {
                let l = NSTextField(labelWithString: ws.output)
                l.font = .systemFont(ofSize: 10)
                l.textColor = .secondaryLabelColor
                stack.addArrangedSubview(l)
                last = ws.output
            }
            stack.addArrangedSubview(button(ws.name ?? "\(ws.idx)", on: ws.active, tag: i, action: #selector(space(_:))))
        }
        let sep = NSBox()
        sep.boxType = .separator
        stack.addArrangedSubview(sep)
        for (i, w) in wins.enumerated() {
            let t = w.title.isEmpty ? w.appID : w.title
            let b = button(String(t.prefix(28)), on: w.id == niri.focused, tag: i, action: #selector(win(_:)))
            b.toolTip = "\(w.appID): \(w.title)"
            stack.addArrangedSubview(b)
        }
    }

    @objc private func space(_ b: NSButton) { if b.tag < spaces.count { onWorkspace?(spaces[b.tag]) } }
    @objc private func win(_ b: NSButton) { if b.tag < wins.count { onWindow?(wins[b.tag]) } }
}

final class Main: NSObject, NSApplicationDelegate, NSWindowDelegate {
    let rfb = RFB()
    var niri: Niri!
    var view: DeskView!
    var strip: Strip!
    var stripHeight: NSLayoutConstraint!
    var window: NSWindow!

    func applicationDidFinishLaunching(_ n: Notification) {
        do { try rfb.connect(port: port) } catch {
            FileHandle.standardError.write("deskview: \(error)\n".data(using: .utf8)!)
            exit(1)
        }
        niri = Niri(host: host)
        view = DeskView(rfb: rfb)
        view.niri = niri
        strip = Strip(frame: .zero)

        let content = NSView()
        for v in [view!, strip!] as [NSView] { v.translatesAutoresizingMaskIntoConstraints = false; content.addSubview(v) }
        stripHeight = strip.heightAnchor.constraint(equalToConstant: 30)
        NSLayoutConstraint.activate([
            view.topAnchor.constraint(equalTo: content.topAnchor),
            view.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            view.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            view.bottomAnchor.constraint(equalTo: strip.topAnchor),
            strip.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            strip.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            strip.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            stripHeight,
        ])

        // As wide as the screen allows, at the desktop's shape (plus the strip).
        let vis = NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        let w = vis.width - 40
        let h = min(vis.height - 40, w * CGFloat(rfb.height) / CGFloat(rfb.width) + 30)
        window = NSWindow(contentRect: NSRect(x: vis.minX + 20, y: vis.maxY - h - 20, width: w, height: h),
                          styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        window.title = "desk"
        window.tabbingMode = .disallowed
        window.collectionBehavior = [.fullScreenPrimary]
        window.contentView = content
        window.delegate = self
        window.acceptsMouseMovedEvents = true
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(view)

        strip.onWindow = { [weak self] w in self?.view.showWindow(w.id) }
        strip.onWorkspace = { [weak self] ws in
            self?.niri.actions([["focus-workspace", ws.ref]])
            self?.view.fit(animated: true)
        }
        niri.onChange = { [weak self] in
            guard let self else { return }
            strip.update(niri)
            // A column resized or moved: keep the zoomed one in view.
            if case .window(let id) = view.mode, let w = niri.windows[id], w.width > 0 { view.showWindow(id) }
        }
        niri.onFocus = { [weak self] id in self?.view.focusMoved(to: id) }
        niri.start()

        // Frames arrive on RFB's thread; redraw once per batch on the main one.
        let pending = NSLock()
        var queued = false
        rfb.onFrame = { [weak self] in
            pending.lock(); defer { pending.unlock() }
            if queued { return }
            queued = true
            DispatchQueue.main.async {
                pending.lock(); queued = false; pending.unlock()
                self?.view.needsDisplay = true
            }
        }
        rfb.onResize = { [weak self] in DispatchQueue.main.async { self?.view.surfaceChanged() } }
        rfb.onClose = { msg in
            DispatchQueue.main.async {
                FileHandle.standardError.write("deskview: \(msg)\n".data(using: .utf8)!)
                NSApp.terminate(nil)
            }
        }
        rfb.start()
        NSApp.activate(ignoringOtherApps: true)
    }

    func toggleStrip() {
        stripHeight.constant = stripHeight.constant > 0 ? 0 : 30
        strip.isHidden = stripHeight.constant == 0
    }

    func windowDidResignKey(_ n: Notification) { view.releaseAll() }
    func applicationShouldTerminateAfterLastWindowClosed(_ app: NSApplication) -> Bool { true }
    func applicationWillTerminate(_ n: Notification) { view?.releaseAll(); niri?.stop() }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
// A menu with nothing on ⌘: those keys belong to niri (DeskView sends them there).
let menu = NSMenu()
let appItem = NSMenuItem()
appItem.submenu = NSMenu()
appItem.submenu!.addItem(NSMenuItem(title: "Quit deskview (⌃⌥Q)", action: #selector(NSApplication.terminate(_:)), keyEquivalent: ""))
menu.addItem(appItem)
app.mainMenu = menu
let main = Main()
app.delegate = main
app.run()
