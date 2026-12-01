//! Marks: ett annotation records (immutable, one per mark) on their own small
//! ring partition (p4), apart from the CAN ring so listing them never reads
//! the whole card.
//!
//! Same superblock as the CAN ring; then one record per 4 KiB data block, at
//! data position `seq % N`. A torn or foreign block fails its CRC, ring id or
//! position check and is skipped. When the ring is full the oldest record is
//! overwritten (16 MiB holds 4095 marks; ett has them after `ett pull`).
//!
//! ```text
//! data block
//!   0 magic "CLM1"   4 version u8   5 reserved   6 len u16   8 seq u64
//!  16 ring_id u32   20 crc32 over bytes 0..20 and the payload
//!  24 payload: one annotation as compact JSON (len bytes)
//! ```

use crate::format::BLOCK_SIZE;
use crate::ring::{AlignedBuf, BlockStore, RingDevice};
use serde_json::Value;
use std::collections::HashSet;
use std::io;
use std::path::Path;

const MAGIC: [u8; 4] = *b"CLM1";
const VERSION: u8 = 1;
const HDR: usize = 24;
/// Largest record, in bytes of compact JSON.
pub const RECORD_MAX: usize = BLOCK_SIZE - HDR;

pub struct MarksStore {
    dev: RingDevice,
    /// (seq, record), oldest first
    recs: Vec<(u64, Value)>,
    ids: HashSet<String>,
    next_seq: u64,
}

fn encode(seq: u64, ring_id: u32, payload: &[u8], out: &mut [u8]) {
    out.fill(0);
    out[0..4].copy_from_slice(&MAGIC);
    out[4] = VERSION;
    out[6..8].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    out[8..16].copy_from_slice(&seq.to_le_bytes());
    out[16..20].copy_from_slice(&ring_id.to_le_bytes());
    out[HDR..HDR + payload.len()].copy_from_slice(payload);
    let mut h = crc32fast::Hasher::new();
    h.update(&out[0..20]);
    h.update(payload);
    let crc = h.finalize();
    out[20..24].copy_from_slice(&crc.to_le_bytes());
}

/// (seq, payload) of a valid block at data position `pos` of a ring of `n` blocks.
fn decode(b: &[u8], ring_id: u32, pos: u64, n: u64) -> Option<(u64, &[u8])> {
    if b[0..4] != MAGIC || b[4] != VERSION {
        return None;
    }
    let len = u16::from_le_bytes([b[6], b[7]]) as usize;
    let seq = u64::from_le_bytes(b[8..16].try_into().unwrap());
    if len > RECORD_MAX || u32::from_le_bytes(b[16..20].try_into().unwrap()) != ring_id || seq % n != pos {
        return None;
    }
    let payload = &b[HDR..HDR + len];
    let mut h = crc32fast::Hasher::new();
    h.update(&b[0..20]);
    h.update(payload);
    (h.finalize() == u32::from_le_bytes(b[20..24].try_into().unwrap())).then_some((seq, payload))
}

impl MarksStore {
    /// Open the marks ring, formatting it if it has no valid superblock, and
    /// read every record into memory.
    pub fn open(path: &Path, now_utc_ms: i64) -> io::Result<MarksStore> {
        let mut dev = RingDevice::open(path, true)?;
        if dev.sb.is_none() {
            let id = (crate::realtime_ns() as u32) ^ std::process::id().rotate_left(16) ^ 0x4d41_524b;
            dev.format(id.max(1), now_utc_ms)?;
        }
        let (n, ring_id) = (dev.data_blocks(), dev.ring_id());
        let mut recs = Vec::new();
        const CHUNK: u64 = 64;
        let mut buf = AlignedBuf::new(CHUNK as usize * BLOCK_SIZE);
        let mut pos = 0;
        while pos < n {
            let cnt = CHUNK.min(n - pos);
            let bytes = cnt as usize * BLOCK_SIZE;
            dev.read_at(pos, &mut buf[..bytes])?;
            for i in 0..cnt {
                let b = &buf[i as usize * BLOCK_SIZE..(i as usize + 1) * BLOCK_SIZE];
                if let Some((seq, payload)) = decode(b, ring_id, pos + i, n) {
                    if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                        recs.push((seq, v));
                    }
                }
            }
            pos += cnt;
        }
        recs.sort_by_key(|r| r.0);
        // a stale block from before the last wrap can survive next to newer ones
        // only if it is within N of the newest: keep exactly the last N
        let next_seq = recs.last().map(|r| r.0 + 1).unwrap_or(0);
        recs.retain(|r| r.0 + n >= next_seq);
        let ids = recs.iter().filter_map(|r| r.1["id"].as_str().map(str::to_string)).collect();
        Ok(MarksStore { dev, recs, ids, next_seq })
    }

    /// Append one record (written through to the card before returning).
    pub fn append(&mut self, rec: Value) -> io::Result<()> {
        let payload = serde_json::to_vec(&rec).map_err(io::Error::other)?;
        if payload.len() > RECORD_MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("mark too large ({} bytes, max {RECORD_MAX})", payload.len())));
        }
        let n = self.capacity();
        let seq = self.next_seq;
        let mut buf = AlignedBuf::block();
        encode(seq, self.dev.ring_id(), &payload, &mut buf);
        self.dev.write_blocks(seq % n, &[&buf])?;
        self.next_seq += 1;
        while self.recs.first().is_some_and(|r| r.0 + n <= seq) {
            let (_, old) = self.recs.remove(0);
            if let Some(id) = old["id"].as_str() {
                self.ids.remove(id);
            }
        }
        if let Some(id) = rec["id"].as_str() {
            self.ids.insert(id.to_string());
        }
        self.recs.push((seq, rec));
        Ok(())
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    pub fn get(&self, id: &str) -> Option<&Value> {
        if !self.contains(id) {
            return None;
        }
        self.recs.iter().rev().find(|r| r.1["id"].as_str() == Some(id)).map(|r| &r.1)
    }

    /// Every record kept, oldest first.
    pub fn records(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.recs.iter().map(|r| &r.1)
    }

    pub fn len(&self) -> usize {
        self.recs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.recs.is_empty()
    }

    /// Sequence number of the next record: changes whenever one is added.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Records the ring holds before the oldest is overwritten.
    pub fn capacity(&self) -> u64 {
        self.dev.data_blocks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str, blocks: u64) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("canlog-marks-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        std::fs::File::create(&p).unwrap().set_len(blocks * BLOCK_SIZE as u64).unwrap();
        p
    }

    #[test]
    fn append_reopen_wrap() {
        let p = tmp("wrap", 17); // superblock + 16 records
        let mut s = MarksStore::open(&p, 0).unwrap();
        assert_eq!(s.capacity(), 16);
        for i in 0..20 {
            s.append(json!({"id": format!("id{i}"), "op": "set"})).unwrap();
        }
        assert_eq!(s.len(), 16);
        assert!(!s.contains("id3") && s.contains("id4") && s.contains("id19"));
        drop(s);
        let s = MarksStore::open(&p, 0).unwrap();
        assert_eq!(s.len(), 16);
        assert_eq!(s.next_seq(), 20);
        assert_eq!(s.records().next().unwrap()["id"], "id4");
        assert_eq!(s.get("id19").unwrap()["op"], "set");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn torn_block_is_skipped() {
        use std::os::unix::fs::FileExt;
        let p = tmp("torn", 32);
        let mut s = MarksStore::open(&p, 0).unwrap();
        for i in 0..3 {
            s.append(json!({"id": format!("id{i}")})).unwrap();
        }
        drop(s);
        // corrupt the payload of record 1 (data position 1 = device block 2)
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.write_all_at(b"XX", 2 * BLOCK_SIZE as u64 + HDR as u64 + 2).unwrap();
        let s = MarksStore::open(&p, 0).unwrap();
        let ids: Vec<_> = s.records().map(|r| r["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids, ["id0", "id2"]);
        assert_eq!(s.next_seq(), 3);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn too_large() {
        let p = tmp("large", 32);
        let mut s = MarksStore::open(&p, 0).unwrap();
        assert!(s.append(json!({"id": "x", "note": "a".repeat(5000)})).is_err());
        let _ = std::fs::remove_file(&p);
    }
}
