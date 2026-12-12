// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a port has not taken yet, kept apart from the ring so the tap never
//! waits for the port. Hardware-free, so it is tested on the host.
//!
//! A USB port with no host never empties. The backlog then keeps the newest
//! lines: the oldest whole lines go, and a mark says how much went, where.

use core::fmt::Write as _;

use heapless::String;

use super::markers;

/// Bytes queued for a port, oldest first; `N` is a power of two.
pub(crate) struct Backlog<const N: usize> {
    buf: [u8; N],
    /// Index of the oldest byte.
    start: usize,
    len: usize,
    /// Bytes evicted that no mark reports yet.
    evicted: u32,
    /// The mark due before the oldest byte, and how much of it the port took.
    mark: String<48>,
    mark_sent: usize,
    /// Bytes the mark in `mark` reports, while none of it is sent: a later
    /// eviction then grows it instead of adding a second mark.
    marked: u32,
}

impl<const N: usize> Backlog<N> {
    const MASK: usize = {
        assert!(N.is_power_of_two());
        N - 1
    };

    pub(crate) const fn new() -> Self {
        Self { buf: [0; N], start: 0, len: 0, evicted: 0, mark: String::new(), mark_sent: 0, marked: 0 }
    }

    /// Nothing is due to the port: no bytes and no mark.
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0 && self.evicted == 0 && self.mark_sent >= self.mark.len()
    }

    /// Queue `bytes`, evicting the oldest whole lines to make room.
    pub(crate) fn push(&mut self, mut bytes: &[u8]) {
        if bytes.len() > N {
            let (lost, kept) = bytes.split_at(bytes.len().saturating_sub(N));
            self.evict(self.len);
            self.note_evicted(lost.len());
            bytes = kept;
        }
        let need = bytes.len().saturating_sub(N.saturating_sub(self.len));
        if need > 0 {
            self.evict(self.line_end_from(need));
        }
        for &b in bytes {
            self.buf[self.start.wrapping_add(self.len) & Self::MASK] = b;
            self.len = self.len.saturating_add(1);
        }
    }

    /// What the port is to take next: the mark if one is due, else the oldest
    /// contiguous bytes. Empty when nothing is due.
    pub(crate) fn pending(&mut self) -> &[u8] {
        if self.mark_sent >= self.mark.len() && self.evicted > 0 {
            self.marked = core::mem::take(&mut self.evicted);
            self.render_mark();
        }
        if let Some(rest) = self.mark.as_bytes().get(self.mark_sent..)
            && !rest.is_empty()
        {
            return rest;
        }
        let contiguous = self.len.min(N.saturating_sub(self.start));
        // Indexed through `get`: a panic here re-enters the panic that drains it.
        self.buf.get(self.start..).and_then(|b| b.get(..contiguous)).unwrap_or(&[])
    }

    /// The port took the first `n` bytes of [`Backlog::pending`].
    pub(crate) fn consume(&mut self, n: usize) {
        if self.mark_sent < self.mark.len() {
            self.mark_sent = self.mark_sent.saturating_add(n);
            if n > 0 {
                self.marked = 0;
            }
            return;
        }
        let n = n.min(self.len);
        self.start = self.start.wrapping_add(n) & Self::MASK;
        self.len = self.len.saturating_sub(n);
    }

    /// Bytes from the oldest through the end of the line holding byte `at`,
    /// or all of them when no line ends there.
    fn line_end_from(&self, at: usize) -> usize {
        (at.saturating_sub(1)..self.len)
            .find(|&i| self.buf[self.start.wrapping_add(i) & Self::MASK] == b'\n')
            .map_or(self.len, |i| i.saturating_add(1))
    }

    fn evict(&mut self, n: usize) {
        let n = n.min(self.len);
        self.start = self.start.wrapping_add(n) & Self::MASK;
        self.len = self.len.saturating_sub(n);
        self.note_evicted(n);
    }

    fn note_evicted(&mut self, n: usize) {
        let n = u32::try_from(n).unwrap_or(u32::MAX);
        if n == 0 {
            return;
        }
        // A mark not begun yet sits right before these bytes: it grows.
        if self.mark_sent == 0 && self.marked > 0 {
            self.marked = self.marked.saturating_add(n);
            self.render_mark();
        } else {
            self.evicted = self.evicted.saturating_add(n);
        }
    }

    fn render_mark(&mut self) {
        self.mark.clear();
        self.mark_sent = 0;
        let _ = write!(self.mark, "\r\n{} {}B]\r\n", markers::UNREAD, self.marked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a port taking `step` bytes at a time receives.
    fn take_all<const N: usize>(b: &mut Backlog<N>, step: usize) -> String<512> {
        let mut out = String::new();
        loop {
            let p = b.pending();
            if p.is_empty() {
                return out;
            }
            let n = p.len().min(step);
            out.push_str(core::str::from_utf8(&p[..n]).unwrap()).unwrap();
            b.consume(n);
        }
    }

    #[test]
    fn a_port_that_keeps_up_gets_every_byte_in_order() {
        let mut b = Backlog::<64>::new();
        b.push(b"one\r\n");
        assert_eq!(take_all(&mut b, 3), "one\r\n");
        b.push(b"two\r\n");
        assert_eq!(take_all(&mut b, 64), "two\r\n");
        assert!(b.is_empty());
    }

    /// The boot a late host attaches to arrives whole while it fits.
    #[test]
    fn lines_wait_for_a_port_that_takes_nothing_while_they_fit() {
        let mut b = Backlog::<64>::new();
        for l in ["identity: x\r\n", "banner\r\n", "[bc] previous panic\r\n"] {
            b.push(l.as_bytes());
        }
        assert_eq!(take_all(&mut b, 5), "identity: x\r\nbanner\r\n[bc] previous panic\r\n");
    }

    /// Full, it drops its oldest WHOLE lines and says so where they were.
    #[test]
    fn a_full_backlog_drops_its_oldest_whole_lines_and_marks_them() {
        let mut b = Backlog::<32>::new();
        b.push(b"aaaaaaaaa\r\n"); // 11
        b.push(b"bbbbbbbbb\r\n"); // 22
        b.push(b"ccccccccc\r\n"); // 33 > 32: `a` goes
        assert_eq!(take_all(&mut b, 7), "\r\n[CONSOLE-UNREAD 11B]\r\nbbbbbbbbb\r\nccccccccc\r\n");
    }

    /// Losses in a row before the port takes anything are one mark.
    #[test]
    fn losses_before_the_port_takes_the_mark_are_one_mark() {
        let mut b = Backlog::<16>::new();
        b.push(b"aaaaaa\r\n");
        b.push(b"bbbbbb\r\n");
        b.push(b"cccccc\r\n"); // `a` goes
        let _ = b.pending(); // the mark is rendered, none of it taken
        b.push(b"dddddd\r\n"); // `b` goes
        assert_eq!(take_all(&mut b, 64), "\r\n[CONSOLE-UNREAD 16B]\r\ncccccc\r\ndddddd\r\n");
    }

    /// A loss while a mark is half taken gets its own mark, after it.
    #[test]
    fn a_loss_during_a_half_taken_mark_is_marked_after_it() {
        let mut b = Backlog::<16>::new();
        b.push(b"aaaaaa\r\n");
        b.push(b"bbbbbb\r\n");
        b.push(b"cccccc\r\n");
        let half = b.pending().len() / 2;
        let mut got: String<512> = String::new();
        got.push_str(core::str::from_utf8(&b.pending()[..half]).unwrap()).unwrap();
        b.consume(half);
        b.push(b"dddddd\r\n");
        got.push_str(&take_all(&mut b, 64)).unwrap();
        assert_eq!(got.matches("[CONSOLE-UNREAD 8B]").count(), 2, "{got}");
        assert!(got.ends_with("cccccc\r\ndddddd\r\n"), "{got}");
    }

    #[test]
    fn bytes_that_wrap_come_out_in_order() {
        let mut b = Backlog::<16>::new();
        b.push(b"0123456789");
        assert_eq!(take_all(&mut b, 64), "0123456789");
        b.push(b"abcdefghij");
        assert_eq!(take_all(&mut b, 4), "abcdefghij");
    }

    /// A line longer than the backlog keeps its tail, marked.
    #[test]
    fn a_slice_larger_than_the_backlog_keeps_its_newest_bytes() {
        let mut b = Backlog::<8>::new();
        b.push(b"0123456789ab");
        assert_eq!(take_all(&mut b, 64), "\r\n[CONSOLE-UNREAD 4B]\r\n456789ab");
    }
}
