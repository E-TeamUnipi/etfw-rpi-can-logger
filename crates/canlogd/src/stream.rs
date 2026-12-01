//! Stream v2, logger side (format: canlog_core::stream).
//!
//! The receive loop sends each batch of new records of the open block as a
//! 'C' chunk to every client, and a 'W' watermark ~4 times a second. It also
//! keeps the last RECENT_MAX finished blocks in memory (the bridge), and the
//! chunks of the open block so far. The writer records which ring seq each
//! block got (runs).
//!
//! Each client has a thread here with a cursor (ordinal, index): the next
//! record it should get. Chunks it already has are dropped or trimmed. When
//! a chunk starts after the cursor (the client's queue was full, or it
//! asked to resume), the gap is filled from the bridge, or from the card
//! for blocks that left the bridge. Only data that is in neither is lost,
//! and then the cursor shows the hole.

use crate::Shared;
use canlog_core::format::BlockHeader;
use canlog_core::proto::{err, ok};
use canlog_core::ring::{Ring, RingDevice};
use canlog_core::stream::{self, ChunkHead, NONE};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Duration;

/// Finished blocks kept in memory (~1 MiB at most).
pub const RECENT_MAX: usize = 256;
/// Messages queued per client before it starts losing them.
const CLIENT_QUEUE: usize = 1024;

pub struct Recent {
    pub ordinal: u64,
    /// As built (unsealed: `session` is the receive loop's local number).
    pub hdr: BlockHeader,
    pub recs: Vec<u8>,
}

#[derive(Default)]
pub struct Bridge {
    /// Finished blocks, consecutive ordinals.
    pub recent: VecDeque<Recent>,
    /// 'C' messages of the open block sent so far.
    pub open: Vec<Arc<Vec<u8>>>,
    pub open_ordinal: u64,
}

impl Bridge {
    pub fn finished(&mut self, r: Recent) {
        self.open_ordinal = r.ordinal + 1;
        self.open.clear();
        self.recent.push_back(r);
        while self.recent.len() > RECENT_MAX {
            self.recent.pop_front();
        }
    }
}

/// Which ring seq each finished block got: (first ordinal, first seq,
/// count) runs. A run breaks only when blocks are lost in RAM.
#[derive(Default)]
pub struct Runs {
    list: VecDeque<(u64, u64, u64)>,
    /// Runs dropped from the front (keeps `since` indices stable).
    dropped: u64,
}

impl Runs {
    pub fn add(&mut self, ord: u64, seq: u64) {
        if let Some(l) = self.list.back_mut() {
            if l.0 + l.2 == ord && l.1 + l.2 == seq {
                l.2 += 1;
                return;
            }
        }
        self.list.push_back((ord, seq, 1));
        if self.list.len() > 4096 {
            self.list.pop_front();
            self.dropped += 1;
        }
    }

    pub fn seq_of(&self, ord: u64) -> Option<u64> {
        self.list.iter().find(|r| ord >= r.0 && ord < r.0 + r.2).map(|r| r.1 + (ord - r.0))
    }

    pub fn ord_of(&self, seq: u64) -> Option<u64> {
        self.list.iter().find(|r| seq >= r.1 && seq < r.1 + r.2).map(|r| r.0 + (seq - r.1))
    }

    /// First sealed block with ordinal >= ord, as (ordinal, seq).
    pub fn at_or_after(&self, ord: u64) -> Option<(u64, u64)> {
        if let Some(s) = self.seq_of(ord) {
            return Some((ord, s));
        }
        self.list.iter().find(|r| r.0 > ord).map(|r| (r.0, r.1))
    }

    /// Runs from index `since` on (the last one again, as it may have grown),
    /// and the index to pass next time.
    pub fn since(&self, since: u64) -> (Vec<(u64, u64, u64)>, u64) {
        let start = since.saturating_sub(self.dropped) as usize;
        let v: Vec<_> = self.list.iter().skip(start).copied().collect();
        let next = (self.dropped + self.list.len() as u64).saturating_sub(1);
        (v, next.max(since))
    }
}

/// Send a message to every stream client. A full queue loses it (the
/// client fills the gap itself), a closed one is removed.
pub fn broadcast(shared: &Shared, m: Arc<Vec<u8>>) {
    shared.streams2.lock().unwrap().retain(|s| !matches!(s.try_send(m.clone()), Err(TrySendError::Disconnected(_))));
}

/// The 'H' message of a live stream: who is talking, and what time it is.
pub fn hello(shared: &Shared) -> Value {
    let st: Value = serde_json::from_str(&shared.status_json.lock().unwrap()).unwrap_or(Value::Null);
    json!({
        "v": stream::VERSION,
        "kind": "live",
        "boot_id": format!("{:016x}", shared.boot_id),
        "serial": shared.serial,
        "car": shared.car,
        "device": shared.device,
        "ring_id": format!("{:08x}", shared.ring_id.load(Relaxed)),
        "version": env!("CARGO_PKG_VERSION"),
        "session": st["session"],
        "time": st["time"],
    })
}

enum Start {
    Ordinal(u64, u16),
    Seq(u64, u16),
}

fn parse_from(shared: &Shared, from: Option<&str>) -> Result<Start, String> {
    let Some(f) = from.map(str::trim).filter(|f| !f.is_empty()) else {
        return Ok(Start::Ordinal(shared.bridge.lock().unwrap().open_ordinal, 0));
    };
    let parts: Vec<&str> = f.split(':').collect();
    let bad = || format!("bad cursor {f:?}: <boot_id>:<ordinal>:<index> or seq:<seq>:<index>");
    if parts.len() != 3 {
        return Err(bad());
    }
    let idx: u16 = parts[2].parse().map_err(|_| bad())?;
    let n: u64 = parts[1].parse().map_err(|_| bad())?;
    if parts[0] == "seq" {
        return Ok(Start::Seq(n, idx));
    }
    let boot = u64::from_str_radix(parts[0], 16).map_err(|_| bad())?;
    if boot != shared.boot_id {
        return Err(format!("the logger restarted since boot_id {:016x}: resume with from=seq:<seq>:<index>", boot));
    }
    Ok(Start::Ordinal(n, idx))
}

struct Client {
    w: UnixStream,
    shared: Arc<Shared>,
    /// Next record: (ordinal, index).
    next: (u64, u16),
    ring: Option<Ring<RingDevice>>,
}

impl Client {
    fn send(&mut self, m: &[u8]) -> io::Result<()> {
        self.w.write_all(m)
    }

    fn advance(&mut self, h: &ChunkHead) {
        self.next = if h.last { (h.ordinal + 1, 0) } else { (h.ordinal, h.first_index + h.count) };
    }

    /// Forward a chunk unless the client has it; on a gap, fill it first.
    fn chunk(&mut self, m: &[u8], may_fill: bool) -> io::Result<()> {
        let Some((h, recs)) = stream::parse_chunk(m) else { return Ok(()) };
        if h.ordinal == NONE {
            return self.send(m);
        }
        let (no, ni) = self.next;
        if h.ordinal < no {
            return Ok(());
        }
        if h.ordinal == no && h.first_index <= ni {
            let skip = ni - h.first_index;
            if skip >= h.count && !h.last {
                return Ok(());
            }
            if skip == 0 {
                self.send(m)?;
            } else {
                let t = stream::chunk(&h, recs, skip);
                self.send(&t)?;
            }
            self.advance(&h);
            return Ok(());
        }
        // a gap before this chunk
        if may_fill {
            self.fill()?;
            return self.chunk(m, false);
        }
        // lost for good: forward, the cursor shows the hole
        self.send(m)?;
        self.advance(&h);
        Ok(())
    }

    /// Bring the client up to the open block: from the bridge if it still
    /// has the cursor's block, otherwise from the card first.
    fn fill(&mut self) -> io::Result<()> {
        for _ in 0..16 {
            let mem: Option<Vec<Arc<Vec<u8>>>> = {
                let b = self.shared.bridge.lock().unwrap();
                let front = b.recent.front().map(|r| r.ordinal).unwrap_or(b.open_ordinal);
                (self.next.0 >= front).then(|| {
                    let mut v: Vec<Arc<Vec<u8>>> = b.recent.iter().filter(|r| r.ordinal >= self.next.0).map(|r| Arc::new(self.recent_chunk(r))).collect();
                    v.extend(b.open.iter().cloned());
                    v
                })
            };
            if let Some(v) = mem {
                for m in v {
                    self.chunk(&m, false)?;
                }
                return Ok(());
            }
            let at = self.shared.runs.lock().unwrap().at_or_after(self.next.0);
            match at {
                Some((o, s)) => {
                    let idx = if o == self.next.0 { self.next.1 } else { 0 };
                    if !self.disk(s, idx)? {
                        return Ok(());
                    }
                }
                None => return Ok(()),
            }
        }
        Ok(())
    }

    /// A finished block from the bridge, with what the writer added since.
    fn recent_chunk(&self, r: &Recent) -> Vec<u8> {
        let mut h = ChunkHead::of_block(&r.hdr);
        h.boot_id = self.shared.boot_id;
        h.ordinal = r.ordinal;
        h.seq = self.shared.runs.lock().unwrap().seq_of(r.ordinal).unwrap_or(NONE);
        let base = self.shared.session_base.load(Relaxed);
        h.session = if base > 0 { base + r.hdr.session } else { 0 };
        h.ring_id = self.shared.ring_id.load(Relaxed);
        stream::chunk(&h, &r.recs, 0)
    }

    /// Send blocks from the card, seq `from` up to what is written. Returns
    /// false if the card can't be read.
    fn disk(&mut self, from: u64, idx: u16) -> io::Result<bool> {
        if self.ring.is_none() {
            match RingDevice::open(&self.shared.ring_path, false) {
                Ok(d) if d.sb.is_some() => self.ring = Some(Ring::new(d)),
                _ => return Ok(false),
            }
        }
        let mut seq = from;
        loop {
            let head = self.shared.head_seq.load(Relaxed);
            if seq >= head {
                return Ok(true);
            }
            let ring = self.ring.as_mut().unwrap();
            seq = seq.max(ring.oldest_possible(head - 1));
            // a batch at a time: never holds a lock the writer needs while reading
            let last = (seq + 255).min(head - 1);
            let mut out: Vec<(ChunkHead, Vec<u8>)> = Vec::new();
            ring.for_each_block(seq, last, |h, blk| {
                let mut c = ChunkHead::of_block(h);
                c.seq = h.seq;
                out.push((c, stream::block_records(blk, h).to_vec()));
                Ok(true)
            })?;
            {
                let runs = self.shared.runs.lock().unwrap();
                for (c, _) in out.iter_mut() {
                    if let Some(o) = runs.ord_of(c.seq) {
                        c.boot_id = self.shared.boot_id;
                        c.ordinal = o;
                    }
                }
            }
            for (c, recs) in out {
                if c.ordinal != NONE && c.ordinal < self.next.0 {
                    continue;
                }
                let skip = if c.seq == from { idx } else { 0 };
                let m = stream::chunk(&c, &recs, skip);
                self.send(&m)?;
                if c.ordinal != NONE {
                    self.advance(&c);
                }
            }
            seq = last + 1;
        }
    }
}

/// One stream client, until it goes away.
pub fn serve(mut w: UnixStream, shared: Arc<Shared>, from: Option<String>) {
    let start = match parse_from(&shared, from.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            let _ = w.write_all(format!("{}\n", err(e)).as_bytes());
            return;
        }
    };
    let (tx, rx) = mpsc::sync_channel::<Arc<Vec<u8>>>(CLIENT_QUEUE);
    register(&shared, tx);
    let _ = w.set_write_timeout(Some(Duration::from_secs(10)));
    let mut c = Client { w, shared: shared.clone(), next: (0, 0), ring: None };
    let run = |c: &mut Client| -> io::Result<()> {
        c.send(format!("{}\n", ok()).as_bytes())?;
        c.send(&stream::json_msg(stream::HELLO, &hello(&c.shared)))?;
        match start {
            Start::Ordinal(o, i) => c.next = (o, i),
            Start::Seq(s, i) => {
                // blocks of this run that the card has advance the cursor;
                // after older ones, continue with this run's first block
                c.next = (0, 0);
                c.disk(s, i)?;
            }
        }
        c.fill()?;
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(m) if m.first() == Some(&stream::CHUNK) => c.chunk(&m, true)?,
                Ok(m) => c.send(&m)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    };
    let _ = run(&mut c);
    // the receive loop drops our sender on its next failed send
    shared.stream2_count.fetch_sub(1, Relaxed);
}

fn register(shared: &Shared, tx: SyncSender<Arc<Vec<u8>>>) {
    shared.streams2.lock().unwrap().push(tx);
    shared.stream2_count.fetch_add(1, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_map() {
        let mut r = Runs::default();
        for i in 0..5 {
            r.add(i, 100 + i);
        }
        // ordinal 5 lost in RAM, 6.. continue at seq 105
        r.add(6, 105);
        r.add(7, 106);
        assert_eq!(r.seq_of(3), Some(103));
        assert_eq!(r.seq_of(5), None);
        assert_eq!(r.ord_of(105), Some(6));
        assert_eq!(r.at_or_after(5), Some((6, 105)));
        let (v, n) = r.since(0);
        assert_eq!(v, vec![(0, 100, 5), (6, 105, 2)]);
        assert_eq!(n, 1);
        let (v, _) = r.since(n);
        assert_eq!(v, vec![(6, 105, 2)]);
    }
}
