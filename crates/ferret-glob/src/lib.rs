//! Glob patterns over bytes: compile once in a [`Dialect`], then match.
//!
//! One tokeniser and one matcher serve every glob syntax ferret reads:
//! gitignore lines, rg's `-g` overrides, find's `-name`/`-path`/`-lname` and
//! search's name and path globs. The dialects differ on purpose, in escapes,
//! POSIX classes, case folding and what a malformed or reversed bracket
//! means; those differences are confined to the bracket parser (`class`).
//!
//! A [`Glob`] matches one subject string and never splits it: `*`, `?` and
//! bracket classes match any byte, `/` included, which is `fnmatch` with
//! flags zero. Gitignore, rg and search globs are matched one path component
//! at a time by their callers, which own `**`, anchoring and the separator.
//!
//! Matching is the standard last-star retry loop, O(pattern x subject) steps
//! without recursion or allocation; a glob whose only star leads it checks
//! the subject's fixed-width tail directly. Seams: `ferret-policy` (ignore
//! files and rg overrides) and `ferret-query` (find and search) compile
//! here; the policy buckets read [`Glob::shape`] and the query name scan
//! [`Glob::required_literal`].

mod class;

use std::fmt;

/// Which syntax a pattern is written in. Every dialect reads `*`, `?`,
/// `[...]` with `!` or `^` negation and a leading `]` as a member, and
/// matches bytes, not characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    /// One component of a gitignore line, as git 2.54 reads it: backslash
    /// escapes, POSIX classes with git's `[:space:]`, a reversed range
    /// keeping only its first endpoint. A malformed class is an error,
    /// which git turns into a component that matches nothing.
    Gitignore,
    /// One component of an rg `-g` glob: backslash escapes, no POSIX
    /// classes, and a malformed class or reversed range is an error.
    Override,
    /// GNU find's `fnmatch` with flags zero, or `FNM_CASEFOLD` (ASCII) for
    /// `-iname` and friends. An unclosed bracket is a literal `[`, an
    /// unknown class name or a class ending a range makes the bracket match
    /// nothing, and a trailing backslash matches nothing.
    Find { fold: bool },
    /// A search query's glob component: no escapes (a backslash is
    /// literal), no POSIX classes, an unclosed bracket is a literal `[`, and
    /// a reversed range is an error. `fold` is ASCII case folding.
    Search { fold: bool },
}

impl Dialect {
    fn escapes(self) -> bool {
        !matches!(self, Self::Search { .. })
    }

    fn fold(self) -> bool {
        matches!(
            self,
            Self::Find { fold: true } | Self::Search { fold: true }
        )
    }
}

/// Why a pattern does not compile. Only [`Dialect::Gitignore`] and
/// [`Dialect::Override`] reject malformed brackets and trailing backslashes;
/// [`Dialect::Override`] and [`Dialect::Search`] reject reversed ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    TrailingBackslash,
    /// An unclosed bracket, an unknown or escaped POSIX class name, or a
    /// range ending in a POSIX class.
    Class,
    /// A range such as `[z-a]` whose first endpoint is above its last.
    ReversedRange,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TrailingBackslash => "trailing backslash",
            Self::Class => "invalid glob character class",
            Self::ReversedRange => "invalid glob character range",
        })
    }
}

impl std::error::Error for Error {}

/// One element of a compiled glob. Adjacent literal bytes, escaped or not,
/// form one [`Atom::Literal`], and a run of stars is one [`Atom::Star`].
/// Under a folding dialect a literal is compared ignoring ASCII case.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Atom {
    Literal(Box<[u8]>),
    /// `?`: any one byte.
    Any,
    /// `*`: any run of bytes, empty included.
    Star,
    Class(Class),
}

/// The set of bytes one bracket expression matches, folding and negation
/// already applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Class([u64; 4]);

/// A glob that a caller can answer without the matcher, for indexing rules
/// by literal. A folding glob is [`Shape::Everything`] when it is `*`, and
/// otherwise [`Shape::Other`], so a literal here is always compared byte for
/// byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape<'a> {
    /// `name`: the subject is these bytes.
    Exact(&'a [u8]),
    /// `name*`.
    Prefix(&'a [u8]),
    /// `*name`.
    Suffix(&'a [u8]),
    /// `*name*`.
    Contains(&'a [u8]),
    /// `*`: every subject, the empty one included.
    Everything,
    Other,
}

/// A compiled glob. Equal globs match the same subjects, so a caller may
/// deduplicate rules by glob.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Glob {
    atoms: Box<[Atom]>,
    fold: bool,
    /// When no atom but a leading star varies in width: where the
    /// fixed-width atoms start and the bytes they consume. Such a glob
    /// matches exactly when they match the subject's last `width` bytes,
    /// which with no star must be all of it (`*.rs`, `*.[ch]`, `Cargo.toml`).
    fixed: Option<(usize, usize)>,
}

impl Glob {
    /// Compiles `pattern` as `dialect` reads it.
    pub fn new(pattern: &[u8], dialect: Dialect) -> Result<Self, Error> {
        let mut atoms = Vec::new();
        let mut literal = Vec::new();
        let mut at = 0;
        while at < pattern.len() {
            let atom = match pattern[at] {
                b'\\' if dialect.escapes() => match pattern.get(at + 1) {
                    Some(&byte) => {
                        literal.push(byte);
                        at += 2;
                        continue;
                    }
                    None if matches!(dialect, Dialect::Find { .. }) => {
                        at += 1;
                        Atom::Class(Class::EMPTY)
                    }
                    None => return Err(Error::TrailingBackslash),
                },
                b'*' => {
                    at += 1;
                    Atom::Star
                }
                b'?' => {
                    at += 1;
                    Atom::Any
                }
                b'[' => match class::parse(pattern, at + 1, dialect)? {
                    Some((class, next)) => {
                        at = next;
                        Atom::Class(class)
                    }
                    None => {
                        literal.push(b'[');
                        at += 1;
                        continue;
                    }
                },
                byte => {
                    literal.push(byte);
                    at += 1;
                    continue;
                }
            };
            flush(&mut atoms, &mut literal);
            if !(atom == Atom::Star && atoms.last() == Some(&Atom::Star)) {
                atoms.push(atom);
            }
        }
        flush(&mut atoms, &mut literal);
        let first = usize::from(atoms.first() == Some(&Atom::Star));
        let fixed = atoms[first..]
            .iter()
            .map(Atom::width)
            .sum::<Option<usize>>()
            .map(|width| (first, width));
        Ok(Self {
            atoms: atoms.into_boxed_slice(),
            fold: dialect.fold(),
            fixed,
        })
    }

    /// Whether the glob matches all of `subject`.
    pub fn matches(&self, subject: &[u8]) -> bool {
        self.matches_observed(subject, || {})
    }

    /// The glob's shape when it is a literal with stars only at its ends.
    pub fn shape(&self) -> Shape<'_> {
        match &*self.atoms {
            [Atom::Star] => Shape::Everything,
            _ if self.fold => Shape::Other,
            [Atom::Literal(run)] => Shape::Exact(run),
            [Atom::Literal(run), Atom::Star] => Shape::Prefix(run),
            [Atom::Star, Atom::Literal(run)] => Shape::Suffix(run),
            [Atom::Star, Atom::Literal(run), Atom::Star] => Shape::Contains(run),
            _ => Shape::Other,
        }
    }

    /// The longest literal run every matching subject contains, the first
    /// of equal runs; under a folding dialect it occurs ignoring ASCII
    /// case.
    pub fn required_literal(&self) -> Option<&[u8]> {
        self.atoms
            .iter()
            .rev()
            .filter_map(|atom| match atom {
                Atom::Literal(run) => Some(&**run),
                _ => None,
            })
            .max_by_key(|run| run.len())
    }

    /// Whether some subject matches: false when a class matches no byte.
    pub fn can_match(&self) -> bool {
        self.atoms
            .iter()
            .all(|atom| !matches!(atom, Atom::Class(class) if *class == Class::EMPTY))
    }

    /// [`Self::matches`], calling `step` once per loop iteration or star
    /// retry, so a test can bound the work.
    fn matches_observed(&self, subject: &[u8], mut step: impl FnMut()) -> bool {
        if let Some((first, width)) = self.fixed {
            // Walking the bytes once, rather than slicing per atom, kept
            // find's `*.rs` within 5% of its old per-byte matcher. Without a
            // star the length is checked last: an early length test
            // mispredicts on mixed names, where a first-byte miss does not.
            let start = match first {
                0 => 0,
                _ => match subject.len().checked_sub(width) {
                    Some(start) => start,
                    None => return false,
                },
            };
            let mut bytes = subject[start..].iter();
            for atom in &self.atoms[first..] {
                step();
                let matched = match atom {
                    Atom::Literal(run) => run
                        .iter()
                        .all(|want| bytes.next().is_some_and(|byte| self.same(*byte, *want))),
                    Atom::Any => bytes.next().is_some(),
                    Atom::Class(class) => bytes.next().is_some_and(|byte| class.contains(*byte)),
                    Atom::Star => false,
                };
                if !matched {
                    return false;
                }
            }
            return bytes.next().is_none();
        }
        let mut atom_at = 0;
        let mut text_at = 0;
        let mut star: Option<(usize, usize)> = None;
        while text_at < subject.len() {
            step();
            match self.atoms.get(atom_at) {
                Some(Atom::Star) => {
                    atom_at += 1;
                    if atom_at == self.atoms.len() {
                        // A trailing star matches whatever is left.
                        return true;
                    }
                    star = Some((atom_at, text_at));
                    continue;
                }
                Some(atom) => {
                    if let Some(consumed) = self.consumes(atom, &subject[text_at..]) {
                        atom_at += 1;
                        text_at += consumed;
                        continue;
                    }
                }
                None => {}
            }
            let Some((after_star, retry_at)) = star.as_mut() else {
                return false;
            };
            if *retry_at == subject.len() {
                return false;
            }
            *retry_at += 1;
            atom_at = *after_star;
            text_at = *retry_at;
        }
        self.atoms[atom_at..].iter().all(|atom| *atom == Atom::Star)
    }

    /// How many leading bytes of `text` the non-star `atom` matches.
    fn consumes(&self, atom: &Atom, text: &[u8]) -> Option<usize> {
        match atom {
            Atom::Literal(run) => {
                let head = text.get(..run.len())?;
                // A byte loop, not slice equality: names are short, and a
                // `memcmp` call per literal run doubled find's `-name` time
                // (`*.rs`, 6.4 to 13.0 ns a name over 3.9M names).
                let equal = head.iter().zip(run).all(|(a, b)| self.same(*a, *b));
                equal.then_some(run.len())
            }
            Atom::Any => (!text.is_empty()).then_some(1),
            Atom::Class(class) => class.contains(*text.first()?).then_some(1),
            Atom::Star => None,
        }
    }
}

impl Glob {
    /// Whether subject byte `byte` matches pattern byte `want`.
    fn same(&self, byte: u8, want: u8) -> bool {
        byte == want || (self.fold && byte.eq_ignore_ascii_case(&want))
    }
}

impl Atom {
    /// Bytes this atom always consumes; `None` for a star.
    fn width(&self) -> Option<usize> {
        match self {
            Self::Literal(run) => Some(run.len()),
            Self::Any | Self::Class(_) => Some(1),
            Self::Star => None,
        }
    }
}

fn flush(atoms: &mut Vec<Atom>, literal: &mut Vec<u8>) {
    if !literal.is_empty() {
        atoms.push(Atom::Literal(std::mem::take(literal).into_boxed_slice()));
    }
}

#[cfg(test)]
mod tests;
