//! Finding names without decoding all of them: a binary search over block
//! heads for a literal or a prefix, case-variant prefix ranges for a folded
//! literal, and an in-place suffix test that reads only the bytes it needs.

use std::cmp::Ordering;
use std::ops::ControlFlow;

use super::{NameKey, Names};

impl<'a> Names<'a> {
    /// Block `block`'s first name, which shares nothing.
    fn head(&self, block: usize) -> &'a [u8] {
        let record = self.record(self.span(block).0);
        &self.records[record.suffix..record.end]
    }

    /// Where block `block`'s head's bytes start.
    fn head_at(&self, block: usize) -> usize {
        let at = self.span(block).0;
        if self.records[at + 1] < 255 {
            at + 2
        } else {
            at + 4
        }
    }

    /// The first block whose head is not below `key`.
    fn seek(&self, key: &[u8]) -> usize {
        super::partition_point(self.blocks(), |b| self.head(b) < key)
    }

    /// The key of exactly `name`.
    pub(super) fn find(&self, name: &[u8]) -> Option<NameKey> {
        // The last block whose head is not above `name`.
        let block =
            super::partition_point(self.blocks(), |b| self.head(b) <= name).checked_sub(1)?;
        let at = self.span(block).0;
        let mut found = None;
        self.records(block, |slot, p, _| {
            match self.name_at(at, p).cmp_bytes(name) {
                Ordering::Less => ControlFlow::Continue(()),
                Ordering::Equal => {
                    found = Some(NameKey::new(block, slot));
                    ControlFlow::Break(())
                }
                Ordering::Greater => ControlFlow::Break(()),
            }
        });
        found
    }

    /// Appends the keys of names starting with `prefix` that `keep` takes.
    pub(super) fn prefixed(
        &self,
        prefix: &[u8],
        mut keep: impl FnMut(&[u8]) -> bool,
        out: &mut Vec<NameKey>,
    ) {
        let mut buf = Vec::with_capacity(256);
        // Names starting with `prefix` may begin in the block before the
        // first whose head is at or past it.
        for block in self.seek(prefix).saturating_sub(1)..self.blocks() {
            let at = self.span(block).0;
            let mut past = false;
            self.records(block, |slot, p, _| {
                buf.clear();
                self.name_at(at, p).push_to(&mut buf);
                if buf.starts_with(prefix) {
                    if keep(&buf) {
                        out.push(NameKey::new(block, slot));
                    }
                } else if buf[..] > *prefix {
                    past = true;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            });
            if past {
                return;
            }
        }
    }

    /// Appends the keys of names equal to `name` with ASCII letters in
    /// either case. Each case variant of `name`'s first three letters (and
    /// any bytes before them) is a prefix range of the sorted names: eight
    /// short searches rather than a pass over every name.
    pub(super) fn folded(&self, name: &[u8], out: &mut Vec<NameKey>) {
        let (mut t, mut letters) = (0, 0);
        while t < name.len() && letters < 3 {
            letters += usize::from(name[t].is_ascii_alphabetic());
            t += 1;
        }
        let mut variants: Vec<Vec<u8>> = vec![Vec::new()];
        for &c in &name[..t] {
            let (lower, upper) = (c.to_ascii_lowercase(), c.to_ascii_uppercase());
            variants = variants
                .into_iter()
                .flat_map(|v| {
                    let cases = if lower == upper {
                        vec![c]
                    } else {
                        vec![upper, lower]
                    };
                    cases.into_iter().map(move |x| {
                        let mut w = v.clone();
                        w.push(x);
                        w
                    })
                })
                .collect();
        }
        for variant in &variants {
            self.prefixed(variant, |n| n.eq_ignore_ascii_case(name), out);
        }
    }

    /// Appends the keys of names in which `find(haystack, from)` finds a
    /// match, ascending. Each block's names are joined with a NUL after
    /// each, as the name heap held them before D149, so one `find` pass
    /// covers a block and no match spans two names for a NUL-free needle.
    pub fn containing(
        &self,
        mut find: impl FnMut(&[u8], usize) -> Option<usize>,
        out: &mut Vec<NameKey>,
    ) {
        let (mut joined, mut starts) = (Vec::with_capacity(4 * super::UNIT), Vec::new());
        for block in 0..self.blocks() {
            joined.clear();
            starts.clear();
            let at = self.span(block).0;
            self.records(block, |_, p, _| {
                starts.push(joined.len());
                self.name_at(at, p).push_to(&mut joined);
                joined.push(0);
                ControlFlow::Continue(())
            });
            let mut from = 0;
            while let Some(hit) = find(&joined, from) {
                let slot = starts.partition_point(|&start| start <= hit) - 1;
                out.push(NameKey::new(block, slot));
                match starts.get(slot + 1) {
                    Some(&next) => from = next,
                    None => break,
                }
            }
        }
    }

    /// Appends the keys of names ending with `suffix`, each tested where it
    /// lies. A record's stored suffix shorter than `suffix` reads the bytes
    /// it lacks from its head: the straddle.
    pub(super) fn suffixed(&self, suffix: &[u8], out: &mut Vec<NameKey>) {
        let m = suffix.len();
        let r = self.records;
        for block in 0..self.blocks() {
            let head = self.head_at(block);
            self.records(block, |slot, _, record| {
                let len = record.end - record.suffix;
                let hit = if len >= m {
                    &r[record.end - m..record.end] == suffix
                } else {
                    let total = record.shared + len;
                    total >= m
                        && r[record.suffix..record.end] == suffix[m - len..]
                        && r[head + total - m..head + record.shared] == suffix[..m - len]
                };
                if hit {
                    out.push(NameKey::new(block, slot));
                }
                ControlFlow::Continue(())
            });
        }
    }
}
