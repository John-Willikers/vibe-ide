//! Fixed-capacity byte ring addressed by absolute stream offsets.
//!
//! Every byte ever pushed has an absolute offset (0 for the first byte).
//! The ring keeps only the newest `capacity` bytes: `start_offset..end_offset`.

use std::collections::VecDeque;

use bytes::Bytes;

/// 8 MiB: default PTY replay buffer per session.
pub const DEFAULT_RING_CAPACITY: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub struct Ring {
    buf: VecDeque<u8>,
    capacity: usize,
    start: u64,
    end: u64,
}

impl Ring {
    /// `capacity` must be non-zero.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "ring capacity must be non-zero");
        Self {
            // Grows on demand up to `capacity`; idle sessions stay small.
            buf: VecDeque::new(),
            capacity,
            start: 0,
            end: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Offset of the oldest byte still held.
    pub fn start_offset(&self) -> u64 {
        self.start
    }

    /// Total bytes ever pushed (offset one past the newest byte).
    pub fn end_offset(&self) -> u64 {
        self.end
    }

    pub fn push(&mut self, data: &[u8]) {
        self.end += data.len() as u64;
        // Only the last `capacity` bytes of `data` can survive.
        let data = &data[data.len().saturating_sub(self.capacity)..];
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
        self.buf.drain(..overflow);
        self.buf.extend(data);
        self.start = self.end - self.buf.len() as u64;
    }

    /// Bytes from absolute `offset` to the end. `None` if `offset` has been
    /// evicted (`< start_offset`) or lies in the future (`> end_offset`);
    /// empty if `offset == end_offset`.
    pub fn read_from(&self, offset: u64) -> Option<Bytes> {
        if offset < self.start || offset > self.end {
            return None;
        }
        let skip = (offset - self.start) as usize;
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(self.buf.len() - skip);
        if skip < a.len() {
            out.extend_from_slice(&a[skip..]);
            out.extend_from_slice(b);
        } else {
            out.extend_from_slice(&b[skip - a.len()..]);
        }
        Some(Bytes::from(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ring() {
        let r = Ring::new(8);
        assert_eq!((r.start_offset(), r.end_offset()), (0, 0));
        assert_eq!(r.read_from(0).unwrap(), Bytes::new());
        assert!(r.read_from(1).is_none());
    }

    #[test]
    fn push_and_read_within_capacity() {
        let mut r = Ring::new(16);
        r.push(b"hello ");
        r.push(b"world");
        assert_eq!((r.start_offset(), r.end_offset()), (0, 11));
        assert_eq!(&r.read_from(0).unwrap()[..], b"hello world");
        assert_eq!(&r.read_from(6).unwrap()[..], b"world");
        assert_eq!(r.read_from(11).unwrap().len(), 0);
        assert!(r.read_from(12).is_none());
    }

    #[test]
    fn wraparound_evicts_oldest() {
        let mut r = Ring::new(8);
        r.push(b"abcdef"); // 0..6
        r.push(b"ghij"); // 6..10 -> keeps 2..10
        assert_eq!((r.start_offset(), r.end_offset()), (2, 10));
        assert!(r.read_from(0).is_none());
        assert!(r.read_from(1).is_none());
        assert_eq!(&r.read_from(2).unwrap()[..], b"cdefghij");
        assert_eq!(&r.read_from(7).unwrap()[..], b"hij");
        r.push(b"klm");
        assert_eq!((r.start_offset(), r.end_offset()), (5, 13));
        assert_eq!(&r.read_from(5).unwrap()[..], b"fghijklm");
    }

    #[test]
    fn push_larger_than_capacity_keeps_tail() {
        let mut r = Ring::new(4);
        r.push(b"0123456789");
        assert_eq!((r.start_offset(), r.end_offset()), (6, 10));
        assert_eq!(&r.read_from(6).unwrap()[..], b"6789");
        assert_eq!(&r.read_from(8).unwrap()[..], b"89");
    }

    #[test]
    fn many_small_pushes_match_stream() {
        let mut r = Ring::new(1000);
        let mut all = Vec::new();
        for i in 0..5000u32 {
            let chunk = format!("{i},");
            all.extend_from_slice(chunk.as_bytes());
            r.push(chunk.as_bytes());
        }
        assert_eq!(r.end_offset(), all.len() as u64);
        assert_eq!(r.start_offset(), (all.len() - 1000) as u64);
        let from = r.start_offset() + 123;
        assert_eq!(&r.read_from(from).unwrap()[..], &all[from as usize..]);
    }
}
