//! canble: Bluetooth LE GATT service for the CAN logger.
//!
//! Meant for quick checks from a phone (Web Bluetooth page, see webapp/):
//! status and live data at ~1 Hz, time sync, naming, marks, Wi-Fi on/off.
//! Bulk downloads and sending frames go over Wi-Fi.
//!
//! Open to anyone in range, no pairing (iOS and BlueZ pairing is fragile and
//! bonds would not survive a reboot): that is why sending is refused here.
//! Several phones can be connected at once; per-phone state is keyed by
//! device address.
//!
//! Service 6e7c0001-4f3a-4b8e-9a6d-2c1b0e5f7a10
//!   6e7c0002  status   read    compact JSON
//!   6e7c0003  live     read    compact JSON, most recent frames per id
//!   6e7c0004  command  write   JSON line(s) terminated by '\n'
//!   6e7c0005  marks    read    compact JSON: today's marks, current values, presets
//!                              (re-read when the status's "mk" changes)
//!
//! Values can be longer than the MTU; clients use long reads (Web Bluetooth
//! does this automatically). A read at offset 0 takes a fresh snapshot, reads
//! at higher offsets continue the same snapshot.

use bluer::adv::{Advertisement, Type as AdvType};
use bluer::gatt::local::{
    Application, Characteristic, CharacteristicRead, CharacteristicWrite, CharacteristicWriteMethod, ReqError, Service,
};
use bluer::{Address, Uuid};
use canlog_core::config::{Config, DEFAULT_CTL_SOCKET, DEFAULT_PATH};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const SERVICE: Uuid = Uuid::from_u128(0x6e7c0001_4f3a_4b8e_9a6d_2c1b0e5f7a10);
const CH_STATUS: Uuid = Uuid::from_u128(0x6e7c0002_4f3a_4b8e_9a6d_2c1b0e5f7a10);
const CH_LIVE: Uuid = Uuid::from_u128(0x6e7c0003_4f3a_4b8e_9a6d_2c1b0e5f7a10);
const CH_CMD: Uuid = Uuid::from_u128(0x6e7c0004_4f3a_4b8e_9a6d_2c1b0e5f7a10);
const CH_MARKS: Uuid = Uuid::from_u128(0x6e7c0005_4f3a_4b8e_9a6d_2c1b0e5f7a10);

const WIFI_OFF_FLAG: &str = "/run/wifi.disabled";

/// A GATT value is at most 512 bytes, so status and live JSON are sent in
/// pages: each read returns `[page, count, payload...]` and moves to the next
/// page; a read after the last page takes a new snapshot. Reads at offset > 0
/// (long reads on a small MTU) continue the current page.
#[derive(Default)]
struct Pager {
    pages: Vec<Vec<u8>>,
    next: usize,
    cur: Vec<u8>,
}

const PAGE: usize = 500;

impl Pager {
    fn read(&mut self, fresh: impl FnOnce() -> Vec<u8>) -> Vec<u8> {
        if self.next >= self.pages.len() {
            let v = fresh();
            let chunks: Vec<&[u8]> = if v.is_empty() { vec![&[][..]] } else { v.chunks(PAGE).take(255).collect() };
            let n = chunks.len() as u8;
            self.pages = chunks.iter().enumerate().map(|(i, c)| [&[i as u8, n][..], c].concat()).collect();
            self.next = 0;
        }
        self.cur = self.pages[self.next].clone();
        self.next += 1;
        self.cur.clone()
    }
}

struct Ctx {
    ctl: PathBuf,
    ssid: String,
    ap_ip: String,
    /// paged snapshot per (device, characteristic)
    snapshots: Mutex<HashMap<(Address, u8), Pager>>,
    /// partial command lines per device
    pending: Mutex<HashMap<Address, Vec<u8>>>,
    /// result of each phone's last command, shown in its status reads
    last_result: Mutex<HashMap<Address, String>>,
}

async fn ctl(path: &Path, cmd: &Value) -> Result<Value, String> {
    let fut = async {
        let mut s = UnixStream::connect(path).await.map_err(|e| format!("logger not running: {e}"))?;
        s.write_all(format!("{cmd}\n").as_bytes()).await.map_err(|e| e.to_string())?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).await.map_err(|e| e.to_string())?;
        serde_json::from_str(&line).map_err(|e| e.to_string())
    };
    tokio::time::timeout(Duration::from_secs(3), fut).await.map_err(|_| "timeout".to_string())?
}

fn wifi_enabled() -> bool {
    !Path::new(WIFI_OFF_FLAG).exists()
}

fn wifi_up() -> bool {
    std::fs::read_to_string("/sys/class/net/wlan0/operstate").map(|s| s.trim() == "up").unwrap_or(false)
}

/// The hotspot script writes the SSID it actually used (it may add a MAC suffix).
fn current_ssid(ctx: &Ctx) -> String {
    std::fs::read_to_string("/run/wifi.ssid").map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| ctx.ssid.clone())
}

fn set_wifi(on: bool) {
    if on {
        let _ = std::fs::remove_file(WIFI_OFF_FLAG);
    } else {
        let _ = std::fs::write(WIFI_OFF_FLAG, b"ble\n");
        let _ = std::process::Command::new("killall").arg("hostapd").status();
    }
}

/// Compact status for BLE (full status is ~1-2 KB, this is ~300-900 bytes).
async fn status_bytes(ctx: &Ctx, dev: Address) -> Vec<u8> {
    let s = match ctl(&ctx.ctl, &json!({"cmd": "status"})).await {
        Ok(v) => v,
        Err(e) => return json!({"st": "offline", "err": e}).to_string().into_bytes(),
    };
    let ifs: Vec<Value> = s["ifaces"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|i| {
                    json!({"n": i["name"], "l": i["label"], "br": i["bitrate"], "st": i["state"], "p": i["present"],
                           "fps": i["fps"], "ld": i["load_pct"], "lp": i["load_peak_pct"], "err": i["errors"], "lo": i["listen_only"],
                           "ta": i["tx_allowed"], "tx": i["tx_mode"], "dbr": i["dbitrate"]})
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "st": s["state"], "sim": s["sim"],
        "sid": s["session"]["id"], "name": s["session"]["name"], "dur": s["session"]["duration_s"],
        "fps": s["rec"]["fps"], "fr": s["rec"]["frames"], "drop": s["rec"]["dropped_frames"],
        "werr": s["rec"]["write_errors"], "lost": s["rec"]["lost_blocks"],
        "t": s["time"]["utc_ms"], "tsrc": s["time"]["source"],
        // last clock sync written [utc_ms, source, by, age_s], for "synced by ..." notifications
        "ls": s["time"]["last_sync"].as_object().map(|l| json!([l["utc_ms"], l["source"], l["by"], l["age_s"]])),
        "car": s["logger"]["car"], "sn": s["logger"]["serial"],
        "pf": s["power"]["fail"], "pfn": s["power"]["events"],
        "ring": s["ring"]["used_pct"], "wrap": s["ring"]["wrapped"], "hrs": s["ring"]["hours_at_current_rate"],
        "up": s["uptime_s"],
        "mk": s["marks_seq"],
        "wifi": {"on": wifi_enabled(), "up": wifi_up(), "ssid": current_ssid(ctx), "ip": ctx.ap_ip},
        "res": ctx.last_result.lock().unwrap().get(&dev).cloned().unwrap_or_default(),
        "if": ifs,
    })
    .to_string()
    .into_bytes()
}

/// Most recently seen ids first, up to 40 rows: [bus, id, data, hz, age_ms]
async fn live_bytes(ctx: &Ctx) -> Vec<u8> {
    let v = match ctl(&ctx.ctl, &json!({"cmd": "live"})).await {
        Ok(v) => v,
        Err(_) => return b"[]".to_vec(),
    };
    let mut rows: Vec<&Value> = v.as_array().map(|a| a.iter().collect()).unwrap_or_default();
    rows.sort_by_key(|r| (r["age_ms"].as_u64().unwrap_or(u64::MAX) > 2000, r["if"].as_str().map(str::to_string), r["id"].as_str().map(str::to_string)));
    let out: Vec<Value> = rows
        .into_iter()
        .take(40)
        .map(|r| {
            let data = r["data"].as_str().unwrap_or("");
            let data = if data.len() > 32 { &data[..32] } else { data };
            json!([r["if"], r["id"], data, r["hz"], r["age_ms"]])
        })
        .collect();
    Value::Array(out).to_string().into_bytes()
}

/// Today's marks for BLE: presets, current values on the session and the day,
/// events, and the latest records (newest first) as
/// [created, author, op, on, text].
async fn marks_bytes(ctx: &Ctx) -> Vec<u8> {
    let v = match ctl(&ctx.ctl, &json!({"cmd": "annotations"})).await {
        Ok(v) => v,
        Err(e) => return json!({"ok": false, "err": e}).to_string().into_bytes(),
    };
    let recs: Vec<&Value> = v["records"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let text = |r: &Value| -> String {
        match r["op"].as_str().unwrap_or("") {
            "set" => r["attrs"].as_object().map(|a| a.iter().map(|(k, v)| format!("{k}={}", v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))).collect::<Vec<_>>().join(" ")).unwrap_or_default(),
            "unset" => r["keys"].as_array().map(|k| k.iter().filter_map(|k| k.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default(),
            "add" => format!("{}:{}", r["kind"].as_str().unwrap_or(""), r["name"].as_str().unwrap_or("")),
            _ => r["target"].as_str().unwrap_or("").to_string(),
        }
    };
    let on = |r: &Value| match r["on_kind"].as_str().unwrap_or("") {
        "recording" => "session",
        "" => "",
        k => k,
    }
    .to_string();
    let latest: Vec<Value> = recs.iter().rev().take(12).map(|r| json!([r["created"], r["author"], r["op"], on(r), text(r)])).collect();
    let events: Vec<Value> = v["events"]
        .as_array()
        .map(|a| a.iter().map(|e| json!([e["id"], e["kind"], e["name"], e["t0"], e["t1"], e["author"]])).collect())
        .unwrap_or_default();
    json!({
        "ok": v["available"], "err": v["error"], "clk": v["clock_set"], "day": v["day"], "pre": v["presets"],
        "ses": v["session"], "dat": v["day_attrs"], "ev": events, "rec": latest,
    })
    .to_string()
    .into_bytes()
}

async fn handle_line(ctx: &Ctx, line: &str) -> String {
    let mut v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return format!("bad json: {e}"),
    };
    if let Some(o) = v.as_object_mut() {
        o.remove("pin"); // sent by older apps
    }
    let cmd = v["cmd"].as_str().unwrap_or("").to_string();
    match cmd.as_str() {
        "wifi" => {
            let on = v["on"].as_bool().unwrap_or(true);
            set_wifi(on);
            format!("wifi {}", if on { "on" } else { "off" })
        }
        "send" => "send refused: sending frames needs Wi-Fi".into(),
        // switching back to listen-only is always safe
        "tx_mode" if v["on"].as_bool() != Some(false) => "tx_mode refused: sending frames needs Wi-Fi".into(),
        "timesync" | "name" | "mark" | "new_session" | "tx_mode" | "annotate" => {
            if cmd == "timesync" {
                v["source"] = json!("ble");
            }
            match ctl(&ctx.ctl, &v).await {
                Ok(r) if r["ok"].as_bool() == Some(true) => format!("{cmd} ok"),
                Ok(r) => format!("{cmd} failed: {}", r["error"].as_str().unwrap_or("?")),
                Err(e) => format!("{cmd} failed: {e}"),
            }
        }
        _ => format!("unknown command {cmd:?}"),
    }
}

fn read_char(uuid: Uuid, which: u8, ctx: Arc<Ctx>) -> Characteristic {
    Characteristic {
        uuid,
        read: Some(CharacteristicRead {
            read: true,
            fun: Box::new(move |req| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    let key = (req.device_address, which);
                    let off = req.offset as usize;
                    let val = if off == 0 {
                        let need = ctx.snapshots.lock().unwrap().get(&key).is_none_or(|p| p.next >= p.pages.len());
                        let fresh = if !need {
                            Vec::new()
                        } else {
                            match which {
                                0 => status_bytes(&ctx, req.device_address).await,
                                1 => live_bytes(&ctx).await,
                                _ => marks_bytes(&ctx).await,
                            }
                        };
                        ctx.snapshots.lock().unwrap().entry(key).or_default().read(|| fresh)
                    } else {
                        ctx.snapshots.lock().unwrap().get(&key).map(|p| p.cur.clone()).unwrap_or_default()
                    };
                    if off > val.len() {
                        return Err(ReqError::InvalidOffset);
                    }
                    Ok(val[off..].to_vec())
                })
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn cmd_char(ctx: Arc<Ctx>) -> Characteristic {
    Characteristic {
        uuid: CH_CMD,
        write: Some(CharacteristicWrite {
            write: true,
            write_without_response: true,
            method: CharacteristicWriteMethod::Fun(Box::new(move |value, req| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    let lines: Vec<String> = {
                        let mut p = ctx.pending.lock().unwrap();
                        let buf = p.entry(req.device_address).or_default();
                        if req.offset == 0 && !buf.is_empty() && !buf.contains(&b'\n') && value.first() == Some(&b'{') {
                            buf.clear(); // stale fragment from an aborted write
                        }
                        buf.extend_from_slice(&value);
                        if buf.len() > 4096 {
                            buf.clear();
                            return Err(ReqError::InvalidValueLength);
                        }
                        let mut lines = Vec::new();
                        while let Some(i) = buf.iter().position(|&b| b == b'\n') {
                            let l: Vec<u8> = buf.drain(..=i).collect();
                            lines.push(String::from_utf8_lossy(&l).trim().to_string());
                        }
                        lines
                    };
                    for l in lines.into_iter().filter(|l| !l.is_empty()) {
                        let r = handle_line(&ctx, &l).await;
                        eprintln!("canble: {} -> {r}", req.device_address);
                        ctx.last_result.lock().unwrap().insert(req.device_address, r);
                    }
                    Ok(())
                })
            })),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn serve(ctx: Arc<Ctx>, name: &str) -> bluer::Result<()> {
    let session = bluer::Session::new().await?;
    let adapter = session.default_adapter().await?;
    adapter.set_powered(true).await?;
    let addr = adapter.address().await?;
    let name = if name.is_empty() { format!("CANLog-{:02X}{:02X}", addr.0[4], addr.0[5]) } else { name.to_string() };
    adapter.set_alias(name.clone()).await?;
    eprintln!("canble: advertising as {name} on {} ({addr})", adapter.name());

    let mut adv = advertise(&adapter, &name).await?;
    let app = Application {
        services: vec![Service {
            uuid: SERVICE,
            primary: true,
            characteristics: vec![
                read_char(CH_STATUS, 0, ctx.clone()),
                read_char(CH_LIVE, 1, ctx.clone()),
                cmd_char(ctx.clone()),
                read_char(CH_MARKS, 2, ctx.clone()),
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    let _app = adapter.serve_gatt_application(app).await?;

    // The controller stops advertising when a phone connects, and the kernel
    // only resumes after a disconnect: register the advertisement again so
    // more phones can find and connect to the logger.
    let mut connected = 0;
    let mut tick = 0u32;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tick += 1;
        let n = connected_count(&adapter).await;
        if n > connected {
            drop(adv);
            adv = advertise(&adapter, &name).await?;
        }
        connected = n;
        if tick.is_multiple_of(10) {
            if !adapter.is_powered().await.unwrap_or(false) {
                return Err(bluer::Error { kind: bluer::ErrorKind::NotReady, message: "adapter powered off".into() });
            }
            // forget per-device state now and then
            if n == 0 || ctx.snapshots.lock().unwrap().len() > 64 {
                ctx.snapshots.lock().unwrap().clear();
                ctx.pending.lock().unwrap().clear();
                ctx.last_result.lock().unwrap().clear();
            }
        }
    }
}

async fn connected_count(adapter: &bluer::Adapter) -> usize {
    let mut n = 0;
    for a in adapter.device_addresses().await.unwrap_or_default() {
        if let Ok(d) = adapter.device(a) {
            n += d.is_connected().await.unwrap_or(false) as usize;
        }
    }
    n
}

/// Connectable advertising every ~100 ms so a phone finds the logger within a
/// fraction of a second (the BlueZ default is up to 1.28 s). The interval is an
/// experimental BlueZ property (bluetoothd -E); without it, or if the kernel
/// refuses it, advertise with the defaults.
async fn advertise(adapter: &bluer::Adapter, name: &str) -> bluer::Result<bluer::adv::AdvertisementHandle> {
    let base = Advertisement {
        advertisement_type: AdvType::Peripheral,
        service_uuids: [SERVICE].into_iter().collect(),
        local_name: Some(name.to_string()),
        discoverable: Some(true),
        ..Default::default()
    };
    let fast = Advertisement { min_interval: Some(Duration::from_millis(100)), max_interval: Some(Duration::from_millis(150)), ..base.clone() };
    match adapter.advertise(fast).await {
        Ok(h) => Ok(h),
        Err(e) => {
            eprintln!("canble: fast advertising refused ({e}), using the default interval");
            adapter.advertise(base).await
        }
    }
}

fn main() {
    let mut cfg_path = PathBuf::from(DEFAULT_PATH);
    let mut ctl_path = PathBuf::from(DEFAULT_CTL_SOCKET);
    let mut dump: Option<Option<String>> = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" => cfg_path = it.next().expect("value").into(),
            "-s" => ctl_path = it.next().expect("value").into(),
            // print what the BLE characteristics would return (and optionally run a command), then exit
            "--dump" => dump = Some(it.next()),
            _ => {
                eprintln!("usage: canble [-c logger.conf] [-s control.sock] [--dump [JSON-COMMAND]]");
                std::process::exit(2);
            }
        }
    }
    let cfg = Config::load(&cfg_path);
    if dump.is_none() && !cfg.bool_or("ble", true) {
        eprintln!("canble: disabled in config");
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    let ctx = Arc::new(Ctx {
        ctl: ctl_path,
        ssid: cfg.str_or("wifi_ssid", "ET-18"),
        ap_ip: cfg.str_or("wifi_ip", "192.168.4.1"),
        snapshots: Mutex::new(HashMap::new()),
        pending: Mutex::new(HashMap::new()),
        last_result: Mutex::new(HashMap::new()),
    });
    let name = cfg.str_or("ble_name", "");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    if let Some(cmd) = dump {
        rt.block_on(async move {
            if let Some(c) = cmd {
                println!("command: {}", handle_line(&ctx, &c).await);
            }
            let s = status_bytes(&ctx, Address::any()).await;
            println!("status ({} bytes): {}", s.len(), String::from_utf8_lossy(&s));
            let l = live_bytes(&ctx).await;
            println!("live ({} bytes): {}", l.len(), String::from_utf8_lossy(&l));
            let m = marks_bytes(&ctx).await;
            println!("marks ({} bytes): {}", m.len(), String::from_utf8_lossy(&m));
        });
        return;
    }
    rt.block_on(async move {
        loop {
            if let Err(e) = serve(ctx.clone(), &name).await {
                eprintln!("canble: {e}; retrying in 3 s");
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_reassemble() {
        let data: Vec<u8> = (0..1234u32).map(|i| (i % 251) as u8).collect();
        let mut p = Pager::default();
        let mut got = Vec::new();
        for i in 0..3u8 {
            let page = p.read(|| data.clone());
            assert!(page.len() <= 512);
            assert_eq!(&page[..2], &[i, 3]);
            got.extend_from_slice(&page[2..]);
        }
        assert_eq!(got, data);
        // after the last page, the next read is page 0 of a new snapshot
        assert_eq!(&p.read(|| b"{}".to_vec())[..], b"\x00\x01{}");
    }
}
