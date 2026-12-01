//! Stream v2 and raw session files: the ring's own records with a thin
//! framing, so a reader decodes a live stream and a downloaded file the
//! same way.
//!
//! ```text
//! message := kind u8 · len u32 (LE) · body[len]
//!
//! 'H' hello       JSON: who is talking (serial, car, ring_id, boot_id, ...)
//! 'C' chunk       records of one block (ring encoding, see format.rs)
//! 'W' watermark   live only, ~4 per second, also when the buses are silent
//! 'A' annotation  JSON: an ett annotation stored on the logger (a mark)
//!
//! 'C' body                                   (all little endian)
//!   0 boot_id u64        canlogd run that built the block (0: from the card)
//!   8 ordinal u64        block number within that run (NONE: from the card)
//!  16 seq u64            ring sequence number (NONE: not on the card yet)
//!  24 session u32        ring session id (0: not known yet)
//!  28 ring_id u32        (0: not known yet)
//!  32 flags u32          block flags (F_SESSION_START, F_TIME_VALID, ...)
//!  36 first_index u16    index of the first record below within the block
//!  38 count u16          number of records below
//!  40 base_ts_ns u64     record time = base_ts_ns + delta_us * 1000 (boot clock)
//!  48 utc_offset_ns i64  the session's offset (first sync), with F_TIME_VALID
//!  56 dropped u32        frames lost before the ring so far in the session
//!  60 last u8            1: the block is complete
//!  61 reserved [3]
//!  64 records            `count` records in ring encoding
//!
//! 'W' body
//!   0 boot_id u64
//!   8 boot_ns u64        no record earlier than this follows
//!  16 ordinal u64        the logger's cursor: next record goes to
//!  24 index u16            (ordinal, index)
//!  26 reserved u16
//!  28 session u32
//!  32 head_seq u64       blocks with seq < head_seq are on the card
//!  40 nruns u32
//!  44 reserved u32
//!  48 runs [nruns]       (ordinal u64, seq u64, count u64): blocks
//!                        ordinal..ordinal+count were sealed as seq..
//! ```
//!
//! A live client's cursor is (boot_id, ordinal, index) of the next record.
//! A chunk that starts after the cursor is a hole: the client was too slow
//! and lost data. Reconnecting with `from=<boot_id>:<ordinal>:<index>`, or
//! `from=seq:<seq>:<index>` after canlogd restarted, fills it from the
//! logger's memory or from the card.

use crate::format::{BlockHeader, HDR_LEN};
use std::io;

pub const HELLO: u8 = b'H';
pub const CHUNK: u8 = b'C';
pub const WATERMARK: u8 = b'W';
pub const ANNOTATION: u8 = b'A';

pub const NONE: u64 = u64::MAX;
pub const CHUNK_HDR: usize = 64;
pub const VERSION: u32 = 2;

/// One framed message.
pub fn msg(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + body.len());
    v.push(kind);
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(body);
    v
}

pub fn json_msg(kind: u8, v: &serde_json::Value) -> Vec<u8> {
    msg(kind, v.to_string().as_bytes())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkHead {
    pub boot_id: u64,
    pub ordinal: u64,
    pub seq: u64,
    pub session: u32,
    pub ring_id: u32,
    pub flags: u32,
    pub first_index: u16,
    pub count: u16,
    pub base_ts_ns: u64,
    pub utc_offset_ns: i64,
    pub dropped: u32,
    pub last: bool,
}

fn rd64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

impl ChunkHead {
    /// From a block header. `session` and `ring_id` are taken as given.
    pub fn of_block(h: &BlockHeader) -> ChunkHead {
        ChunkHead {
            boot_id: 0,
            ordinal: NONE,
            seq: NONE,
            session: h.session,
            ring_id: h.ring_id,
            flags: h.flags,
            first_index: 0,
            count: h.record_count,
            base_ts_ns: h.base_ts_ns,
            utc_offset_ns: h.utc_offset_ns,
            dropped: h.dropped,
            last: true,
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.boot_id.to_le_bytes());
        out.extend_from_slice(&self.ordinal.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.session.to_le_bytes());
        out.extend_from_slice(&self.ring_id.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.first_index.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(&self.base_ts_ns.to_le_bytes());
        out.extend_from_slice(&self.utc_offset_ns.to_le_bytes());
        out.extend_from_slice(&self.dropped.to_le_bytes());
        out.extend_from_slice(&[self.last as u8, 0, 0, 0]);
    }

    pub fn decode(b: &[u8]) -> Option<ChunkHead> {
        if b.len() < CHUNK_HDR {
            return None;
        }
        Some(ChunkHead {
            boot_id: rd64(b, 0),
            ordinal: rd64(b, 8),
            seq: rd64(b, 16),
            session: rd32(b, 24),
            ring_id: rd32(b, 28),
            flags: rd32(b, 32),
            first_index: rd16(b, 36),
            count: rd16(b, 38),
            base_ts_ns: rd64(b, 40),
            utc_offset_ns: rd64(b, 48) as i64,
            dropped: rd32(b, 56),
            last: b[60] != 0,
        })
    }
}

/// Byte offset of record `k` in a run of ring-encoded records.
pub fn record_offset(recs: &[u8], k: usize) -> usize {
    let mut o = 0;
    for _ in 0..k {
        if o + 8 > recs.len() {
            return recs.len();
        }
        o = (o + 8 + recs[o + 3] as usize).min(recs.len());
    }
    o
}

/// A 'C' message with the records of `recs` from record `skip` on.
pub fn chunk(head: &ChunkHead, recs: &[u8], skip: u16) -> Vec<u8> {
    let skip = skip.min(head.count);
    let o = record_offset(recs, skip as usize);
    let mut h = head.clone();
    h.first_index += skip;
    h.count -= skip;
    let mut body = Vec::with_capacity(CHUNK_HDR + recs.len() - o);
    h.encode(&mut body);
    body.extend_from_slice(&recs[o..]);
    msg(CHUNK, &body)
}

/// The records of a block buffer (sealed or not).
pub fn block_records<'a>(blk: &'a [u8], h: &BlockHeader) -> &'a [u8] {
    &blk[HDR_LEN..HDR_LEN + h.used as usize]
}

/// Split a 'C' message into its head and records.
pub fn parse_chunk(m: &[u8]) -> Option<(ChunkHead, &[u8])> {
    if m.len() < 5 + CHUNK_HDR || m[0] != CHUNK {
        return None;
    }
    let body = &m[5..];
    Some((ChunkHead::decode(body)?, &body[CHUNK_HDR..]))
}

/// One 'W' message.
#[allow(clippy::too_many_arguments)]
pub fn watermark(boot_id: u64, boot_ns: u64, ordinal: u64, index: u16, session: u32, head_seq: u64, runs: &[(u64, u64, u64)]) -> Vec<u8> {
    let mut b = Vec::with_capacity(48 + runs.len() * 24);
    b.extend_from_slice(&boot_id.to_le_bytes());
    b.extend_from_slice(&boot_ns.to_le_bytes());
    b.extend_from_slice(&ordinal.to_le_bytes());
    b.extend_from_slice(&index.to_le_bytes());
    b.extend_from_slice(&[0, 0]);
    b.extend_from_slice(&session.to_le_bytes());
    b.extend_from_slice(&head_seq.to_le_bytes());
    b.extend_from_slice(&(runs.len() as u32).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    for (o, s, n) in runs {
        b.extend_from_slice(&o.to_le_bytes());
        b.extend_from_slice(&s.to_le_bytes());
        b.extend_from_slice(&n.to_le_bytes());
    }
    msg(WATERMARK, &b)
}

/// Reads messages one at a time (tests, tools).
pub fn read_msg(r: &mut impl io::Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut h = [0u8; 5];
    match r.read_exact(&mut h) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(h[1..5].try_into().unwrap()) as usize;
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    Ok(Some((h[0], body)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::*;

    #[test]
    fn chunk_roundtrip_and_trim() {
        let mut buf = vec![0u8; BLOCK_SIZE];
        let mut b = BlockBuilder::new();
        for i in 0..5u8 {
            assert!(b.push(&mut buf, rt::CAN, 0, 0, 1_000_000_000 + i as u64 * 1000, &[&1u32.to_le_bytes(), &[1], &[i]]));
        }
        b.finish(&mut buf, BlockHeader { session: 3, ..Default::default() });
        let h = BlockHeader::parse(&buf);
        let mut head = ChunkHead::of_block(&h);
        head.boot_id = 9;
        head.ordinal = 4;
        let m = chunk(&head, block_records(&buf, &h), 2);
        let (ch, recs) = parse_chunk(&m).unwrap();
        assert_eq!((ch.first_index, ch.count, ch.ordinal, ch.session), (2, 3, 4, 3));
        let mut hb = h.clone();
        hb.used = recs.len() as u16;
        let mut tmp = vec![0u8; HDR_LEN];
        tmp.extend_from_slice(recs);
        let datas: Vec<u8> = RecordIter::new(&tmp, &hb)
            .map(|(_, r)| match r {
                Record::Can { data, .. } => data[0],
                _ => 255,
            })
            .collect();
        assert_eq!(datas, vec![2, 3, 4]);
        let mut rd = &m[..];
        let (k, body) = read_msg(&mut rd).unwrap().unwrap();
        assert_eq!((k, body.len()), (CHUNK, m.len() - 5));
    }
}
