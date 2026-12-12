// SPDX-License-Identifier: MIT OR Apache-2.0
//! The console's byte ring, hardware-free so it is tested on the host.
//!
//! One stream, two readers. The drain reads every byte for the tap and a
//! UART, and producers wait or shed for it alone. A USB port, which with no
//! host never empties, reads the same bytes at its own pace: a write that
//! overtakes it takes its oldest whole lines, and a mark says how much went.

use core::fmt::Write as _;

use heapless::String;

use super::markers;

/// Ring capacity. ~50 lines × 80 B, enough for a message-only panic plus the
/// context before it, and for the boot a late USB host attaches to.
pub(crate) const RING_SIZE: usize = 4096;
/// An index into the ring, wrapped: [`RING_SIZE`] is a power of two.
const MASK: usize = RING_SIZE - 1;
const _: () = assert!(RING_SIZE.is_power_of_two());

/// A length that fits a word: every length here is at most [`RING_SIZE`].
fn len_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The ring index of stream position `at`.
fn index(at: u32) -> usize {
    at as usize & MASK
}

/// Shed gaps a reader has not reached yet. Beyond this a new gap merges into
/// the last one, so its marker then sits at the earlier position.
const MAX_GAPS: usize = 4;

/// Bytes shed at one stream position: each reader reports them when it gets
/// there, not when it happens to read the counter.
#[derive(Clone, Copy)]
struct Gap {
    at: u32,
    bytes: u32,
    /// Its number in the order gaps arose: a reader has reported every gap
    /// below its `next_gap`.
    seq: u32,
}

/// Whether `cursor` has yet to report `g`: gap numbers are compared in
/// wrapping order, and fewer than half the range apart.
fn unreported(g: &Gap, cursor: Cursor) -> bool {
    g.seq.wrapping_sub(cursor.next_gap) < 1 << 31
}

/// Where a reader stands in the stream.
#[derive(Clone, Copy)]
struct Cursor {
    at: u32,
    next_gap: u32,
}

/// The USB port's reader, and the mark it owes the port.
struct Port {
    cursor: Cursor,
    /// Bytes overtaken by writes that no mark reports yet.
    evicted: u32,
    /// Shed bytes of gaps forgotten before the port reached them.
    early_shed: u32,
    /// The mark due before the next byte, and how much of it the port took.
    mark: String<48>,
    mark_sent: usize,
    /// Bytes the `UNREAD` mark in `mark` reports, while none of it is sent: a
    /// later eviction then grows it instead of adding a second mark.
    marked: u32,
}

/// Byte ring with overwrite-on-full. Single struct held inside the mutex.
pub(crate) struct Ring {
    buf: [u8; RING_SIZE],
    /// Stream position of the next byte written: bytes ever written, wrapping.
    written: u32,
    drain: Cursor,
    /// Bytes the drain never read because a panic wrote over them. The drain
    /// turns this into a VISIBLE `[CONSOLE-DROP …]` marker. Saturates.
    dropped: u32,
    port: Option<Port>,
    /// Whole log lines refused because they did not fit, by where they would
    /// have gone. Distinct from `dropped`: nothing queued was harmed, the
    /// console shed load.
    gaps: heapless::Deque<Gap, MAX_GAPS>,
    gap_seq: u32,
}

impl Ring {
    pub(crate) const fn new() -> Self {
        Self {
            buf: [0; RING_SIZE],
            written: 0,
            drain: Cursor { at: 0, next_gap: 0 },
            dropped: 0,
            port: None,
            gaps: heapless::Deque::new(),
            gap_seq: 0,
        }
    }

    /// Append `bytes`; on full, the **oldest** bytes are overwritten. Always
    /// succeeds — no return value, no error path, no waiting. Each byte the
    /// drain loses bumps `dropped` so it can flag the loss.
    ///
    /// Overwriting cuts whichever line the drain is in half, so this is
    /// reserved for the panic path, where getting the message out outranks
    /// whatever was queued. Ordinary logging goes through [`Ring::write_line`].
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        let n = len_u32(bytes.len());
        // Positions before `keep_from` are written over by these bytes.
        let keep_from = self.written.wrapping_add(n).wrapping_sub(len_u32(RING_SIZE));
        let over = len_u32(self.used().saturating_add(bytes.len()).saturating_sub(RING_SIZE));
        if over > 0 {
            self.dropped = self.dropped.saturating_add(over);
            self.drain.at = keep_from;
        }
        self.evict_port_before(keep_from, bytes);
        let kept = bytes.get(bytes.len().saturating_sub(RING_SIZE)..).unwrap_or(&[]);
        let start = self.written.wrapping_add(n).wrapping_sub(len_u32(kept.len()));
        let (front, back) = self.buf.split_at_mut(index(start));
        for (dst, &src) in back.iter_mut().chain(front).zip(kept) {
            *dst = src;
        }
        self.written = self.written.wrapping_add(n);
    }

    /// Append `bytes` only if the whole slice fits; otherwise drop it and count
    /// the loss. Never blocks, so the hot log path keeps its guarantee to
    /// time-critical producers, and never overwrites the drain's bytes — which
    /// is what makes `send_line`'s reservation hold: bytes already queued cannot
    /// be cut in half by a later log line. Dropping the incoming line rather
    /// than the oldest also keeps the ring whole-lines-only, so the drain never
    /// sees a truncated record.
    ///
    /// Note what this inverts: under sustained overflow the surviving lines are
    /// the OLD end, not the recent one. `[CONSOLE-SHED …]` is what says the
    /// tail is missing; a panic is unaffected, since it overwrites.
    pub(crate) fn write_line(&mut self, bytes: &[u8]) -> bool {
        if self.free() < bytes.len() {
            self.shed_here(len_u32(bytes.len()));
            return false;
        }
        self.write(bytes);
        true
    }

    /// Read + reset the drain's overwritten-byte counter.
    #[cfg(any(test, feature = "console"))]
    pub(crate) fn take_dropped(&mut self) -> u32 {
        core::mem::take(&mut self.dropped)
    }

    /// Record `bytes` shed at the current write position. Consecutive sheds
    /// share one gap, so a flood is one marker however many lines it loses.
    fn shed_here(&mut self, bytes: u32) {
        let at = self.written;
        let drain = self.drain;
        if self.gaps.is_full() && self.gaps.back().is_some_and(|g| !unreported(g, drain)) {
            self.forget_oldest_gap();
        }
        let full = self.gaps.is_full();
        match self.gaps.back_mut() {
            Some(g) if g.at == at || full => g.bytes = g.bytes.saturating_add(bytes),
            _ => {
                let _fits = self.gaps.push_back(Gap { at, bytes, seq: self.gap_seq });
                self.gap_seq = self.gap_seq.wrapping_add(1);
            }
        }
    }

    /// Make room in a queue the drain has reported all of: the port alone still
    /// owes the oldest gap, and reports it early, where it stands.
    fn forget_oldest_gap(&mut self) {
        let Some(g) = self.gaps.pop_front() else { return };
        if let Some(port) = self.port.as_mut()
            && unreported(&g, port.cursor)
        {
            port.early_shed = port.early_shed.saturating_add(g.bytes);
            port.cursor.next_gap = g.seq.wrapping_add(1);
        }
    }

    /// The first gap `cursor` has not reported, and the bytes to it: 0 once
    /// the cursor reached it, or passed it because a write moved the cursor on.
    fn next_gap(&self, cursor: Cursor) -> Option<(Gap, usize)> {
        let g = *self.gaps.iter().find(|g| unreported(g, cursor))?;
        let used = self.written.wrapping_sub(cursor.at) as usize;
        let d = g.at.wrapping_sub(cursor.at) as usize;
        Some((g, if d > used { 0 } else { d }))
    }

    /// The bytes of every gap `cursor` stands at, once.
    fn take_gaps_at(&mut self, mut cursor: Cursor) -> (Cursor, u32) {
        let mut bytes = 0u32;
        while let Some((g, 0)) = self.next_gap(cursor) {
            bytes = bytes.saturating_add(g.bytes);
            cursor.next_gap = g.seq.wrapping_add(1);
        }
        (cursor, bytes)
    }

    /// Forget the gaps every reader has reported.
    fn prune_gaps(&mut self) {
        while let Some(g) = self.gaps.front() {
            let reported = !unreported(g, self.drain) && self.port.as_ref().is_none_or(|p| !unreported(g, p.cursor));
            if !reported {
                return;
            }
            let _ = self.gaps.pop_front();
        }
    }

    /// The bytes shed where the drain now stands, once. Taken before reading
    /// on, so the marker goes out exactly at the discontinuity.
    #[cfg(any(test, feature = "console"))]
    pub(crate) fn take_shed(&mut self) -> u32 {
        let (drain, bytes) = self.take_gaps_at(self.drain);
        self.drain = drain;
        self.prune_gaps();
        bytes
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.used() == 0
    }

    /// Bytes the drain has not read.
    pub(crate) fn used(&self) -> usize {
        self.written.wrapping_sub(self.drain.at) as usize
    }

    /// Free bytes available before overwrite-on-full would discard data.
    pub(crate) fn free(&self) -> usize {
        RING_SIZE.saturating_sub(self.used())
    }

    /// The readable bytes from `at` on, up to the ring's end and `limit`.
    fn contiguous(&self, at: u32, limit: usize) -> &[u8] {
        let used = self.written.wrapping_sub(at) as usize;
        let start = index(at);
        let n = used.min(RING_SIZE.saturating_sub(start)).min(limit);
        self.buf.get(start..).and_then(|b| b.get(..n)).unwrap_or(&[])
    }

    /// Copy up to `dst.len()` of the drain's bytes into `dst` and move it on.
    /// Bytes are taken from a single contiguous slice — if the ring wraps, the
    /// caller gets the rest on the next call — and never across a pending gap,
    /// which [`Ring::take_shed`] must report first. Returns bytes copied.
    #[cfg(any(test, feature = "console"))]
    pub(crate) fn read_and_consume(&mut self, dst: &mut [u8]) -> usize {
        let to_gap = self.next_gap(self.drain).map_or(usize::MAX, |(_, d)| d);
        let src = self.contiguous(self.drain.at, dst.len().min(to_gap));
        let n = src.len();
        for (d, &s) in dst.iter_mut().zip(src) {
            *d = s;
        }
        self.drain.at = self.drain.at.wrapping_add(len_u32(n));
        n
    }

    /// Give a USB port its own reader, from where the drain stands: the boot
    /// logged before the port came up is the port's too.
    #[cfg(any(test, feature = "esp32s3"))]
    pub(crate) fn attach_port(&mut self) {
        let cursor = self.drain;
        self.port = Some(Port { cursor, evicted: 0, early_shed: 0, mark: String::new(), mark_sent: 0, marked: 0 });
    }

    /// Before `bytes` go in at the write position, move the port past what they
    /// overwrite: to the end of a line, so it never resumes mid-line.
    fn evict_port_before(&mut self, keep_from: u32, bytes: &[u8]) {
        let Some(port) = self.port.as_ref() else { return };
        let unread = self.written.wrapping_sub(port.cursor.at) as usize;
        if unread.saturating_add(bytes.len()) <= RING_SIZE {
            return;
        }
        // The last byte to go is `keep_from - 1`: the line it is in goes too.
        let to = self
            .line_end(keep_from.wrapping_sub(1), self.written)
            .unwrap_or_else(|| self.written.wrapping_add(len_u32(Self::resume_in(keep_from, self.written, bytes))));
        self.evict_port_to(to);
    }

    /// Where in `bytes`, written at `written`, a port resumes whose line runs
    /// into them: after the first line end past the bytes it loses.
    fn resume_in(keep_from: u32, written: u32, bytes: &[u8]) -> usize {
        let ahead = keep_from.wrapping_sub(written);
        let lost_new = if ahead < 1 << 31 { (ahead as usize).min(bytes.len()) } else { 0 };
        let search_from = lost_new.saturating_sub(1);
        bytes
            .get(search_from..)
            .and_then(|rest| rest.iter().position(|&b| b == b'\n'))
            .map_or(bytes.len(), |i| search_from.saturating_add(i).saturating_add(1))
            .max(lost_new)
    }

    /// The position after the first line end at or after `from`, before `to`.
    fn line_end(&self, from: u32, to: u32) -> Option<u32> {
        let span = to.wrapping_sub(from) as usize;
        if span > RING_SIZE {
            return None;
        }
        (0..len_u32(span))
            .map(|i| from.wrapping_add(i))
            .find(|&p| self.buf.get(index(p)) == Some(&b'\n'))
            .map(|p| p.wrapping_add(1))
    }

    fn evict_port_to(&mut self, to: u32) {
        let Some(port) = self.port.as_mut() else { return };
        let n = to.wrapping_sub(port.cursor.at);
        port.cursor.at = to;
        if n == 0 {
            return;
        }
        // A mark not begun yet sits right before these bytes: it grows.
        if port.mark_sent == 0 && port.marked > 0 {
            port.marked = port.marked.saturating_add(n);
            port.render(markers::UNREAD);
        } else {
            port.evicted = port.evicted.saturating_add(n);
        }
    }

    /// What the port is to take next: a mark if one is due, else its oldest
    /// contiguous bytes up to the next gap. Empty when nothing is due.
    #[cfg(any(test, feature = "esp32s3"))]
    pub(crate) fn port_pending(&mut self) -> &[u8] {
        let Some(port) = self.port.as_ref() else { return &[] };
        if port.mark_sent >= port.mark.len() {
            if port.evicted > 0 {
                let Some(port) = self.port.as_mut() else { return &[] };
                port.marked = core::mem::take(&mut port.evicted);
                port.render(markers::UNREAD);
            } else {
                let (cursor, at_gap) = self.take_gaps_at(port.cursor);
                self.prune_gaps();
                let Some(port) = self.port.as_mut() else { return &[] };
                port.cursor = cursor;
                let shed = at_gap.saturating_add(core::mem::take(&mut port.early_shed));
                if shed > 0 {
                    port.marked = shed;
                    port.render(markers::SHED);
                    port.marked = 0;
                }
            }
        }
        let Some(port) = self.port.as_ref() else { return &[] };
        if let Some(rest) = port.mark.as_bytes().get(port.mark_sent..)
            && !rest.is_empty()
        {
            return rest;
        }
        let cursor = port.cursor;
        let to_gap = self.next_gap(cursor).map_or(usize::MAX, |(_, d)| d);
        self.contiguous(cursor.at, to_gap)
    }

    /// The port took the first `n` bytes of [`Ring::port_pending`].
    #[cfg(any(test, feature = "esp32s3"))]
    pub(crate) fn port_consume(&mut self, n: usize) {
        let written = self.written;
        let Some(port) = self.port.as_mut() else { return };
        if port.mark_sent < port.mark.len() {
            port.mark_sent = port.mark_sent.saturating_add(n);
            if n > 0 {
                port.marked = 0;
            }
            return;
        }
        let unread = written.wrapping_sub(port.cursor.at) as usize;
        port.cursor.at = port.cursor.at.wrapping_add(len_u32(n.min(unread)));
    }

    /// Nothing is due to the port: no bytes, no gap and no mark.
    #[cfg(any(test, feature = "esp32s3"))]
    pub(crate) fn port_is_empty(&self) -> bool {
        self.port.as_ref().is_none_or(|p| {
            p.cursor.at == self.written
                && p.evicted == 0
                && p.early_shed == 0
                && p.mark_sent >= p.mark.len()
                && self.next_gap(p.cursor).is_none()
        })
    }
}

impl Port {
    fn render(&mut self, what: &str) {
        self.mark.clear();
        self.mark_sent = 0;
        let _ = write!(self.mark, "\r\n{what} {}B]\r\n", self.marked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(r: &mut Ring) -> Vec<u8> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 64];
        loop {
            let n = r.read_and_consume(&mut chunk);
            if n == 0 {
                return out;
            }
            out.extend_from_slice(&chunk[..n]);
        }
    }

    /// What a port taking `step` bytes at a time receives.
    fn take_port(r: &mut Ring, step: usize) -> String<8192> {
        let mut out = String::new();
        loop {
            let p = r.port_pending();
            if p.is_empty() {
                return out;
            }
            let n = p.len().min(step);
            out.push_str(core::str::from_utf8(&p[..n]).unwrap()).unwrap();
            r.port_consume(n);
        }
    }

    fn with_port() -> Ring {
        let mut r = Ring::new();
        r.attach_port();
        r
    }

    #[test]
    fn a_write_that_wraps_reads_back_in_order() {
        let mut r = Ring::new();
        let pad = vec![b'x'; RING_SIZE - 3];
        r.write(&pad);
        assert_eq!(drain(&mut r), pad);
        r.write(b"abcdef");
        assert_eq!(r.used(), 6);
        assert_eq!(drain(&mut r), b"abcdef");
    }

    #[test]
    fn an_exact_fill_is_full_not_empty() {
        let mut r = Ring::new();
        r.write(&vec![b'y'; RING_SIZE]);
        assert_eq!(r.free(), 0);
        assert!(!r.is_empty());
        assert_eq!(r.take_dropped(), 0);
    }

    #[test]
    fn overflow_overwrites_the_oldest_and_counts_it() {
        let mut r = Ring::new();
        r.write(&vec![b'a'; RING_SIZE - 2]);
        r.write(b"bcde");
        assert_eq!(r.take_dropped(), 2);
        let out = drain(&mut r);
        assert_eq!(out.len(), RING_SIZE);
        assert_eq!(&out[out.len() - 4..], b"bcde");
    }

    #[test]
    fn a_write_larger_than_the_ring_keeps_its_newest_bytes() {
        let mut r = Ring::new();
        let big: Vec<u8> = (0..RING_SIZE + 10).map(|i| u8::try_from(i % 251).unwrap()).collect();
        r.write(&big);
        assert_eq!(r.take_dropped(), 10);
        assert_eq!(drain(&mut r), &big[10..]);
    }

    #[test]
    fn a_shed_is_reported_where_it_happened_not_before() {
        let mut r = Ring::new();
        r.write(b"old\n");
        r.write(&vec![b'f'; RING_SIZE - 8]);
        assert!(!r.write_line(b"lost line\n"));
        assert!(!r.write_line(b"lost too\n"));
        assert_eq!(r.take_shed(), 0, "bytes queued before the loss come first");
        let before = drain(&mut r);
        assert_eq!(before.len(), RING_SIZE - 4);
        assert_eq!(r.take_shed(), 19, "both sheds are one gap, reported at it");
        assert!(r.write_line(b"after\n"));
        assert_eq!(drain(&mut r), b"after\n");
        assert_eq!(r.take_shed(), 0, "reported once");
    }

    #[test]
    fn separate_losses_are_separate_gaps_in_order() {
        let mut r = Ring::new();
        r.write(&vec![b'a'; RING_SIZE]);
        assert!(!r.write_line(b"x\n"));
        let mut chunk = [0u8; 100];
        assert_eq!(r.read_and_consume(&mut chunk), 100);
        assert!(r.write_line(b"kept\n"));
        r.write(&vec![b'b'; r.free()]);
        assert!(!r.write_line(b"yz\n"));
        assert_eq!(drain(&mut r).len(), RING_SIZE - 100, "stops at the first gap");
        assert_eq!(r.take_shed(), 2);
        let between = drain(&mut r);
        assert!(between.starts_with(b"kept\n"));
        assert_eq!(r.take_shed(), 3);
    }

    #[test]
    fn write_line_sheds_what_does_not_fit_whole() {
        let mut r = Ring::new();
        r.write(&vec![b'a'; RING_SIZE - 3]);
        assert!(!r.write_line(b"four"));
        assert!(r.write_line(b"two"));
        assert_eq!(r.free(), 0);
        assert_eq!(drain(&mut r).len(), RING_SIZE - 3);
        assert_eq!(r.take_shed(), 4);
        assert_eq!(drain(&mut r), b"two");
    }

    #[test]
    fn a_port_that_keeps_up_gets_every_byte_in_order() {
        let mut r = with_port();
        r.write(b"one\r\n");
        assert_eq!(take_port(&mut r, 3), "one\r\n");
        r.write(b"two\r\n");
        assert_eq!(take_port(&mut r, 64), "two\r\n");
        assert!(r.port_is_empty());
    }

    /// The boot a late host attaches to arrives whole while it fits, and the
    /// drain reading it all first changes nothing for the port.
    #[test]
    fn lines_wait_for_a_port_that_takes_nothing_while_they_fit() {
        let mut r = with_port();
        for l in ["identity: x\r\n", "banner\r\n", "[bc] previous panic\r\n"] {
            assert!(r.write_line(l.as_bytes()));
        }
        drain(&mut r);
        assert_eq!(take_port(&mut r, 5), "identity: x\r\nbanner\r\n[bc] previous panic\r\n");
    }

    /// Overtaken, it loses its oldest WHOLE lines and says so where they were.
    #[test]
    fn an_overtaken_port_loses_its_oldest_whole_lines_and_marks_them() {
        let mut r = with_port();
        let line = |c: u8| {
            let mut l = vec![c; 1023];
            l.push(b'\n');
            l
        };
        for &c in b"abcd" {
            r.write(&line(c));
            drain(&mut r);
        }
        assert!(r.write_line(b"eeeeeeeee\n"));
        let got = take_port(&mut r, 100);
        assert!(got.starts_with("\r\n[CONSOLE-UNREAD 1024B]\r\nbbb"), "{}", &got[..40]);
        assert!(got.ends_with("ddd\neeeeeeeee\n"));
        assert_eq!(r.take_dropped(), 0, "the drain kept up: nothing dropped for it");
    }

    /// Losses in a row before the port takes anything are one mark.
    #[test]
    fn losses_before_the_port_takes_the_mark_are_one_mark() {
        let mut r = with_port();
        let line = |c: u8| {
            let mut l = vec![c; 1023];
            l.push(b'\n');
            l
        };
        for &c in b"abcde" {
            r.write(&line(c));
            drain(&mut r);
        }
        let _ = r.port_pending(); // the mark is rendered, none of it taken
        r.write(&line(b'f'));
        drain(&mut r);
        let got = take_port(&mut r, 4096);
        assert!(got.starts_with("\r\n[CONSOLE-UNREAD 2048B]\r\nccc"), "{}", &got[..40]);
    }

    /// A gap the drain reported is still the port's to report, at its place.
    #[test]
    fn a_shed_reaches_the_port_at_its_place_after_the_drain_took_it() {
        let mut r = with_port();
        assert!(r.write_line(&vec![b'a'; RING_SIZE - 2]));
        assert!(!r.write_line(b"lost\n"));
        drain(&mut r);
        assert_eq!(r.take_shed(), 5);
        assert!(r.write_line(b"z\n"));
        let got = take_port(&mut r, 4096);
        assert_eq!(got.len(), RING_SIZE - 2 + "\r\n[CONSOLE-SHED 5B]\r\n".len() + 2);
        assert!(got.ends_with("a\r\n[CONSOLE-SHED 5B]\r\nz\n"), "{}", &got[got.len() - 30..]);
        assert!(r.port_is_empty());
    }

    /// A panic overwrite takes the drain's bytes as DROP and the port's as UNREAD.
    #[test]
    fn a_panic_overwrite_is_a_drop_for_the_drain_and_unread_for_the_port() {
        let mut r = with_port();
        r.write(b"first line\n");
        r.write(&vec![b'x'; RING_SIZE - 11]);
        r.write(b"PANIC\n");
        assert_eq!(r.take_dropped(), 6);
        let got = take_port(&mut r, 4096);
        assert!(got.starts_with("\r\n[CONSOLE-UNREAD "), "{}", &got[..30]);
        assert!(got.ends_with("PANIC\n"));
    }

    #[test]
    fn without_a_port_nothing_is_due_to_one() {
        let mut r = Ring::new();
        r.write(b"line\n");
        assert_eq!(r.port_pending(), b"");
        assert!(r.port_is_empty());
    }
}
