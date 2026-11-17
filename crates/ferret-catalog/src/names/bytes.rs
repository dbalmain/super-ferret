//! [`NameBytes`]: a name's bytes as they lie in the checkpoint, in two
//! parts, so reading a name copies nothing.

use std::cmp::Ordering;
use std::fmt;

/// A name's bytes: `head` then `tail`. A checkpoint name is the prefix it
/// shares with its block's first name, then its own suffix (D149); an
/// overlay name, and any name sharing nothing, is all tail.
///
/// Compare and write it in place. [`NameBytes::with`] lends the bytes as one
/// slice, copying to the stack only when both parts are non-empty: what a
/// pattern match reads.
#[derive(Clone, Copy, Default)]
pub struct NameBytes<'a> {
    head: &'a [u8],
    tail: &'a [u8],
}

/// Names up to this long join on the stack in [`NameBytes::with`]: Linux's
/// `NAME_MAX` is 255.
const STACK: usize = 256;

impl<'a> NameBytes<'a> {
    pub(crate) fn new(head: &'a [u8], tail: &'a [u8]) -> Self {
        Self { head, tail }
    }

    /// The parts, in order.
    pub fn parts(&self) -> [&'a [u8]; 2] {
        [self.head, self.tail]
    }

    /// The bytes as one borrowed slice when they are one already.
    pub fn contiguous(&self) -> Option<&'a [u8]> {
        match (self.head.is_empty(), self.tail.is_empty()) {
            (true, _) => Some(self.tail),
            (false, true) => Some(self.head),
            (false, false) => None,
        }
    }

    pub fn len(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends the bytes to `out`.
    pub fn push_to(&self, out: &mut Vec<u8>) {
        out.reserve(self.len());
        out.extend_from_slice(self.head);
        out.extend_from_slice(self.tail);
    }

    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len());
        self.push_to(&mut out);
        out
    }

    /// Calls `f` with the bytes as one slice.
    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        if let Some(bytes) = self.contiguous() {
            return f(bytes);
        }
        let len = self.len();
        if len <= STACK {
            let mut buf = [0u8; STACK];
            buf[..self.head.len()].copy_from_slice(self.head);
            buf[self.head.len()..len].copy_from_slice(self.tail);
            f(&buf[..len])
        } else {
            f(&self.to_vec())
        }
    }

    /// The bytes in order, one at a time.
    pub fn iter(&self) -> impl Iterator<Item = u8> + 'a {
        self.head.iter().chain(self.tail).copied()
    }

    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        let n = self.head.len().min(prefix.len());
        self.head[..n] == prefix[..n]
            && self.tail.starts_with(&prefix[n..])
    }

    pub fn ends_with(&self, suffix: &[u8]) -> bool {
        let n = self.tail.len().min(suffix.len());
        let (rest, end) = suffix.split_at(suffix.len() - n);
        self.tail.ends_with(end) && self.head.ends_with(rest)
    }

    /// Compares with a slice, without joining the parts.
    pub fn cmp_bytes(&self, other: &[u8]) -> Ordering {
        let n = self.head.len().min(other.len());
        self.head[..n].cmp(&other[..n]).then_with(|| {
            if n < self.head.len() {
                Ordering::Greater
            } else {
                self.tail.cmp(&other[n..])
            }
        })
    }
}

impl<'a> From<&'a [u8]> for NameBytes<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Self::new(&[], bytes)
    }
}

impl PartialEq<[u8]> for NameBytes<'_> {
    fn eq(&self, other: &[u8]) -> bool {
        self.len() == other.len() && self.cmp_bytes(other).is_eq()
    }
}

impl PartialEq<&[u8]> for NameBytes<'_> {
    fn eq(&self, other: &&[u8]) -> bool {
        *self == **other
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for NameBytes<'_> {
    fn eq(&self, other: &&[u8; N]) -> bool {
        *self == other[..]
    }
}

impl PartialEq for NameBytes<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for NameBytes<'_> {}

impl PartialOrd for NameBytes<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NameBytes<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match other.contiguous() {
            Some(bytes) => self.cmp_bytes(bytes),
            None => other.with(|bytes| self.cmp_bytes(bytes)),
        }
    }
}

impl fmt::Debug for NameBytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.with(|bytes| write!(f, "{:?}", bytes.escape_ascii().to_string()))
    }
}
