# iOS app

Safari on iPhone has no Web Bluetooth and cannot call the logger's
`http://192.168.4.1` from the HTTPS app, so this is a small native shell
around the same web app (`webapp/`, bundled, works offline):

| Part | What it does |
|---|---|
| `CANLogger/WebScreen.swift` | WKWebView with the bundled app; downloads open the share sheet |
| `CANLogger/AppScheme.swift` | serves the app at `canlog://app/` and forwards `canlog://app/__logger/<host>/…` to `http://<host>/…` (same origin: no CORS, no mixed content) |
| `CANLogger/BLEBridge.swift` | Web Bluetooth on CoreBluetooth, with a device chooser sheet |
| `CANLogger/bridge.js` | injected into the page: `navigator.bluetooth`, and `fetch()` to `http://` routed through the app scheme |

Everything the web app does works: Wi-Fi (live stream, sessions, sending),
Bluetooth, DBC decoding, plots, analysis, log files. Data (DBCs, profiles,
workbooks) is stored in the app, separate from Safari's.

## Build and run

Needs Xcode, [XcodeGen](https://github.com/yonaskolb/XcodeGen)
(`brew install xcodegen`) and the web app's wasm toolchain (`wasm-pack`,
see `webapp/build.sh`; the build phase rebuilds `webapp/pkg` when the Rust
crates changed).

```sh
cd ios
xcodegen                 # writes CANLogger.xcodeproj (not committed)
open CANLogger.xcodeproj # run on a device or simulator
```

The simulator has no Bluetooth, but Wi-Fi works against `scripts/run-sim.sh`
at `127.0.0.1:8080` (PIN `1234`).

## TestFlight

Once: create the app in App Store Connect (My Apps → + → New App) with the
bundle ID `eteamunipi.canlogger` (`project.yml`; Xcode registers
it on the first signed build).

```sh
ios/scripts/archive.sh --upload
```

Each run uses the UTC time as build number. Without `--upload` it only
exports `ios/build/export/CAN Logger.ipa` (upload that with Transporter).
The icon comes from `ios/icon.svg` / `icon-dark.svg` (rendered into
`Assets.xcassets/AppIcon.appiconset`).

## Debugging

- The web view is inspectable: Safari → Develop → *iPhone* → CAN Logger.
- Page errors and `console.warn/error` also go to the device log
  (Console.app, subsystem `eteamunipi.canlogger`).
- First use asks for Bluetooth and Local Network access; if refused, the app
  says where to turn them back on (Settings → Apps → CAN Logger).
