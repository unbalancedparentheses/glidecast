// The desktop's picture, zoomable, and the mouse and keyboard going back to it.
//
// Drawn with Metal from a texture over RFB's IOSurface: no copy per frame, and zoom and pan
// are just where the quad goes. Zoomed out (5120 px into a laptop window) each screen pixel
// averages the desktop pixels under it, instead of picking one and shimmering.
//
//   pinch                zoom around the pointer
//   two-finger scroll    pans while zoomed in (⌥ sends it to the desktop instead); at the
//                        fitted size it scrolls the desktop
//   two-finger double tap  zoom onto the window under the pointer (it gets a click, so niri
//                        focuses it and centres its column); again: back to the whole desktop
//   ⌃⌥0 fit · ⌃⌥1 one desktop pixel per point · ⌃⌥= / ⌃⌥- zoom · ⌃⌥F follow focus on/off
//   ⌃⌥B the window strip · ⌃⌥Q quit
// Every other key goes to the desktop, ⌘ as Super (niri's Mod), so ⌘ shortcuts are niri's.

import AppKit
import MetalKit

private let shaderSource = """
#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; float2 uv; };
struct U { float4 rect; float2 step; int taps; int pad; };
vertex V vmain(uint vid [[vertex_id]], constant U &u [[buffer(0)]]) {
    float2 c = float2(vid & 1, vid >> 1);
    V o;
    o.pos = float4(mix(u.rect.x, u.rect.z, c.x), mix(u.rect.y, u.rect.w, c.y), 0, 1);
    o.uv = c;
    return o;
}
fragment float4 fmain(V in [[stage_in]], texture2d<float> t [[texture(0)]],
                      constant U &u [[buffer(0)]], sampler s [[sampler(0)]]) {
    int n = u.taps;
    if (n <= 1) return float4(t.sample(s, in.uv).rgb, 1);
    float3 acc = 0;
    for (int i = 0; i < n; i++)
        for (int j = 0; j < n; j++)
            acc += t.sample(s, in.uv + ((float2(i, j) + 0.5) / n - 0.5) * u.step).rgb;
    return float4(acc / float(n * n), 1);
}
"""

private struct Uniforms {
    var rect: SIMD4<Float>
    var step: SIMD2<Float>
    var taps: Int32
    var pad: Int32 = 0
}

final class DeskView: MTKView, MTKViewDelegate {
    let rfb: RFB
    var niri: Niri?
    private var queue: MTLCommandQueue!
    private var pipeline: MTLRenderPipelineState!
    private var linear: MTLSamplerState!
    private var nearest: MTLSamplerState!
    private var texture: MTLTexture?

    /// View points per desktop pixel, and the desktop pixel at the view's top-left corner.
    private(set) var scale: CGFloat = 0.25
    private var origin = CGPoint.zero
    enum Mode: Equatable { case fit, free, window(Int) }
    private(set) var mode = Mode.fit
    var follow = true

    private var buttons: UInt8 = 0
    private var keysDown: [UInt16: UInt32] = [:]
    private var modsDown: Set<UInt16> = []
    private var wheel = CGSize.zero
    private var anim: Timer?

    init(rfb: RFB) {
        self.rfb = rfb
        let dev = MTLCreateSystemDefaultDevice()!
        super.init(frame: .zero, device: dev)
        delegate = self
        colorPixelFormat = .bgra8Unorm
        (layer as? CAMetalLayer)?.colorspace = CGColorSpace(name: CGColorSpace.sRGB)
        clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 1)
        isPaused = true
        enableSetNeedsDisplay = true
        queue = dev.makeCommandQueue()
        let lib = try! dev.makeLibrary(source: shaderSource, options: nil)
        let pd = MTLRenderPipelineDescriptor()
        pd.vertexFunction = lib.makeFunction(name: "vmain")
        pd.fragmentFunction = lib.makeFunction(name: "fmain")
        pd.colorAttachments[0].pixelFormat = colorPixelFormat
        pipeline = try! dev.makeRenderPipelineState(descriptor: pd)
        let sd = MTLSamplerDescriptor()
        sd.minFilter = .linear; sd.magFilter = .linear
        linear = dev.makeSamplerState(descriptor: sd)
        sd.minFilter = .nearest; sd.magFilter = .nearest
        nearest = dev.makeSamplerState(descriptor: sd)
        surfaceChanged()
    }

    required init(coder: NSCoder) { fatalError() }

    override var isFlipped: Bool { true }
    override var acceptsFirstResponder: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    /// A new IOSurface (connected, or the desktop changed size).
    func surfaceChanged() {
        guard let s = rfb.surface else { return }
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: rfb.width, height: rfb.height, mipmapped: false)
        d.usage = .shaderRead
        d.storageMode = .shared
        texture = device!.makeTexture(descriptor: d, iosurface: s, plane: 0)
        fit(animated: false)
    }

    // MARK: drawing

    func mtkView(_ view: MTKView, drawableSizeWillChange size: CGSize) {}

    func draw(in view: MTKView) {
        guard let tex = texture, let rpd = currentRenderPassDescriptor, let drawable = currentDrawable,
              let cb = queue.makeCommandBuffer(), let enc = cb.makeRenderCommandEncoder(descriptor: rpd) else { return }
        let vw = bounds.width, vh = bounds.height
        let W = CGFloat(rfb.width), H = CGFloat(rfb.height)
        let left = -origin.x * scale, top = -origin.y * scale
        let right = left + W * scale, bottom = top + H * scale
        func nx(_ x: CGFloat) -> Float { Float(x / vw * 2 - 1) }
        func ny(_ y: CGFloat) -> Float { Float(1 - y / vh * 2) }
        // Desktop pixels per device pixel: above 1, average a grid of samples over them.
        let backing = window?.backingScaleFactor ?? 2
        let per = 1 / (scale * backing)
        var u = Uniforms(
            rect: SIMD4(nx(left), ny(top), nx(right), ny(bottom)),
            step: SIMD2(Float(per / W), Float(per / H)),
            taps: Int32(max(1, min(6, Int(per.rounded(.up))))))
        enc.setRenderPipelineState(pipeline)
        enc.setVertexBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 0)
        enc.setFragmentBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 0)
        enc.setFragmentTexture(tex, index: 0)
        // Crisp pixels when enlarged; smooth in between.
        enc.setFragmentSamplerState(per <= 0.5 ? nearest : linear, index: 0)
        enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        enc.endEncoding()
        cb.present(drawable)
        cb.commit()
    }

    // MARK: zoom and pan

    private var desk: CGSize { CGSize(width: rfb.width, height: rfb.height) }
    var fitScale: CGFloat { min(bounds.width / desk.width, bounds.height / desk.height) }

    func toDesk(_ p: CGPoint) -> CGPoint { CGPoint(x: origin.x + p.x / scale, y: origin.y + p.y / scale) }

    /// Keep the picture covering the view where it can, centred where it's smaller.
    private func clamp() {
        let vw = bounds.width / scale, vh = bounds.height / scale
        origin.x = desk.width <= vw ? (desk.width - vw) / 2 : min(max(0, origin.x), desk.width - vw)
        origin.y = desk.height <= vh ? (desk.height - vh) / 2 : min(max(0, origin.y), desk.height - vh)
    }

    private func set(scale s: CGFloat, origin o: CGPoint, animated: Bool) {
        anim?.invalidate()
        let s1 = max(fitScale, min(6, s))
        let from = (scale, origin)
        scale = s1; origin = o; clamp()
        let to = (scale, origin)
        guard animated else { needsDisplay = true; return }
        // Ease between the two, interpolating in log-scale so the zoom feels even.
        let start = CACurrentMediaTime(), dur = 0.22
        scale = from.0; origin = from.1
        anim = Timer.scheduledTimer(withTimeInterval: 1 / 120, repeats: true) { [weak self] t in
            guard let self else { return t.invalidate() }
            let k = min(1, (CACurrentMediaTime() - start) / dur)
            let e = 1 - pow(1 - k, 3)
            scale = exp(log(from.0) + (log(to.0) - log(from.0)) * e)
            origin = CGPoint(x: from.1.x + (to.1.x - from.1.x) * e, y: from.1.y + (to.1.y - from.1.y) * e)
            needsDisplay = true
            if k >= 1 { t.invalidate() }
        }
    }

    func fit(animated: Bool) {
        mode = .fit
        set(scale: fitScale, origin: .zero, animated: animated)
    }

    func zoom(to s: CGFloat, around p: CGPoint, animated: Bool = false) {
        let d = toDesk(p)
        let s1 = max(fitScale, min(6, s))
        mode = s1 <= fitScale * 1.001 ? .fit : .free
        set(scale: s1, origin: CGPoint(x: d.x - p.x / s1, y: d.y - p.y / s1), animated: animated)
    }

    /// Show this part of the desktop as large as it fits.
    func show(_ r: CGRect) {
        let s = min(bounds.width / r.width, bounds.height / r.height)
        let s1 = max(fitScale, min(6, s))
        set(scale: s1, origin: CGPoint(x: r.midX - bounds.width / s1 / 2, y: r.midY - bounds.height / s1 / 2), animated: true)
    }

    /// Focus window ID on the desktop, centre its column there, and zoom onto it.
    func showWindow(_ id: Int) {
        guard let niri, let w = niri.windows[id] else { return }
        mode = .window(id)
        niri.actions([["focus-window", "--id", "\(id)"], ["center-column"]])
        let width = max(200, w.width) + 24 // a little of the gap on each side
        show(CGRect(x: (desk.width - width) / 2, y: 0, width: width, height: desk.height))
    }

    /// niri moved focus (a key on the desktop, a click): keep showing the focused window.
    func focusMoved(to id: Int) {
        guard follow, case .window(let cur) = mode, cur != id else { return }
        showWindow(id)
    }

    override func layout() {
        super.layout()
        switch mode {
        case .fit: fit(animated: false)
        case .window(let id): showWindow(id)
        case .free: clamp(); needsDisplay = true
        }
    }

    // MARK: mouse

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseMoved, .activeInKeyWindow, .inVisibleRect], owner: self))
    }

    private func pointer(_ e: NSEvent) {
        let p = toDesk(convert(e.locationInWindow, from: nil))
        rfb.pointer(x: Int(p.x), y: Int(p.y), buttons: buttons)
    }

    override func mouseMoved(with e: NSEvent) { pointer(e) }
    override func mouseDragged(with e: NSEvent) { pointer(e) }
    override func rightMouseDragged(with e: NSEvent) { pointer(e) }
    override func otherMouseDragged(with e: NSEvent) { pointer(e) }
    override func mouseDown(with e: NSEvent) { buttons |= 1; pointer(e) }
    override func mouseUp(with e: NSEvent) { buttons &= ~1; pointer(e) }
    override func rightMouseDown(with e: NSEvent) { buttons |= 4; pointer(e) }
    override func rightMouseUp(with e: NSEvent) { buttons &= ~4; pointer(e) }
    override func otherMouseDown(with e: NSEvent) { buttons |= 2; pointer(e) }
    override func otherMouseUp(with e: NSEvent) { buttons &= ~2; pointer(e) }

    private func click(_ mask: UInt8, at p: CGPoint) {
        rfb.pointer(x: Int(p.x), y: Int(p.y), buttons: buttons | mask)
        rfb.pointer(x: Int(p.x), y: Int(p.y), buttons: buttons)
    }

    override func scrollWheel(with e: NSEvent) {
        let at = convert(e.locationInWindow, from: nil)
        if scale > fitScale * 1.01, e.hasPreciseScrollingDeltas, !e.modifierFlags.contains(.option) {
            anim?.invalidate()
            if case .window = mode { mode = .free }
            origin.x -= e.scrollingDeltaX / scale
            origin.y -= e.scrollingDeltaY / scale
            clamp()
            needsDisplay = true
            return
        }
        // To the desktop as wheel clicks: a line each, or one per 12 points of a trackpad swipe.
        let k: CGFloat = e.hasPreciseScrollingDeltas ? 1 / 12 : 1
        wheel.width += e.scrollingDeltaX * k
        wheel.height += e.scrollingDeltaY * k
        let p = toDesk(at)
        while abs(wheel.height) >= 1 {
            click(wheel.height > 0 ? 8 : 16, at: p) // X buttons 4 (up) and 5 (down)
            wheel.height -= wheel.height > 0 ? 1 : -1
        }
        while abs(wheel.width) >= 1 {
            click(wheel.width > 0 ? 32 : 64, at: p) // 6 (left) and 7 (right)
            wheel.width -= wheel.width > 0 ? 1 : -1
        }
    }

    override func magnify(with e: NSEvent) {
        zoom(to: scale * (1 + e.magnification), around: convert(e.locationInWindow, from: nil))
    }

    override func smartMagnify(with e: NSEvent) {
        if mode != .fit { return fit(animated: true) }
        let p = toDesk(convert(e.locationInWindow, from: nil))
        click(1, at: p) // niri focuses the window under it…
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { [weak self] in
            // …and says so on the event stream by now.
            if let id = self?.niri?.focused { self?.showWindow(id) }
        }
    }

    // MARK: keyboard

    /// ⌃⌥ + key: deskview's own. True when it was one.
    private func shortcut(_ e: NSEvent) -> Bool {
        let m = e.modifierFlags.intersection([.control, .option, .command, .shift])
        guard m == [.control, .option] else { return false }
        let center = CGPoint(x: bounds.midX, y: bounds.midY)
        switch e.charactersIgnoringModifiers?.lowercased() {
        case "0": fit(animated: true)
        case "1": zoom(to: 1, around: center, animated: true)
        case "=", "+": zoom(to: scale * 1.5, around: center, animated: true)
        case "-": zoom(to: scale / 1.5, around: center, animated: true)
        case "f": follow.toggle()
        case "b": (window?.delegate as? Main)?.toggleStrip()
        case "q": NSApp.terminate(nil)
        default: return false
        }
        return true
    }

    override func keyDown(with e: NSEvent) {
        if shortcut(e) { return }
        guard let sym = keysym(e) else { return }
        keysDown[e.keyCode] = sym
        rfb.key(sym, down: true)
    }

    override func keyUp(with e: NSEvent) {
        if let sym = keysDown.removeValue(forKey: e.keyCode) { rfb.key(sym, down: false) }
    }

    // ⌘ combinations come here rather than keyDown, and their key-up often never arrives: send
    // both now. Claiming them keeps them from the (nearly empty) menu, so ⌘Q, ⌘W… are niri's.
    override func performKeyEquivalent(with e: NSEvent) -> Bool {
        guard e.type == .keyDown, window?.firstResponder === self else { return false }
        if shortcut(e) { return true }
        guard e.modifierFlags.contains(.command), let sym = keysym(e) else { return false }
        rfb.key(sym, down: true)
        rfb.key(sym, down: false)
        return true
    }

    // Left and right modifiers by their device bits, so each press and release is its own.
    private static let mods: [UInt16: (UInt32, UInt)] = [
        56: (0xFFE1, 0x02), 60: (0xFFE2, 0x04), // Shift
        59: (0xFFE3, 0x01), 62: (0xFFE4, 0x2000), // Control
        58: (0xFFE9, 0x20), 61: (0xFFEA, 0x40), // Option: Alt
        55: (0xFFEB, 0x08), 54: (0xFFEC, 0x10), // Command: Super, niri's Mod
    ]

    override func flagsChanged(with e: NSEvent) {
        guard let (sym, bit) = Self.mods[e.keyCode] else { return }
        let down = e.modifierFlags.rawValue & bit != 0
        if down { modsDown.insert(e.keyCode) } else { modsDown.remove(e.keyCode) }
        rfb.key(sym, down: down)
    }

    /// Let go of everything held, so leaving the window doesn't leave Super stuck down there.
    func releaseAll() {
        for (_, sym) in keysDown { rfb.key(sym, down: false) }
        for k in modsDown { if let (sym, _) = Self.mods[k] { rfb.key(sym, down: false) } }
        keysDown = [:]; modsDown = []
        if buttons != 0 { buttons = 0; rfb.pointer(x: 0, y: 0, buttons: 0) }
    }

    private static let special: [UInt16: UInt32] = [
        36: 0xFF0D, 76: 0xFF8D, 48: 0xFF09, 49: 0x20, 51: 0xFF08, 53: 0xFF1B, 117: 0xFFFF,
        115: 0xFF50, 119: 0xFF57, 116: 0xFF55, 121: 0xFF56,
        123: 0xFF51, 124: 0xFF53, 125: 0xFF54, 126: 0xFF52,
        122: 0xFFBE, 120: 0xFFBF, 99: 0xFFC0, 118: 0xFFC1, 96: 0xFFC2, 97: 0xFFC3,
        98: 0xFFC4, 100: 0xFFC5, 101: 0xFFC6, 109: 0xFFC7, 103: 0xFFC8, 111: 0xFFC9,
    ]

    /// The X keysym: special keys by key code, the rest by the character typed without ⌥/⌃/⌘
    /// (with Shift), Latin-1 as itself and anything else as 0x01000000 + its code point.
    private func keysym(_ e: NSEvent) -> UInt32? {
        if let s = Self.special[e.keyCode] { return s }
        guard let c = e.charactersIgnoringModifiers?.unicodeScalars.first, c.value >= 0x20 else { return nil }
        return c.value < 0x100 ? c.value : 0x0100_0000 | c.value
    }
}
