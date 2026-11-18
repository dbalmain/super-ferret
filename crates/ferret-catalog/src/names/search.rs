//! Finding names by substring without decoding them one at a time: runs of
//! blocks' names joined and searched in one pass.

use std::ops::ControlFlow;

use super::{NameKey, Names};

/// Joined name bytes gathered before each search pass: large enough that a
/// pass's setup is small against its scan, small enough to stay in cache.
/// Tests use a small one, so that their tables take several passes.
pub(super) const CHUNK: usize = if cfg!(test) { 1 << 10 } else { 64 << 10 };

impl Names<'_> {
    /// Appends the rows of every name in which `find(haystack, from)` finds
    /// a match, ascending by row, so results arrive grouped by parent as a
    /// scan of the rows would give them.
    ///
    /// Names are joined a run of blocks at a time with a NUL after each, so
    /// `find` must be a literal search: called with a run's joined names and
    /// an index into them, it returns the start of the first match at or
    /// after that index, inside the run, or `None`. A needle holding a NUL,
    /// or a `find` that can match one, reports names it should not.
    pub fn containing_rows(
        &self,
        find: impl FnMut(&[u8], usize) -> Option<usize>,
        out: &mut Vec<u32>,
    ) {
        let mut keys = Vec::new();
        self.containing(find, &mut keys);
        let from = out.len();
        self.rows_of(&keys, out);
        out[from..].sort_unstable();
    }

    /// Appends the keys of names in which `find(haystack, from)` finds a
    /// match, ascending. Names are joined a run of blocks at a time with a
    /// NUL after each, as the name heap held them before D149, so one
    /// `find` pass covers many blocks and no match spans two names for a
    /// NUL-free needle. A name is joined whole, its shared prefix copied
    /// from its block's head, so a match that starts in the prefix is
    /// found too.
    ///
    /// `find` is a literal search, called with a run's joined names and an
    /// index into them: it returns the start of the first match at or after
    /// that index, inside the run, or `None`. Each call's index is past the
    /// last match's name, so starts only move forward. A needle holding a
    /// NUL could match across two names, and a `find` with other semantics
    /// (a regex that matches a NUL, say) reports names it should not.
    pub(super) fn containing(
        &self,
        mut find: impl FnMut(&[u8], usize) -> Option<usize>,
        out: &mut Vec<NameKey>,
    ) {
        let mut joined = Vec::with_capacity(CHUNK + 4 * super::UNIT);
        let (mut starts, mut keys) = (Vec::new(), Vec::new());
        let mut search =
            |joined: &mut Vec<u8>, starts: &mut Vec<usize>, keys: &mut Vec<NameKey>| {
                let mut from = 0;
                while let Some(hit) = find(joined, from) {
                    let slot = starts.partition_point(|&start| start <= hit) - 1;
                    out.push(keys[slot]);
                    match starts.get(slot + 1) {
                        Some(&next) => from = next,
                        None => break,
                    }
                }
                joined.clear();
                starts.clear();
                keys.clear();
            };
        for block in 0..self.blocks() {
            let head = self.record(self.span(block).0).suffix;
            self.records(block, |slot, _, record| {
                starts.push(joined.len());
                keys.push(NameKey::new(block, slot));
                joined.extend_from_slice(self.slice(head, head + record.shared));
                joined.extend_from_slice(self.slice(record.suffix, record.end));
                joined.push(0);
                ControlFlow::Continue(())
            });
            if joined.len() >= CHUNK {
                search(&mut joined, &mut starts, &mut keys);
            }
        }
        // An empty needle finds a match even in no bytes, which no name holds.
        if !joined.is_empty() {
            search(&mut joined, &mut starts, &mut keys);
        }
    }
}
