//! Finding names by substring without decoding them one at a time: each
//! block's names joined and searched in one pass.

use std::ops::ControlFlow;

use super::{NameKey, Names};

impl Names<'_> {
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
}
