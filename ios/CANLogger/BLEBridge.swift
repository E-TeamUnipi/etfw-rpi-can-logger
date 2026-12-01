import CoreBluetooth
import SwiftUI
import WebKit
import os

/// Web Bluetooth for the page, on CoreBluetooth: answers the "ble" messages
/// that bridge.js posts ({op, ...}) and pushes disconnects / notifications back
/// with window.__canlogBLE(event). Everything runs on the main queue.
///
/// Errors are "Name: message" strings; bridge.js turns them into DOMExceptions
/// with the names Web Bluetooth uses (the app checks for NotFoundError).
final class BLEBridge: NSObject, WKScriptMessageHandlerWithReply {
    weak var webView: WKWebView?

    private var central: CBCentralManager?
    private var stateWaiters: [Waiter<Void>] = []
    private var peripherals: [UUID: CBPeripheral] = [:]
    private var advNames: [UUID: String] = [:]

    // pending operations, keyed by "peripheral|service|characteristic"
    private var connectW: [String: [Waiter<Void>]] = [:]
    private var servicesW: [String: [Waiter<Void>]] = [:]
    private var charsW: [String: [Waiter<Void>]] = [:]
    private var readW: [String: [Waiter<Data>]] = [:]
    private var writeW: [String: [Waiter<Void>]] = [:]
    private var notifyW: [String: [Waiter<Void>]] = [:]

    private var picker: PickerModel?
    private let log = Logger(subsystem: Bundle.main.bundleIdentifier ?? "canlogger", category: "ble")

    struct Fail: Error {
        let name: String, message: String
        static func net(_ m: String) -> Fail { Fail(name: "NetworkError", message: m) }
    }

    // MARK: messages from the page

    func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage,
                               replyHandler: @escaping (Any?, String?) -> Void) {
        guard let body = message.body as? [String: Any], let op = body["op"] as? String else {
            replyHandler(nil, "TypeError: bad message")
            return
        }
        Task { @MainActor in
            do {
                replyHandler(try await self.handle(op, body), nil)
            } catch let f as Fail {
                replyHandler(nil, "\(f.name): \(f.message)")
            } catch {
                replyHandler(nil, "NetworkError: \(error.localizedDescription)")
            }
        }
    }

    @MainActor
    private func handle(_ op: String, _ a: [String: Any]) async throws -> Any {
        switch op {
        case "availability":
            let c = manager()
            if c.state == .unknown { try? await poweredOn(timeout: 2) }
            return c.state != .unsupported && c.state != .unauthorized
        case "requestDevice":
            return try await requestDevice(a)
        case "connect":
            try await connect(try peripheral(a))
            return true
        case "disconnect":
            if let p = try? peripheral(a) { central?.cancelPeripheralConnection(p) }
            return true
        case "service":
            let p = try connected(a)
            let want = try uuid(a["service"])
            _ = try await service(p, want.cb)
            return want.str
        case "services":
            let p = try connected(a)
            try await discoverServices(p)
            return (p.services ?? []).map { $0.uuid.uuidString.lowercased() }
        case "characteristic":
            let p = try connected(a)
            let s = try await service(p, try uuid(a["service"]).cb)
            let want = try uuid(a["char"])
            let c = try await characteristic(p, s, want.cb)
            return info(c, uuid: want.str)
        case "characteristics":
            let p = try connected(a)
            let s = try await service(p, try uuid(a["service"]).cb)
            try await discoverChars(p, s)
            return (s.characteristics ?? []).map { info($0, uuid: $0.uuid.uuidString.lowercased()) }
        case "read":
            let (p, c) = try known(a)
            guard c.properties.contains(.read) else { throw Fail(name: "NotSupportedError", message: "GATT operation not permitted.") }
            let k = key(c)
            let data: Data = try await wait(10, "Bluetooth read") { self.readW[k, default: []].append($0); p.readValue(for: c) }
            return data.base64EncodedString()
        case "write":
            let (p, c) = try known(a)
            let data = Data(base64Encoded: a["value"] as? String ?? "") ?? Data()
            let withResponse = a["withResponse"] as? Bool ?? true
            if withResponse {
                guard data.count <= 512 else { throw Fail(name: "InvalidModificationError", message: "Value can't exceed 512 bytes.") }
                let k = key(c)
                try await wait(10, "Bluetooth write") { self.writeW[k, default: []].append($0); p.writeValue(data, for: c, type: .withResponse) }
            } else {
                p.writeValue(data, for: c, type: .withoutResponse)
            }
            return true
        case "notify":
            let (p, c) = try known(a)
            let on = a["on"] as? Bool ?? true
            let k = key(c)
            try await wait(10, "Bluetooth notifications") { self.notifyW[k, default: []].append($0); p.setNotifyValue(on, for: c) }
            return true
        default:
            throw Fail(name: "NotSupportedError", message: "unknown operation \(op)")
        }
    }

    /// The page was (re)loaded: its device objects are gone, so drop the links.
    func reset() {
        for p in peripherals.values where p.state != .disconnected {
            log.error("page reloaded: dropping \(p.identifier, privacy: .public)")
            central?.cancelPeripheralConnection(p)
        }
        picker?.finish(nil)
    }

    // MARK: central state

    private func manager() -> CBCentralManager {
        if let c = central { return c }
        let c = CBCentralManager(delegate: self, queue: .main)
        central = c
        return c
    }

    @MainActor
    private func poweredOn(timeout: Double = 60) async throws {
        let c = manager()
        if c.state == .unknown || c.state == .resetting {
            // the first use shows the permission prompt; wait for the answer
            try await wait(timeout, "Bluetooth start-up") { self.stateWaiters.append($0) }
        }
        switch c.state {
        case .poweredOn: return
        case .unauthorized: throw Fail(name: "NotAllowedError", message: "Bluetooth is not allowed for CAN Logger: turn it on in Settings → Apps → CAN Logger.")
        case .poweredOff: throw Fail(name: "NotFoundError", message: "Bluetooth is turned off.")
        case .unsupported: throw Fail(name: "NotFoundError", message: "This device has no Bluetooth LE.")
        default: throw Fail.net("Bluetooth is not ready.")
        }
    }

    // MARK: choosing a device

    @MainActor
    private func requestDevice(_ a: [String: Any]) async throws -> Any {
        try await poweredOn()
        let filters = (a["filters"] as? [[String: Any]] ?? []).map { f in
            (services: (f["services"] as? [String] ?? []).compactMap { try? uuid($0).cb },
             name: f["name"] as? String, prefix: f["namePrefix"] as? String)
        }
        let all = a["acceptAllDevices"] as? Bool ?? false
        let scanFor: [CBUUID]? = all || filters.contains { $0.services.isEmpty } ? nil : Array(Set(filters.flatMap(\.services)))
        let model = PickerModel()
        model.accept = { name, adv in
            if all || filters.isEmpty { return true }
            return filters.contains { f in
                (f.services.isEmpty || Set(f.services).isSubset(of: Set(adv))) &&
                    (f.name == nil || name == f.name) && (f.prefix == nil || name?.hasPrefix(f.prefix!) == true)
            }
        }
        picker = model
        defer { picker = nil; central?.stopScan() }

        let chosen: UUID? = await withCheckedContinuation { cont in
            model.done = { cont.resume(returning: $0) }
            guard let host = topController() else { model.finish(nil); return }
            let vc = UIHostingController(rootView: DevicePicker(model: model))
            if let sheet = vc.sheetPresentationController { sheet.detents = [.medium(), .large()]; sheet.prefersGrabberVisible = true }
            host.present(vc, animated: true)
            model.dismiss = { [weak vc] in vc?.dismiss(animated: true) }
            manager().scanForPeripherals(withServices: scanFor, options: nil)
        }
        guard let id = chosen, let p = peripherals[id] else {
            throw Fail(name: "NotFoundError", message: "User cancelled the requestDevice() chooser.")
        }
        return ["id": id.uuidString, "name": advNames[id] ?? p.name ?? "Unknown device"]
    }

    private func topController() -> UIViewController? {
        var vc = webView?.window?.rootViewController
        while let next = vc?.presentedViewController { vc = next }
        return vc
    }

    // MARK: GATT

    private func peripheral(_ a: [String: Any]) throws -> CBPeripheral {
        guard let s = a["id"] as? String, let id = UUID(uuidString: s) else { throw Fail(name: "TypeError", message: "bad device id") }
        if let p = peripherals[id] { return p }
        if let p = manager().retrievePeripherals(withIdentifiers: [id]).first {
            p.delegate = self
            peripherals[id] = p
            return p
        }
        throw Fail(name: "NotFoundError", message: "Device not found.")
    }

    private func connected(_ a: [String: Any]) throws -> CBPeripheral {
        let p = try peripheral(a)
        guard p.state == .connected else { throw Fail.net("GATT Server is disconnected. Cannot perform GATT operations.") }
        return p
    }

    /// The peripheral and the characteristic the page already looked up.
    private func known(_ a: [String: Any]) throws -> (CBPeripheral, CBCharacteristic) {
        let p = try connected(a)
        let su = try uuid(a["service"]).cb, cu = try uuid(a["char"]).cb
        guard let c = p.services?.first(where: { $0.uuid == su })?.characteristics?.first(where: { $0.uuid == cu }) else {
            throw Fail(name: "InvalidStateError", message: "Characteristic is no longer valid. Remember to retrieve it again after reconnecting.")
        }
        return (p, c)
    }

    @MainActor
    private func connect(_ p: CBPeripheral) async throws {
        try await poweredOn()
        if p.state == .connected { return }
        p.delegate = self
        let k = p.identifier.uuidString
        do {
            try await wait(15, "Bluetooth connection") { self.connectW[k, default: []].append($0); self.manager().connect(p) }
        } catch {
            central?.cancelPeripheralConnection(p)
            throw error
        }
    }

    /// Discovery always asks for everything, and callers that come while one
    /// is running wait for it: filtered requests issued side by side (the page
    /// looks up its three characteristics at once) can each leave only their
    /// own UUID in CoreBluetooth's list.
    @MainActor
    private func discoverServices(_ p: CBPeripheral) async throws {
        let k = p.identifier.uuidString
        try await wait(10, "Service discovery") { w in
            let idle = self.servicesW[k]?.allSatisfy(\.done) ?? true
            self.servicesW[k, default: []].append(w)
            if idle { p.discoverServices(nil) }
        }
    }

    @MainActor
    private func service(_ p: CBPeripheral, _ u: CBUUID) async throws -> CBService {
        if let s = p.services?.first(where: { $0.uuid == u }) { return s }
        try await discoverServices(p)
        guard let s = p.services?.first(where: { $0.uuid == u }) else {
            throw Fail(name: "NotFoundError", message: "No Services matching UUID \(u.uuidString.lowercased()) found in Device.")
        }
        return s
    }

    @MainActor
    private func discoverChars(_ p: CBPeripheral, _ s: CBService) async throws {
        let k = key(s)
        try await wait(10, "Characteristic discovery") { w in
            let idle = self.charsW[k]?.allSatisfy(\.done) ?? true
            self.charsW[k, default: []].append(w)
            if idle { p.discoverCharacteristics(nil, for: s) }
        }
    }

    @MainActor
    private func characteristic(_ p: CBPeripheral, _ s: CBService, _ u: CBUUID) async throws -> CBCharacteristic {
        if let c = s.characteristics?.first(where: { $0.uuid == u }) { return c }
        try await discoverChars(p, s)
        guard let c = s.characteristics?.first(where: { $0.uuid == u }) else {
            throw Fail(name: "NotFoundError", message: "No Characteristics matching UUID \(u.uuidString.lowercased()) found in Service.")
        }
        return c
    }

    private func info(_ c: CBCharacteristic, uuid: String) -> [String: Any] {
        let p = c.properties
        return ["uuid": uuid, "properties": [
            "read": p.contains(.read), "write": p.contains(.write), "writeWithoutResponse": p.contains(.writeWithoutResponse),
            "notify": p.contains(.notify), "indicate": p.contains(.indicate),
        ]]
    }

    // MARK: helpers

    private func uuid(_ v: Any?) throws -> (cb: CBUUID, str: String) {
        let s = (v as? String ?? "").lowercased()
        // CBUUID(string:) raises on anything else
        let ok = s.range(of: #"^([0-9a-f]{4}|[0-9a-f]{8}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$"#, options: .regularExpression) != nil
        guard ok else { throw Fail(name: "TypeError", message: "Invalid Service name: '\(s)'.") }
        return (CBUUID(string: s), s)
    }

    private func key(_ s: CBService) -> String { "\(s.peripheral?.identifier.uuidString ?? "")|\(s.uuid.uuidString)" }
    private func key(_ c: CBCharacteristic) -> String { "\(c.service.map(key) ?? "")|\(c.uuid.uuidString)" }

    @MainActor
    private func wait<T>(_ seconds: Double, _ what: String, _ start: @escaping (Waiter<T>) -> Void) async throws -> T {
        try await withCheckedThrowingContinuation { cont in
            let w = Waiter(cont)
            start(w)
            DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { w.finish(.failure(Fail.net("\(what) timed out."))) }
        }
    }

    /// Resolve the oldest pending waiter under `key`.
    private func pop<T>(_ table: inout [String: [Waiter<T>]], _ key: String, _ r: Result<T, Error>) -> Bool {
        while var list = table[key], !list.isEmpty {
            let w = list.removeFirst()
            table[key] = list.isEmpty ? nil : list
            if w.finish(r) { return true }
        }
        return false
    }

    /// Resolve every waiter under `key` (shared discoveries).
    private func finishAll<T>(_ table: inout [String: [Waiter<T>]], _ key: String, _ r: Result<T, Error>) {
        table.removeValue(forKey: key)?.forEach { $0.finish(r) }
    }

    private func popAll<T>(_ table: inout [String: [Waiter<T>]], prefix: String, _ e: Error) {
        for k in table.keys where k.hasPrefix(prefix) {
            table.removeValue(forKey: k)?.forEach { $0.finish(.failure(e)) }
        }
    }

    private func gattError(_ e: Error?) -> Result<Void, Error> {
        e.map { .failure(Fail.net($0.localizedDescription)) } ?? .success(())
    }

    private func emit(_ ev: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: ev), let json = String(data: data, encoding: .utf8) else { return }
        webView?.evaluateJavaScript("window.__canlogBLE && window.__canlogBLE(\(json))")
    }
}

extension BLEBridge: CBCentralManagerDelegate, CBPeripheralDelegate {
    func centralManagerDidUpdateState(_ c: CBCentralManager) {
        if c.state != .unknown && c.state != .resetting {
            stateWaiters.forEach { $0.finish(.success(())) }
            stateWaiters.removeAll()
        }
        if c.state != .poweredOn {
            for p in peripherals.values { centralManager(c, didDisconnectPeripheral: p, error: nil) }
        }
    }

    func centralManager(_ c: CBCentralManager, didDiscover p: CBPeripheral, advertisementData adv: [String: Any], rssi: NSNumber) {
        guard let model = picker else { return }
        let name = adv[CBAdvertisementDataLocalNameKey] as? String ?? p.name
        let uuids = adv[CBAdvertisementDataServiceUUIDsKey] as? [CBUUID] ?? []
        guard model.accept(name, uuids) else { return }
        peripherals[p.identifier] = p
        if let name { advNames[p.identifier] = name }
        model.saw(id: p.identifier, name: name ?? "Unknown device", rssi: rssi.intValue)
    }

    func centralManager(_ c: CBCentralManager, didConnect p: CBPeripheral) {
        _ = pop(&connectW, p.identifier.uuidString, .success(()))
    }

    func centralManager(_ c: CBCentralManager, didFailToConnect p: CBPeripheral, error: Error?) {
        _ = pop(&connectW, p.identifier.uuidString, .failure(Fail.net(error?.localizedDescription ?? "Connection failed.")))
    }

    func centralManager(_ c: CBCentralManager, didDisconnectPeripheral p: CBPeripheral, error: Error?) {
        let id = p.identifier.uuidString
        // nil when we asked for it; otherwise e.g. "The connection has timed out
        // unexpectedly." (link lost) or "The specified device has disconnected from us."
        let reason = error?.localizedDescription ?? (c.state == .poweredOn ? "" : "Bluetooth is off.")
        log.error("disconnected \(id, privacy: .public): \(error.map { "\($0)" } ?? "requested", privacy: .public)")
        let e = Fail.net("GATT Server is disconnected.")
        popAll(&connectW, prefix: id, e)
        popAll(&servicesW, prefix: id, e)
        popAll(&charsW, prefix: id, e)
        popAll(&readW, prefix: id, e)
        popAll(&writeW, prefix: id, e)
        popAll(&notifyW, prefix: id, e)
        emit(["type": "disconnected", "id": id, "reason": reason])
    }

    func peripheral(_ p: CBPeripheral, didDiscoverServices error: Error?) {
        finishAll(&servicesW, p.identifier.uuidString, gattError(error))
    }

    func peripheral(_ p: CBPeripheral, didDiscoverCharacteristicsFor s: CBService, error: Error?) {
        finishAll(&charsW, key(s), gattError(error))
    }

    func peripheral(_ p: CBPeripheral, didUpdateValueFor c: CBCharacteristic, error: Error?) {
        let r: Result<Data, Error> = error.map { .failure(Fail.net($0.localizedDescription)) } ?? .success(c.value ?? Data())
        if pop(&readW, key(c), r) { return }
        if error == nil, c.isNotifying, let s = c.service {
            emit(["type": "value", "id": p.identifier.uuidString, "service": s.uuid.uuidString.lowercased(),
                  "char": c.uuid.uuidString.lowercased(), "value": (c.value ?? Data()).base64EncodedString()])
        }
    }

    func peripheral(_ p: CBPeripheral, didWriteValueFor c: CBCharacteristic, error: Error?) {
        _ = pop(&writeW, key(c), gattError(error))
    }

    func peripheral(_ p: CBPeripheral, didUpdateNotificationStateFor c: CBCharacteristic, error: Error?) {
        _ = pop(&notifyW, key(c), gattError(error))
    }
}

/// A continuation that resumes once: by its operation, a timeout or a disconnect.
final class Waiter<T> {
    private var cont: CheckedContinuation<T, Error>?
    init(_ c: CheckedContinuation<T, Error>) { cont = c }
    var done: Bool { cont == nil }
    @discardableResult func finish(_ r: Result<T, Error>) -> Bool {
        guard let c = cont else { return false }
        cont = nil
        c.resume(with: r)
        return true
    }
}

// MARK: - device chooser

final class PickerModel: ObservableObject {
    struct Found: Identifiable { let id: UUID; var name: String; var rssi: Int }
    @Published var found: [Found] = []
    var accept: (String?, [CBUUID]) -> Bool = { _, _ in true }
    var done: ((UUID?) -> Void)?
    var dismiss: (() -> Void)?

    func saw(id: UUID, name: String, rssi: Int) {
        if let i = found.firstIndex(where: { $0.id == id }) {
            found[i].name = name
            found[i].rssi = rssi
        } else {
            found.append(Found(id: id, name: name, rssi: rssi))
        }
    }

    func finish(_ id: UUID?) {
        guard let d = done else { return }
        done = nil
        dismiss?()
        d(id)
    }
}

struct DevicePicker: View {
    @ObservedObject var model: PickerModel

    var body: some View {
        NavigationStack {
            List {
                Section {
                    ForEach(model.found) { d in
                        Button { model.finish(d.id) } label: {
                            HStack {
                                Label(d.name, systemImage: "dot.radiowaves.left.and.right")
                                Spacer()
                                Text(d.rssi >= 127 ? "" : "\(d.rssi) dBm").foregroundStyle(.secondary).font(.caption.monospacedDigit())
                            }
                        }
                    }
                } footer: {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text(model.found.isEmpty ? "Looking for loggers (CANLog-…)" : "Still looking…")
                    }
                }
            }
            .navigationTitle("Choose a logger")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { model.finish(nil) } }
            }
        }
        .onDisappear { model.finish(nil) }  // swiped away
    }
}
