//! Bracket expressions (`[abc]`, `[!a-z]`, `[[:alpha:]]`) and the one place
//! the dialects disagree about them.
//!
//! The grammar is shared: an optional `!` or `^`, a leading `]` taken as a
//! member, members up to the first unescaped `]`, and `a-z` ranges between
//! two single bytes. The dialects differ in what follows, all decided here:
//!
//! ```text
//!                    Gitignore      Override   Find              Search
//! escapes            yes            yes        yes               no
//! [:name:]           git's table    no         GNU's table       no
//! [=x=] [.x.]        no             no         one byte          no
//! unclosed           error          error      literal `[`       literal `[`
//! unknown name       error          -          matches nothing   -
//! reversed range     first byte     error      empty range       error
//! ASCII folding      no             no         `fold`            `fold`
//! folded range       -              -          folded endpoints  range + cases
//! ```
//!
//! Under folding, find compares the lowercased byte with the lowercased
//! endpoints, as GNU does, so `[Z-a]` is empty; search takes the range as
//! written plus the other case of each letter in it, as the regex it
//! replaced did, so `[A-z]` also matches `_`.
//!
//! Search alone also subtracts: `[0-9--4]` is 0-9 without 4, and
//! `[a-z--aeiou]` the consonants, as under the regex lowering this crate
//! replaced (D155 B). Shells and the other dialects read `--` as a range
//! hyphen, so there `[0-9--4]` adds the range `-`..`4`; search keeps the
//! extra operator because it was a working feature, and where a shell would
//! accept the bracket the only answer that changes is that one.

use crate::{Class, Dialect, Error};

/// One bracket member before ranges are joined.
#[derive(Clone, Copy)]
enum Member {
    /// `plain` is an unescaped byte, the only kind that can be a range's
    /// hyphen. `exact` is a find `[=x=]` or `[.x.]`, which GNU leaves
    /// unfolded unless it ends a range.
    Byte {
        value: u8,
        plain: bool,
        exact: bool,
    },
    Set(Class),
    /// A find class name GNU does not know: the bracket matches nothing.
    Invalid,
}

/// Parses the bracket whose `[` ends just before `start`. Returns the class
/// and the index after its `]`, or `None` when the dialect reads a
/// malformed bracket as a literal `[`.
pub(crate) fn parse(
    pattern: &[u8],
    start: usize,
    dialect: Dialect,
) -> Result<Option<(Class, usize)>, Error> {
    let malformed = || match dialect {
        Dialect::Gitignore | Dialect::Override => Err(Error::Class),
        Dialect::Find { .. } | Dialect::Search { .. } => Ok(None),
    };
    let escapes = dialect.escapes();
    let mut at = start;
    let negated = matches!(item(pattern, at, escapes), Some((b'!' | b'^', false, _)));
    if negated {
        at += 1;
    }
    let mut members = Vec::new();
    let end = loop {
        let Some((value, escaped, next)) = item(pattern, at, escapes) else {
            return malformed();
        };
        if value == b']' && !escaped && !members.is_empty() {
            break next;
        }
        let delimiter = pattern.get(next).copied();
        let named = match (dialect, delimiter) {
            (Dialect::Gitignore, Some(b':')) => delimiter,
            (Dialect::Find { .. }, Some(b':' | b'=' | b'.')) => delimiter,
            _ => None,
        };
        let (Some(delimiter), b'[', false) = (named, value, escaped) else {
            members.push(Member::Byte {
                value,
                plain: !escaped,
                exact: false,
            });
            at = next;
            continue;
        };
        // The name runs to the first `delimiter]` in the raw bytes. A
        // backslash inside it makes it unknown, as no class name has one.
        let name_start = next + 1;
        let Some(length) = pattern[name_start..]
            .windows(2)
            .position(|pair| pair == [delimiter, b']'])
        else {
            return malformed();
        };
        let name = &pattern[name_start..name_start + length];
        at = name_start + length + 2;
        if dialect == Dialect::Gitignore
            && !name.contains(&b'\\')
            && let Some(Member::Byte {
                value: b'-',
                plain: true,
                ..
            }) = members.last()
        {
            // In git, a POSIX-looking token after a range hyphen is raw
            // bracket syntax (one with an escape is an unknown name below): its
            // `]` ends the class, which keeps the single bytes
            // before the hyphen, and the bracket's own final `]` is
            // then an ordinary pattern byte.
            members.pop();
            if members.is_empty() {
                return Err(Error::Class);
            }
            let mut class = Class::EMPTY;
            for member in &members {
                if let Member::Byte { value, .. } = member {
                    class.insert(*value);
                }
            }
            return Ok(Some((if negated { class.complement() } else { class }, at)));
        }
        members.push(match (delimiter, name) {
            (b':', _) => match posix(name, dialect) {
                Some(class) => Member::Set(class),
                None if dialect == Dialect::Gitignore => return Err(Error::Class),
                None => Member::Invalid,
            },
            (_, &[value]) => Member::Byte {
                value,
                plain: false,
                exact: true,
            },
            _ => Member::Invalid,
        });
    };
    let class = assemble(&members, dialect)?;
    Ok(Some((
        match class {
            Some(class) if negated => class.complement(),
            Some(class) => class,
            None => Class::EMPTY,
        },
        end,
    )))
}

/// The byte at `at` and the index after it, with whether a backslash
/// escaped it.
fn item(pattern: &[u8], at: usize, escapes: bool) -> Option<(u8, bool, usize)> {
    match *pattern.get(at)? {
        b'\\' if escapes => Some((*pattern.get(at + 1)?, true, at + 2)),
        value => Some((value, false, at + 1)),
    }
}

/// The members' union, joining `a-z` ranges; `None` when find reads the
/// bracket as matching nothing. In search, `--` between two nonempty
/// operands subtracts, left to right (D155).
fn assemble(members: &[Member], dialect: Dialect) -> Result<Option<Class>, Error> {
    if let Some(at) = difference(members, dialect) {
        let (Some(mut left), Some(right)) = (
            assemble(&members[..at], dialect)?,
            assemble(&members[at + 2..], dialect)?,
        ) else {
            return Ok(None);
        };
        for (word, bits) in left.0.iter_mut().zip(right.0) {
            *word &= !bits;
        }
        return Ok(Some(left));
    }
    let fold = dialect.fold();
    let mut class = Class::EMPTY;
    let mut valid = true;
    let mut at = 0;
    while at < members.len() {
        if let [
            Member::Byte { value: first, .. },
            Member::Byte {
                value: b'-',
                plain: true,
                ..
            },
            last,
            ..,
        ] = members[at..]
        {
            at += 3;
            let Member::Byte { value: last, .. } = last else {
                // Only find has sets here; git reads that shape above.
                valid = false;
                continue;
            };
            if first > last {
                match dialect {
                    Dialect::Gitignore => {
                        class.insert(first);
                        continue;
                    }
                    Dialect::Override | Dialect::Search { .. } => {
                        return Err(Error::ReversedRange);
                    }
                    Dialect::Find { .. } => {}
                }
            }
            let gnu = dialect == Dialect::Find { fold: true };
            let key = |byte: u8| if gnu { byte.to_ascii_lowercase() } else { byte };
            for byte in (0..=u8::MAX).filter(|byte| (key(first)..=key(last)).contains(&key(*byte)))
            {
                class.insert_cases(byte, fold);
            }
            continue;
        }
        match members[at] {
            Member::Byte { value, exact, .. } => class.insert_cases(value, fold && !exact),
            // C-locale classes ignore folding: `[[:upper:]]` matches only
            // upper case under find's `-iname`.
            Member::Set(set) => {
                for (word, bits) in class.0.iter_mut().zip(set.0) {
                    *word |= bits;
                }
            }
            Member::Invalid => valid = false,
        }
        at += 1;
    }
    Ok(valid.then_some(class))
}

/// Where the last subtraction's `--` starts: a search bracket's two plain
/// hyphens with a member on each side. The last, so `a--b--c` is
/// `(a--b)--c`; `[+--]`, with nothing after, stays the range `+`..`-`.
fn difference(members: &[Member], dialect: Dialect) -> Option<usize> {
    let hyphen = |member: &Member| {
        matches!(
            member,
            Member::Byte {
                value: b'-',
                plain: true,
                ..
            }
        )
    };
    if !matches!(dialect, Dialect::Search { .. }) {
        return None;
    }
    (1..members.len().saturating_sub(2))
        .rev()
        .find(|&at| hyphen(&members[at]) && hyphen(&members[at + 1]))
}

/// A POSIX class in the C locale. Git's `[:space:]` omits vertical tab and
/// form feed, which GNU's includes; both were checked against the tools
/// (git 2.54, findutils 4.11.0).
fn posix(name: &[u8], dialect: Dialect) -> Option<Class> {
    let test: fn(u8) -> bool = match name {
        b"alnum" => |byte| byte.is_ascii_alphanumeric(),
        b"alpha" => |byte| byte.is_ascii_alphabetic(),
        b"blank" => |byte| matches!(byte, b' ' | b'\t'),
        b"cntrl" => |byte| byte.is_ascii_control(),
        b"digit" => |byte| byte.is_ascii_digit(),
        b"graph" => |byte| byte.is_ascii_graphic(),
        b"lower" => |byte| byte.is_ascii_lowercase(),
        b"print" => |byte| byte.is_ascii_graphic() || byte == b' ',
        b"punct" => |byte| byte.is_ascii_punctuation(),
        b"space" if dialect == Dialect::Gitignore => {
            |byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
        }
        b"space" => |byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 11 | 12),
        b"upper" => |byte| byte.is_ascii_uppercase(),
        b"xdigit" => |byte| byte.is_ascii_hexdigit(),
        _ => return None,
    };
    let mut class = Class::EMPTY;
    for byte in (0..=u8::MAX).filter(|byte| test(*byte)) {
        class.insert(byte);
    }
    Some(class)
}

impl Class {
    pub(crate) const EMPTY: Self = Self([0; 4]);

    pub(crate) fn contains(self, byte: u8) -> bool {
        self.0[usize::from(byte >> 6)] >> (byte & 63) & 1 == 1
    }

    fn insert(&mut self, byte: u8) {
        self.0[usize::from(byte >> 6)] |= 1 << (byte & 63);
    }

    /// Inserts `byte`, and with `fold` its other ASCII case.
    fn insert_cases(&mut self, byte: u8, fold: bool) {
        self.insert(byte);
        if fold {
            self.insert(byte.to_ascii_lowercase());
            self.insert(byte.to_ascii_uppercase());
        }
    }

    fn complement(self) -> Self {
        Self(self.0.map(|word| !word))
    }
}
