//! Marks from the app, stored as ett annotations (see the telemetry repo,
//! DESIGN.md#segments-attrs-and-marks and src/ett/model/annotation.py).
//!
//! The app sends what a person did; the logger turns it into the record ett
//! would write, with its own clock, and appends it to the marks ring (p4).
//! Records are immutable and keyed by the app's uuid7, so a retried request
//! stores nothing twice and several phones can mark at once: the latest record
//! wins, as in ett.
//!
//! `mark` fields:
//!   id      uuid7 made by the app          author  who (asked once in the app)
//!   op      set | unset | add | rm
//!   on      set/unset: "session" (the recording now running) or "day" (today, UTC)
//!   attrs   set, add: {key: value}, text typed as ett types it (290 → int,
//!           'quoted' stays text)              keys  unset: [key]
//!   kind, name, t0_ms, t1_ms   add: a segment (event:endurance) over a time range
//!   ref     rm: the id of the add it removes
//!
//! A mark on the session is written with the recording's start and the time
//! of the mark as its interval: the recording's end isn't known yet. `ett pull
//! --logger` gives it the recording's interval when it imports it.

use crate::Shared;
use canlog_core::config::Config;
use canlog_core::marks::MarksStore;
use canlog_core::proto::err;
use canlog_core::timefmt;
use serde_json::{json, Map, Value};
use std::sync::atomic::Ordering::Relaxed;

/// What the receive loop knows about time and the session, for building records.
#[derive(Default, Clone)]
pub struct Clock {
    /// UTC minus boot time (ns), once a phone has synced the clock.
    pub offset_ns: Option<i64>,
    /// Boot time (ns) when the current session started.
    pub session_started_at: u64,
}

#[derive(Default)]
pub struct Marks {
    pub store: Option<MarksStore>,
    pub error: Option<String>,
}

const MAX_ATTRS: usize = 32;
const MAX_TEXT: usize = 200;
const DEFAULT_PRESETS: &str = "tyres";

fn is_key(k: &str) -> bool {
    // ett: ^[A-Za-z][\w.]*$
    let mut c = k.chars();
    k.len() <= 64 && c.next().is_some_and(|f| f.is_ascii_alphabetic()) && c.all(|x| x.is_ascii_alphanumeric() || x == '_' || x == '.')
}

fn is_kind(k: &str) -> bool {
    // ett: ^[a-z][a-z0-9_]*$, and day/recording always exist
    let mut c = k.chars();
    k.len() <= 32
        && c.next().is_some_and(|f| f.is_ascii_lowercase())
        && c.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '_')
        && k != "day"
        && k != "recording"
}

fn is_name(n: &str) -> bool {
    // ett: ^[\w.\-]+$, not digits only (that reads as a number)
    !n.is_empty() && n.len() <= 64 && n.chars().all(|x| x.is_alphanumeric() || "_.-".contains(x)) && !n.chars().all(|x| x.is_ascii_digit())
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.char_indices().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { c == '-' } else { c.is_ascii_hexdigit() })
}

/// The presets from logger.conf (`marks = tyres, car_weight`), read on every
/// request so an edit over SSH shows up without a restart.
pub fn presets(cfg: &Config) -> Vec<String> {
    cfg.get("marks").unwrap_or(DEFAULT_PRESETS).split(',').map(|s| s.trim().to_string()).filter(|s| is_key(s)).collect()
}

fn attrs_of(v: &Value) -> Result<Map<String, Value>, String> {
    let Some(m) = v.as_object() else { return Err("attrs must be an object".into()) };
    if m.len() > MAX_ATTRS {
        return Err(format!("at most {MAX_ATTRS} attrs"));
    }
    let mut out = Map::new();
    for (k, v) in m {
        if !is_key(k) {
            return Err(format!("{k:?} isn't an attr name (a letter, then letters, digits, _ or .)"));
        }
        if k == "can" || k.starts_with("can.") {
            return Err("set can= with ett mark: it pins the DBC version".into());
        }
        let v = match v {
            Value::String(s) if s.trim().is_empty() => return Err(format!("{k}: empty value")),
            Value::String(s) if s.chars().count() > MAX_TEXT => return Err(format!("{k}: value too long")),
            Value::String(s) if k.starts_with("bus.") => Value::String(s.trim().to_string()),
            Value::String(s) => typed(s.trim()),
            Value::Number(n) if k.starts_with("bus.") => Value::String(n.to_string()),
            Value::Number(_) | Value::Bool(_) => v.clone(),
            _ => return Err(format!("{k}: a value is text, a number or true/false")),
        };
        out.insert(k.clone(), v);
    }
    Ok(out)
}

/// Text as typed → a value, by ett's rules (model/annotation.py `value`):
/// 290 and -1 are ints, 0.203 a float, true/false booleans, anything else
/// text; quotes keep text ('290'), and so does a leading zero (080a1b1).
fn typed(text: &str) -> Value {
    let b = text.as_bytes();
    if b.len() >= 2 && b[0] == b[b.len() - 1] && (b[0] == b'\'' || b[0] == b'"') {
        return Value::String(text[1..text.len() - 1].to_string());
    }
    match text {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
    let body = text.strip_prefix('-').unwrap_or(text);
    if digits(body) {
        if let Ok(i) = text.parse::<i64>() {
            return json!(i);
        }
    }
    if let Some((int, frac)) = body.split_once('.') {
        if digits(int) && !frac.is_empty() && frac.bytes().all(|c| c.is_ascii_digit()) {
            if let Some(n) = text.parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
                return Value::Number(n);
            }
        }
    }
    Value::String(text.to_string())
}

struct Rec<'a> {
    t0_us: i64,
    t1_us: i64,
    op: &'a str,
    target: String,
    on_kind: &'a str,
    ref_: &'a str,
    kind: &'a str,
    name: &'a str,
    attrs: Map<String, Value>,
    keys: Vec<String>,
}

fn session_target(start_ms: i64) -> String {
    // the same stamp as the log's file name, which ett takes the recording id from
    let stamp = timefmt::file_stamp(start_ms);
    let (day, hms) = stamp.split_once('_').unwrap();
    format!("{day}/recording:{hms}")
}

fn day_span_us(day_start_ms: i64) -> (i64, i64) {
    // as ett's day_span: 00:00 to one microsecond before midnight, UTC
    let t0 = day_start_ms * 1000;
    (t0, t0 + 86_400_000_000 - 1)
}

fn today_start_ms(now_ms: i64) -> i64 {
    now_ms - now_ms.rem_euclid(86_400_000)
}

/// Store a mark. Returns the control-protocol answer.
pub fn annotate(shared: &Shared, m: &Value) -> Result<Value, String> {
    let clock = shared.clock.lock().unwrap().clone();
    let Some(off) = clock.offset_ns else {
        return Err("the logger's clock isn't set yet: connect from the app, which sets it, then mark again".into());
    };
    let now_us = (canlog_core::boot_ns() as i64 + off) / 1000;
    let now_ms = now_us / 1000;

    let id = m["id"].as_str().unwrap_or("").to_ascii_lowercase();
    if !is_uuid(&id) {
        return Err("id must be a uuid (the app makes a uuid7)".into());
    }
    let author = m["author"].as_str().unwrap_or("").trim().to_string();
    if author.is_empty() || author.chars().count() > 64 || author.chars().any(char::is_control) {
        return Err("author: your name, up to 64 characters".into());
    }
    {
        let marks = shared.marks.lock().unwrap();
        let Some(store) = &marks.store else {
            return Err(format!("marks are not available: {}", marks.error.as_deref().unwrap_or("not ready yet")));
        };
        if let Some(r) = store.get(&id) {
            return Ok(json!({"ok": true, "duplicate": true, "mark": r}));
        }
    }

    let op = m["op"].as_str().unwrap_or("");
    let on = m["on"].as_str().unwrap_or("");
    let scope = |on: &str| -> Result<(i64, i64, String, &'static str), String> {
        match on {
            "session" => {
                let start_ms = (clock.session_started_at as i64 + off) / 1_000_000;
                Ok((start_ms * 1000, now_us.max(start_ms * 1000), session_target(start_ms), "recording"))
            }
            "day" => {
                let d = today_start_ms(now_ms);
                let (t0, t1) = day_span_us(d);
                Ok((t0, t1, timefmt::day(d), "day"))
            }
            _ => Err("on must be \"session\" or \"day\"".into()),
        }
    };
    let empty = Map::new;
    let stored_add;
    let rec = match op {
        "set" => {
            let (t0_us, t1_us, target, on_kind) = scope(on)?;
            let attrs = attrs_of(&m["attrs"])?;
            if attrs.is_empty() {
                return Err("set needs at least one attr".into());
            }
            Rec { t0_us, t1_us, op, target, on_kind, ref_: "", kind: "", name: "", attrs, keys: vec![] }
        }
        "unset" => {
            let (t0_us, t1_us, target, on_kind) = scope(on)?;
            let keys: Vec<String> = m["keys"].as_array().map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect()).unwrap_or_default();
            if keys.is_empty() || keys.len() > MAX_ATTRS || !keys.iter().all(|k| is_key(k)) {
                return Err("unset needs keys (attr names)".into());
            }
            Rec { t0_us, t1_us, op, target, on_kind, ref_: "", kind: "", name: "", attrs: empty(), keys }
        }
        "add" => {
            let kind = m["kind"].as_str().unwrap_or("");
            let name = m["name"].as_str().unwrap_or("");
            if !is_kind(kind) {
                return Err("kind: a lowercase word (event, test, ...), not day or recording".into());
            }
            if !is_name(name) {
                return Err("name: letters, digits, _ . - (not digits only)".into());
            }
            let (Some(t0), Some(t1)) = (m["t0_ms"].as_i64(), m["t1_ms"].as_i64()) else {
                return Err("add needs t0_ms and t1_ms".into());
            };
            if t0 > t1 || t1 > now_ms + 60_000 || t0 < now_ms - 7 * 86_400_000 {
                return Err("the time range must be in the last 7 days, start before end".into());
            }
            let attrs = if m["attrs"].is_null() { empty() } else { attrs_of(&m["attrs"])? };
            let target = format!("{}/{}..{}", timefmt::day(t0), timefmt::hms(t0), timefmt::hms(t1));
            Rec { t0_us: t0 * 1000, t1_us: t1 * 1000, op, target, on_kind: "", ref_: "", kind, name, attrs, keys: vec![] }
        }
        "rm" => {
            let r = m["ref"].as_str().unwrap_or("").to_ascii_lowercase();
            stored_add = {
                let marks = shared.marks.lock().unwrap();
                marks.store.as_ref().and_then(|s| s.get(&r)).filter(|a| a["op"] == "add").cloned()
            };
            let Some(a) = &stored_add else { return Err("rm: no segment added with that id on this logger".into()) };
            let us = |k: &str| parse_iso_us(a[k].as_str().unwrap_or("")).unwrap_or(0);
            let kind = a["kind"].as_str().unwrap_or("");
            let at = a["target"].as_str().unwrap_or("");
            let target = format!("{}/{kind}:{}", at.get(..10).unwrap_or(at), a["name"].as_str().unwrap_or(""));
            Rec { t0_us: us("t0"), t1_us: us("t1"), op, target, on_kind: kind, ref_: a["id"].as_str().unwrap_or(""), kind: "", name: "", attrs: empty(), keys: vec![] }
        }
        _ => return Err("op must be set, unset, add or rm".into()),
    };

    let record = json!({
        "id": id,
        "author": author,
        "created": timefmt::iso_us(now_us),
        "t0": timefmt::iso_us(rec.t0_us),
        "t1": timefmt::iso_us(rec.t1_us),
        "op": rec.op,
        "target": rec.target,
        "on_kind": rec.on_kind,
        "ref": rec.ref_,
        "kind": rec.kind,
        "name": rec.name,
        "attrs": rec.attrs,
        "keys": rec.keys,
    });
    let mut marks = shared.marks.lock().unwrap();
    let store = marks.store.as_mut().ok_or("marks are not available")?;
    if let Some(r) = store.get(&id) {
        return Ok(json!({"ok": true, "duplicate": true, "mark": r}));
    }
    store.append(record.clone()).map_err(|e| format!("could not store the mark: {e}"))?;
    shared.marks_seq.store(store.next_seq(), Relaxed);
    Ok(json!({"ok": true, "mark": record}))
}

/// `2026-09-30T14:12:05.123456Z` → µs since the epoch (only the form we write).
fn parse_iso_us(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 27 || b[26] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, se, us) = (n(11..13)?, n(14..16)?, n(17..19)?, n(20..26)?);
    // days from civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3600 + mi * 60 + se) * 1_000_000) + us)
}

/// Latest-wins attrs of one target, from records oldest first.
fn current(recs: &[&Value], target: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for r in recs.iter().filter(|r| r["target"] == target && r["on_kind"] != "") {
        match r["op"].as_str() {
            Some("set") => {
                if let Some(a) = r["attrs"].as_object() {
                    out.extend(a.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
            Some("unset") => {
                for k in r["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str()) {
                    out.remove(k);
                }
            }
            _ => {}
        }
    }
    out
}

/// A day's records (default today), current values and presets.
pub fn list(shared: &Shared, cfg: &Config, day: Option<&str>) -> Value {
    let clock = shared.clock.lock().unwrap().clone();
    let now_ms = clock.offset_ns.map(|o| (canlog_core::boot_ns() as i64 + o) / 1_000_000);
    let today = now_ms.map(|t| timefmt::day(today_start_ms(t)));
    let day = match day.filter(|d| !d.is_empty()) {
        Some(d) if d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-' => Some(d.to_string()),
        Some(_) => return err("day must be YYYY-MM-DD"),
        None => today.clone(),
    };
    let session = match (clock.offset_ns, today.as_deref() == day.as_deref()) {
        (Some(off), true) => Some(session_target((clock.session_started_at as i64 + off) / 1_000_000)),
        _ => None,
    };
    let marks = shared.marks.lock().unwrap();
    let mut out = json!({
        "ok": true,
        "day": day,
        "presets": presets(cfg),
        "clock_set": clock.offset_ns.is_some(),
        "error": marks.error,
    });
    let Some(store) = &marks.store else {
        out["available"] = json!(false);
        return out;
    };
    let all: Vec<&Value> = store.records().collect();
    let on_day = |r: &&Value| day.as_deref().is_some_and(|d| r["t0"].as_str().is_some_and(|t| t.starts_with(d)));
    let recs: Vec<&Value> = all.iter().copied().filter(|r| on_day(r) || session.as_deref().is_some_and(|s| r["target"] == s)).collect();
    let removed: std::collections::HashSet<&str> = recs.iter().filter(|r| r["op"] == "rm").filter_map(|r| r["ref"].as_str()).collect();
    let events: Vec<&Value> = recs.iter().copied().filter(|r| r["op"] == "add" && !r["id"].as_str().is_some_and(|i| removed.contains(i))).collect();
    out["available"] = json!(true);
    out["count"] = json!(store.len());
    out["capacity"] = json!(store.capacity());
    out["seq"] = json!(store.next_seq());
    out["session"] = match &session {
        Some(s) => json!({"target": s, "attrs": current(&recs, s)}),
        None => Value::Null,
    };
    out["day_attrs"] = match &day {
        Some(d) => json!({"target": d, "attrs": current(&recs, d)}),
        None => Value::Null,
    };
    out["events"] = json!(events);
    out["records"] = json!(recs);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(is_key("tyres") && is_key("car_weight") && is_key("bus.can0") && !is_key("1x") && !is_key("a b"));
        assert!(is_kind("event") && !is_kind("day") && !is_kind("Event"));
        assert!(is_name("endurance") && is_name("cruise12-v1") && !is_name("12") && !is_name("a b"));
        assert!(is_uuid("01936d6e-8f3a-7b2c-9d4e-5f6a7b8c9d0e") && !is_uuid("x"));
    }

    #[test]
    fn times() {
        let ms = 1_764_589_925_123; // 2025-12-01T11:52:05.123Z
        assert_eq!(timefmt::iso_us(ms * 1000 + 456), "2025-12-01T11:52:05.123456Z");
        assert_eq!(parse_iso_us("2025-12-01T11:52:05.123456Z"), Some(ms * 1000 + 456));
        assert_eq!(session_target(ms), "2025-12-01/recording:115205");
        let (t0, t1) = day_span_us(today_start_ms(ms));
        assert_eq!(timefmt::iso_us(t0), "2025-12-01T00:00:00.000000Z");
        assert_eq!(timefmt::iso_us(t1), "2025-12-01T23:59:59.999999Z");
    }

    #[test]
    fn attrs() {
        let a = attrs_of(&json!({"tyres": " wet ", "weight": 290, "ok": true, "bus.can0": 1})).unwrap();
        assert_eq!(a["tyres"], "wet");
        assert_eq!(a["weight"], 290);
        assert_eq!(a["bus.can0"], "1");
        assert!(attrs_of(&json!({"can": "v4"})).is_err());
        assert!(attrs_of(&json!({"x": [1]})).is_err());
        assert!(attrs_of(&json!({"x": ""})).is_err());
        let t = attrs_of(&json!({"a": "290", "b": "0.203", "c": "'290'", "d": "080a1b1", "e": "0123", "f": "false", "g": "-1", "h": "wet", "bus.can0": "1", "i": "1.0"})).unwrap();
        assert_eq!(Value::Object(t), json!({"a": 290, "b": 0.203, "c": "290", "d": "080a1b1", "e": "0123", "f": false, "g": -1, "h": "wet", "bus.can0": "1", "i": 1.0}));
    }

    #[test]
    fn latest_wins() {
        let r = [
            json!({"target": "d", "on_kind": "day", "op": "set", "attrs": {"tyres": "wet", "w": 1}}),
            json!({"target": "d", "on_kind": "day", "op": "set", "attrs": {"tyres": "slick"}}),
            json!({"target": "d", "on_kind": "day", "op": "unset", "keys": ["w"]}),
            json!({"target": "e", "on_kind": "day", "op": "set", "attrs": {"tyres": "x"}}),
        ];
        let refs: Vec<&Value> = r.iter().collect();
        assert_eq!(Value::Object(current(&refs, "d")), json!({"tyres": "slick"}));
    }
}
