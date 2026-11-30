// The VNC side: RFB 3.8 to wayvnc, no password (wayvnc listens on the desktop's localhost only;
// the Mac reaches it through desk's ssh tunnel). Only what wayvnc needs: ZRLE (a 5120x1440
// frame is ~4 MB instead of raw's ~30 MB, which matters off the home network), Raw and
// CopyRect as fallbacks, and DesktopSize. The pixels go straight into an IOSurface that the
// view shows as a layer, so zooming and panning are the GPU's job and cost nothing here.

import Foundation
import IOSurface

final class RFB {
    private(set) var width = 0
    private(set) var height = 0
    private(set) var surface: IOSurfaceRef?
    private var fd: Int32 = -1
    private var inBuf = [UInt8](repeating: 0, count: 1 << 16)
    private var inPos = 0, inEnd = 0
    private let writeLock = NSLock()
    private var zs = z_stream()
    private var zout = [UInt8]()

    /// Called on the reader thread after an update was written into the surface.
    var onFrame: (() -> Void)?
    /// Called on the reader thread when the desktop size changes (a new surface).
    var onResize: (() -> Void)?
    var onClose: ((String) -> Void)?

    // MARK: connecting

    func connect(port: UInt16) throws {
        fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw err("socket") }
        var one: Int32 = 1
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, socklen_t(MemoryLayout<Int32>.size))
        var addr = sockaddr_in()
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = port.bigEndian
        addr.sin_addr.s_addr = inet_addr("127.0.0.1")
        let r = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard r == 0 else { throw err("connect to localhost:\(port)") }

        let version = try readBytes(12)
        guard String(bytes: version, encoding: .ascii)?.hasPrefix("RFB 003.") == true else { throw err("not a VNC server") }
        send(Array("RFB 003.008\n".utf8))
        let n = Int(try readU8())
        guard n > 0 else { throw err("server refused: \(try reason())") }
        let types = try readBytes(n)
        guard types.contains(1) else { throw err("the server wants a password (security types \(types))") }
        send([1])
        guard try readU32() == 0 else { throw err("security handshake failed: \(try reason())") }
        send([1]) // ClientInit: shared, so a second deskview doesn't disconnect the first
        width = Int(try readU16())
        height = Int(try readU16())
        _ = try readBytes(16) // the server's pixel format; we set ours below
        _ = try readBytes(Int(try readU32())) // name

        // 32 bpp, depth 24, little endian, red at 16: BGRA in memory, the IOSurface's format.
        send([0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
        let encodings: [Int32] = [16, 1, 0, -223] // ZRLE, CopyRect, Raw, DesktopSize
        var m: [UInt8] = [2, 0]
        m += be16(encodings.count)
        for e in encodings { m += be32(UInt32(bitPattern: e)) }
        send(m)
        makeSurface()
        guard inflateInit_(&zs, ZLIB_VERSION, Int32(MemoryLayout<z_stream>.size)) == Z_OK else { throw err("zlib") }
    }

    func start() {
        let t = Thread { [self] in
            requestUpdate(incremental: false)
            do {
                while true { try readMessage() }
            } catch {
                onClose?("\(error)")
            }
        }
        t.stackSize = 1 << 22
        t.start()
    }

    private func reason() throws -> String {
        String(decoding: try readBytes(Int(try readU32())), as: UTF8.self)
    }

    private func makeSurface() {
        surface = IOSurfaceCreate([
            kIOSurfaceWidth: width, kIOSurfaceHeight: height,
            kIOSurfaceBytesPerElement: 4,
            kIOSurfacePixelFormat: 0x4247_5241, // 'BGRA'
        ] as CFDictionary)
        // Black, opaque, until the first frame lands.
        if let s = surface {
            IOSurfaceLock(s, [], nil)
            memset(IOSurfaceGetBaseAddress(s), 0, IOSurfaceGetAllocSize(s))
            IOSurfaceUnlock(s, [], nil)
        }
    }

    // MARK: sending (any thread)

    func requestUpdate(incremental: Bool) {
        send([3, incremental ? 1 : 0, 0, 0, 0, 0] + be16(width) + be16(height))
    }

    /// DESKVIEW_DRY=1: watch only, nothing typed or clicked there (for trying deskview out
    /// against a desktop someone is using); keys are logged to stderr instead.
    let dry = ProcessInfo.processInfo.environment["DESKVIEW_DRY"] != nil

    func pointer(x: Int, y: Int, buttons: UInt8) {
        if dry { return }
        let cx = max(0, min(width - 1, x)), cy = max(0, min(height - 1, y))
        send([5, buttons] + be16(cx) + be16(cy))
    }

    func key(_ keysym: UInt32, down: Bool) {
        if dry { return FileHandle.standardError.write("key \(String(keysym, radix: 16)) \(down ? "down" : "up")\n".data(using: .utf8)!) }
        send([4, down ? 1 : 0, 0, 0] + be32(keysym))
    }

    private func send(_ bytes: [UInt8]) {
        writeLock.lock()
        defer { writeLock.unlock() }
        var off = 0
        while off < bytes.count {
            let n = bytes.withUnsafeBytes { write(fd, $0.baseAddress! + off, bytes.count - off) }
            if n <= 0 { return }
            off += n
        }
    }

    // MARK: receiving (the reader thread)

    private func readMessage() throws {
        switch try readU8() {
        case 0: try readUpdate()
        case 1: // SetColourMapEntries: never for true colour, but skip it if it comes
            _ = try readBytes(3)
            _ = try readBytes(Int(try readU16()) * 6)
        case 2: break // Bell
        case 3: // ServerCutText: clipsync already shares the clipboard
            _ = try readBytes(3)
            _ = try readBytes(Int(try readU32()))
        case let t: throw err("unexpected message \(t)")
        }
    }

    private func readUpdate() throws {
        _ = try readU8()
        let rects = Int(try readU16())
        guard let s = surface else { return }
        IOSurfaceLock(s, [], nil)
        var resized = false
        for _ in 0..<rects {
            let x = Int(try readU16()), y = Int(try readU16())
            let w = Int(try readU16()), h = Int(try readU16())
            let enc = Int32(bitPattern: try readU32())
            switch enc {
            case 0: try readRaw(x, y, w, h)
            case 1: try copyRect(x, y, w, h)
            case 16: try readZRLE(x, y, w, h)
            case -223:
                IOSurfaceUnlock(s, [], nil)
                width = w; height = h
                makeSurface()
                resized = true
                IOSurfaceLock(surface!, [], nil)
            default: throw err("unexpected encoding \(enc)")
            }
        }
        IOSurfaceUnlock(surface!, [], nil)
        if resized { onResize?() }
        onFrame?()
        requestUpdate(incremental: true)
    }

    private var rowBytes: Int { IOSurfaceGetBytesPerRow(surface!) }
    private var base: UnsafeMutablePointer<UInt8> {
        IOSurfaceGetBaseAddress(surface!).assumingMemoryBound(to: UInt8.self)
    }

    private func readRaw(_ x: Int, _ y: Int, _ w: Int, _ h: Int) throws {
        let b = base, rb = rowBytes
        for row in 0..<h {
            try readInto(b + (y + row) * rb + x * 4, w * 4)
            // The server sends x as padding in the alpha byte; the layer wants it opaque.
            let p = UnsafeMutableRawPointer(b + (y + row) * rb + x * 4).assumingMemoryBound(to: UInt32.self)
            for i in 0..<w { p[i] |= 0xFF00_0000 }
        }
    }

    private func copyRect(_ x: Int, _ y: Int, _ w: Int, _ h: Int) throws {
        let sx = Int(try readU16()), sy = Int(try readU16())
        let b = base, rb = rowBytes
        var tmp = [UInt8](repeating: 0, count: w * h * 4)
        tmp.withUnsafeMutableBytes { t in
            for row in 0..<h { memcpy(t.baseAddress! + row * w * 4, b + (sy + row) * rb + sx * 4, w * 4) }
            for row in 0..<h { memcpy(b + (y + row) * rb + x * 4, t.baseAddress! + row * w * 4, w * 4) }
        }
    }

    // ZRLE (RFC 6143 7.7.6): one zlib stream for the whole connection; each rectangle is 64x64
    // tiles of 3-byte pixels (B, G, R here), raw, solid, packed-palette or run-length.
    private func readZRLE(_ x: Int, _ y: Int, _ w: Int, _ h: Int) throws {
        let len = Int(try readU32())
        let input = try readBytes(len)
        var produced = 0
        if zout.count < 1 << 20 { zout = [UInt8](repeating: 0, count: 1 << 20) }
        try input.withUnsafeBufferPointer { inp in
            zs.next_in = UnsafeMutablePointer(mutating: inp.baseAddress)
            zs.avail_in = uInt(len)
            repeat {
                if produced == zout.count { zout += [UInt8](repeating: 0, count: zout.count) }
                try zout.withUnsafeMutableBufferPointer { out in
                    zs.next_out = out.baseAddress! + produced
                    zs.avail_out = uInt(out.count - produced)
                    let r = inflate(&zs, Z_SYNC_FLUSH)
                    guard r == Z_OK || r == Z_BUF_ERROR || r == Z_STREAM_END else { throw err("zlib \(r)") }
                    produced = out.count - Int(zs.avail_out)
                }
            } while zs.avail_in > 0 || zs.avail_out == 0
        }
        let b = base, rb = rowBytes
        try zout.withUnsafeBufferPointer { z in
            var p = 0
            func byte() throws -> Int {
                guard p < produced else { throw err("short ZRLE data") }
                defer { p += 1 }
                return Int(z[p])
            }
            func pixel() throws -> UInt32 {
                guard p + 3 <= produced else { throw err("short ZRLE data") }
                defer { p += 3 }
                return UInt32(z[p]) | UInt32(z[p + 1]) << 8 | UInt32(z[p + 2]) << 16 | 0xFF00_0000
            }
            func runLength() throws -> Int {
                var n = 1, c = 255
                while c == 255 { c = try byte(); n += c }
                return n
            }
            var palette = [UInt32](repeating: 0, count: 128)
            var ty = y
            while ty < y + h {
                let th = min(64, y + h - ty)
                var tx = x
                while tx < x + w {
                    let tw = min(64, x + w - tx)
                    func row(_ r: Int) -> UnsafeMutablePointer<UInt32> {
                        UnsafeMutableRawPointer(b + (ty + r) * rb + tx * 4).assumingMemoryBound(to: UInt32.self)
                    }
                    let sub = try byte()
                    switch sub {
                    case 0:
                        for r in 0..<th { let d = row(r); for c in 0..<tw { d[c] = try pixel() } }
                    case 1:
                        let v = try pixel()
                        for r in 0..<th { let d = row(r); for c in 0..<tw { d[c] = v } }
                    case 2...16:
                        for i in 0..<sub { palette[i] = try pixel() }
                        let bits = sub == 2 ? 1 : sub <= 4 ? 2 : 4
                        let mask = (1 << bits) - 1
                        for r in 0..<th {
                            let d = row(r)
                            var cur = 0, left = 0
                            for c in 0..<tw {
                                if left == 0 { cur = try byte(); left = 8 }
                                left -= bits
                                d[c] = palette[(cur >> left) & mask]
                            }
                        }
                    case 128:
                        var i = 0
                        while i < tw * th {
                            let v = try pixel()
                            let n = try runLength()
                            for k in i..<min(i + n, tw * th) { row(k / tw)[k % tw] = v }
                            i += n
                        }
                    case 130...255:
                        for i in 0..<(sub - 128) { palette[i] = try pixel() }
                        var i = 0
                        while i < tw * th {
                            let idx = try byte()
                            let v = palette[idx & 127]
                            let n = idx & 128 != 0 ? try runLength() : 1
                            for k in i..<min(i + n, tw * th) { row(k / tw)[k % tw] = v }
                            i += n
                        }
                    default: throw err("bad ZRLE subencoding \(sub)")
                    }
                    tx += 64
                }
                ty += 64
            }
        }
    }

    // MARK: bytes

    private func fill() throws {
        if inPos == inEnd { inPos = 0; inEnd = 0 }
        let n = inBuf.withUnsafeMutableBytes { read(fd, $0.baseAddress! + inEnd, $0.count - inEnd) }
        guard n > 0 else { throw err("the desktop closed the connection") }
        inEnd += n
    }

    private func readInto(_ dst: UnsafeMutablePointer<UInt8>, _ count: Int) throws {
        var got = 0
        while got < count {
            if inPos == inEnd { try fill() }
            let n = min(count - got, inEnd - inPos)
            _ = inBuf.withUnsafeBytes { memcpy(dst + got, $0.baseAddress! + inPos, n) }
            inPos += n; got += n
        }
    }

    private func readBytes(_ count: Int) throws -> [UInt8] {
        var out = [UInt8](repeating: 0, count: count)
        if count > 0 { try out.withUnsafeMutableBufferPointer { try readInto($0.baseAddress!, count) } }
        return out
    }

    private func readU8() throws -> UInt8 { try readBytes(1)[0] }
    private func readU16() throws -> UInt16 { let b = try readBytes(2); return UInt16(b[0]) << 8 | UInt16(b[1]) }
    private func readU32() throws -> UInt32 {
        let b = try readBytes(4)
        return UInt32(b[0]) << 24 | UInt32(b[1]) << 16 | UInt32(b[2]) << 8 | UInt32(b[3])
    }

    private func be16(_ v: Int) -> [UInt8] { [UInt8(v >> 8 & 0xFF), UInt8(v & 0xFF)] }
    private func be32(_ v: UInt32) -> [UInt8] { [UInt8(v >> 24), UInt8(v >> 16 & 0xFF), UInt8(v >> 8 & 0xFF), UInt8(v & 0xFF)] }
}

struct DeskError: Error, CustomStringConvertible { let description: String }
func err(_ s: String) -> DeskError { DeskError(description: s) }
