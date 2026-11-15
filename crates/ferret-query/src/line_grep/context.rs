//! A rolling before-context window over find's spill buffer. Record headers
//! live in the same spool as bytes, so large line counts need no in-memory
//! index. Compaction bounds retained disk to twice the live window plus 64 KiB.

use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use super::{Line, LineKind};
use crate::find::OutputBuffer;

/// Where the last `lines` LF-separated lines of `text` begin. Zero lines
/// begin past the LF that follows `text`; fewer lines than asked begin at 0.
pub(super) fn tail_start(text: &[u8], lines: u64) -> usize {
    #[cfg(test)]
    TAIL_START_SCANNED.with(|scanned| scanned.set(scanned.get() + text.len()));
    let Some(skip) = lines.checked_sub(1) else {
        return text.len() + 1;
    };
    usize::try_from(skip)
        .ok()
        .and_then(|skip| memchr::memrchr_iter(b'\n', text).nth(skip))
        .map_or(0, |at| at + 1)
}

#[cfg(test)]
thread_local! {
    static TAIL_START_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_tail_start_scanned() {
    TAIL_START_SCANNED.with(|scanned| scanned.set(0));
}

#[cfg(test)]
pub(super) fn tail_start_scanned() -> usize {
    TAIL_START_SCANNED.with(std::cell::Cell::get)
}

pub(super) struct Before<'a> {
    store: OutputBuffer,
    head: u64,
    count: u64,
    limit: u64,
    stopped: &'a dyn Fn() -> bool,
    spill_dir: Option<Arc<Path>>,
}

impl<'a> Before<'a> {
    /// `spill_dir` is [`super::Plan::spill_dir`]: `None` spills into the
    /// default [`crate::find::DEFAULT_TEMP_DIR`] directory; hosts supply their
    /// resolved directory.
    pub fn new(limit: u64, stopped: &'a dyn Fn() -> bool, spill_dir: Option<Arc<Path>>) -> Self {
        let mut window = Self {
            store: OutputBuffer::default(),
            head: 0,
            count: 0,
            limit,
            stopped,
            spill_dir,
        };
        window.store = window.spool();
        window
    }
    fn spool(&self) -> OutputBuffer {
        match &self.spill_dir {
            Some(dir) => OutputBuffer::default().with_spill_dir(dir.clone()),
            None => OutputBuffer::default(),
        }
    }
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        for bytes in bytes.chunks(64 << 10) {
            if (self.stopped)() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            self.store.write_all(bytes)?;
        }
        Ok(())
    }
    fn header(&self, offset: u64) -> io::Result<(u64, u64, u64)> {
        let mut bytes = [0; 24];
        self.store
            .read_range(offset, 24, &mut &mut bytes[..], self.stopped)?;
        Ok((
            u64::from_le_bytes(bytes[..8].try_into().map_err(io::Error::other)?),
            u64::from_le_bytes(bytes[8..16].try_into().map_err(io::Error::other)?),
            u64::from_le_bytes(bytes[16..].try_into().map_err(io::Error::other)?),
        ))
    }
    #[cfg(test)]
    pub fn push(&mut self, number: u64, bytes: &[u8]) -> io::Result<()> {
        self.push_at(number, 0, bytes)
    }
    pub fn push_at(&mut self, number: u64, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if self.limit == 0 {
            return Ok(());
        }
        // Reclaim discarded in-memory records before they can force a spill.
        // Small -B windows must not create one temporary file per 64 KiB of
        // history that no longer belongs to the window.
        let incoming = 24_u64.saturating_add(bytes.len() as u64);
        if self.head > 0
            && self.store.len().saturating_add(incoming) > 64 << 10
            && (self.store.len() - self.head).saturating_add(incoming) <= 64 << 10
        {
            self.compact()?;
        }
        self.append(&number.to_le_bytes())?;
        self.append(&(bytes.len() as u64).to_le_bytes())?;
        self.append(&offset.to_le_bytes())?;
        self.append(bytes)?;
        self.count += 1;
        if self.count > self.limit {
            let (_, len, _) = self.header(self.head)?;
            self.head += 24 + len;
            self.count -= 1;
        }
        if self.head > 64 << 10 && self.head > self.store.len() / 2 {
            self.compact()?;
        }
        Ok(())
    }
    fn compact(&mut self) -> io::Result<()> {
        let mut compact = self.spool();
        self.store.read_range(
            self.head,
            self.store.len() - self.head,
            &mut compact,
            self.stopped,
        )?;
        self.store = compact;
        self.head = 0;
        Ok(())
    }
    pub fn emit(&mut self, emit: &mut impl FnMut(Line<'_>) -> io::Result<()>) -> io::Result<()> {
        let mut offset = self.head;
        let mut bytes = Vec::new();
        for _ in 0..self.count {
            let (number, len, source_offset) = self.header(offset)?;
            let len = usize::try_from(len).map_err(io::Error::other)?;
            bytes.clear();
            bytes.try_reserve(len).map_err(io::Error::other)?;
            bytes.resize(len, 0);
            self.store
                .read_range(offset + 24, len as u64, &mut &mut bytes[..], self.stopped)?;
            emit(Line {
                offset: source_offset,
                source_lines: None,
                terminated: true,
                number,
                bytes: &bytes,
                kind: LineKind::Context,
                fragment: false,
                highlights: None,
            })?;
            offset += 24 + len as u64;
        }
        // Emit runs before every selected line, usually with nothing held;
        // replacing an empty spool would clone the spill directory per line.
        if !self.store.is_empty() {
            self.store = self.spool();
        }
        self.head = 0;
        self.count = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spilled_window_repeatedly_evicts_compacts_and_replays_exact_bytes() {
        use std::collections::VecDeque;

        let mut window = Before::new(5, &|| false, None);
        let mut reference = VecDeque::new();
        let mut compactions = 0;
        let mut spilled = false;
        for number in 1_u64..=512 {
            let mut bytes = format!("record {number}: ").into_bytes();
            bytes.resize(
                17_000 + (number as usize % 7) * 97,
                b'a' + (number % 26) as u8,
            );
            let previous_head = window.head;
            let was_spilled = window.store.is_spilled();
            window.push(number, &bytes).unwrap();
            spilled |= window.store.is_spilled();
            if window.head < previous_head {
                assert!(was_spilled && window.store.is_spilled());
                compactions += 1;
            }
            reference.push_back((number, bytes));
            if reference.len() > 5 {
                reference.pop_front();
            }
        }
        assert!(spilled);
        assert!(compactions >= 50, "only {compactions} spilled compactions");
        let mut actual = Vec::new();
        window
            .emit(&mut |line| {
                assert_eq!(line.kind, LineKind::Context);
                assert!(!line.fragment);
                actual.extend_from_slice(&line.number.to_le_bytes());
                actual.extend_from_slice(line.bytes);
                actual.push(b'\n');
                Ok(())
            })
            .unwrap();
        let mut expected = Vec::new();
        for (number, bytes) in reference {
            expected.extend_from_slice(&number.to_le_bytes());
            expected.extend_from_slice(&bytes);
            expected.push(b'\n');
        }
        assert_eq!(actual, expected);
        assert_eq!(window.store.len(), 0);
    }

    #[test]
    fn large_context_counts_spill_headers_and_rolling_windows_compact() {
        for limit in [2, 20_000] {
            let mut window = Before::new(limit, &|| false, None);
            for number in 0..2000 {
                window.push(number, &[b'x'; 128]).unwrap();
                assert!(window.store.memory_bytes() <= 128 << 10);
            }
            if limit == 2 {
                assert!(window.store.len() <= (64 << 10) + 2 * 144);
            } else {
                assert!(window.store.len() > 64 << 10);
            }
            let mut numbers = Vec::new();
            window
                .emit(&mut |line| {
                    assert_eq!(line.bytes, &[b'x'; 128]);
                    numbers.push(line.number);
                    Ok(())
                })
                .unwrap();
            let expected: Vec<_> = if limit == 2 {
                (1998..2000).collect()
            } else {
                (0..2000).collect()
            };
            assert_eq!(numbers, expected);
            assert_eq!(window.store.len(), 0);
        }
    }
}
