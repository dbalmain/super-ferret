//! Search path globs, and the literal each name pattern guarantees, which is
//! what lets a glob or regex drive the name scan. Globs compile in
//! `ferret-glob`; this module owns only the path layer above them.
//!
//! The literals are syntax-only and conservative: one returned here occurs in
//! every name the pattern matches, and `None` means "scan every name", never
//! a wrong answer.

use ferret_glob::{Dialect, Glob};

/// A search glob with a `/`: it matches a path's trailing components, or
/// the whole path when it starts with `/`. Each component is a
/// [`Dialect::Search`] glob, so `*`, `?` and classes never match `/`, and a
/// `**` component matches any number of components; as the last component
/// it needs at least one, so `src/**` matches `/w/src/a/b` but not `/w/src`.
/// `src/**/*.rs` matches `/w/src/a/b.rs` and `/w/src/b.rs`.
#[derive(Debug)]
pub(crate) struct PathGlob {
    anchored: bool,
    /// Whether a part is a `**`, the only part that can match other than
    /// one component.
    globstar: bool,
    parts: Box<[Part]>,
}

#[derive(Debug)]
enum Part {
    Glob(Glob),
    Globstar,
}

impl PathGlob {
    pub(crate) fn new(glob: &[u8], fold: bool) -> Result<Self, ferret_glob::Error> {
        let parts = glob
            .split(|&byte| byte == b'/')
            .map(|component| match component {
                b"**" => Ok(Part::Globstar),
                _ => Glob::new(component, Dialect::Search { fold }).map(Part::Glob),
            })
            .collect::<Result<Box<[Part]>, _>>()?;
        Ok(Self {
            anchored: glob.starts_with(b"/"),
            globstar: parts.iter().any(|part| matches!(part, Part::Globstar)),
            parts,
        })
    }

    /// The glob of the last component, which a matching name matches.
    pub(crate) fn name(&self) -> Option<&Glob> {
        match self.parts.last() {
            Some(Part::Glob(glob)) => Some(glob),
            _ => None,
        }
    }

    /// Whether `path` matches. Without a `**` each part matches one
    /// component, so the parts are compared with the path's last components
    /// directly: one pass over the components, each costing what
    /// `Glob::matches` costs on it.
    pub(crate) fn matches(&self, path: &[u8]) -> bool {
        if self.globstar {
            return self.stepped(path);
        }
        let mut components = path.rsplit(|&byte| byte == b'/');
        let tail = self
            .parts
            .iter()
            .rev()
            .all(|part| match (part, components.next()) {
                (Part::Glob(glob), Some(component)) => glob.matches(component),
                _ => false,
            });
        tail && (!self.anchored || components.next().is_none())
    }

    /// Steps the set of reached part positions through the path one
    /// component at a time: O(parts x components) component matches. Any
    /// glob's answer, and [`PathGlob::matches`]'s for one with a `**`.
    pub(crate) fn stepped(&self, path: &[u8]) -> bool {
        let count = self.parts.len();
        let mut reached = vec![false; count + 1];
        let mut next = vec![false; count + 1];
        reached[0] = true;
        for component in path.split(|&byte| byte == b'/') {
            if !self.anchored {
                reached[0] = true;
            }
            self.skip_globstars(&mut reached);
            next.fill(false);
            for (at, part) in self.parts.iter().enumerate() {
                if !reached[at] {
                    continue;
                }
                match part {
                    Part::Glob(glob) => next[at + 1] |= glob.matches(component),
                    Part::Globstar => {
                        next[at] = true;
                        next[at + 1] |= at + 1 == count;
                    }
                }
            }
            std::mem::swap(&mut reached, &mut next);
        }
        self.skip_globstars(&mut reached);
        reached[count]
    }

    /// A `**` before the last component may match no components.
    fn skip_globstars(&self, reached: &mut [bool]) {
        for (at, part) in self.parts.iter().enumerate() {
            if reached[at] && matches!(part, Part::Globstar) && at + 1 < self.parts.len() {
                reached[at + 1] = true;
            }
        }
    }
}

/// A literal every match of `pattern` (a `regex`-crate pattern) must
/// contain: the longest run of plain characters before the first group or
/// class, none of them made optional by a quantifier.
///
/// Deliberately simple, and `None` whenever that is not obviously sound: an
/// alternation anywhere, or any `(?` group (flags such as `x` or `i` change
/// what a literal means). Scanning stops at the first `(` or `[` and at a
/// `\x`, `\u`, `\U`, `\p` or `\P` escape. Escaped punctuation counts as
/// literal, except `\<` and `\>` (word boundaries); other escapes such as
/// `\d` or `\b` end a run. When `fold` is set, a run also ends at any
/// non-ASCII character and at `k` and `s`, which fold to non-ASCII
/// characters under Unicode case rules (KELVIN SIGN, LONG S) and so would
/// not be found by the ASCII-folding scanner.
pub(crate) fn regex_literal(pattern: &str, fold: bool) -> Option<Vec<u8>> {
    if pattern.contains("(?") || has_alternation(pattern) {
        return None;
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut best = String::new();
    let mut run = String::new();
    let end_run = |run: &mut String, best: &mut String| {
        if run.len() > best.len() {
            *best = std::mem::take(run);
        }
        run.clear();
    };
    let mut i = 0;
    while i < chars.len() {
        let (literal, next) = match chars[i] {
            '(' | '[' => break,
            '\\' => match chars.get(i + 1) {
                Some('x' | 'u' | 'U' | 'p' | 'P') | None => break,
                Some('<' | '>') => (None, i + 2),
                Some(&c) if c.is_ascii_punctuation() => (Some(c), i + 2),
                Some(_) => (None, i + 2),
            },
            // A counted repetition's body is not literal.
            '{' => (
                None,
                chars[i..]
                    .iter()
                    .position(|&c| c == '}')
                    .map_or(chars.len(), |at| i + at + 1),
            ),
            '.' | '^' | '$' | ')' | ']' | '?' | '*' | '+' | '}' => (None, i + 1),
            c => (Some(c), i + 1),
        };
        match literal {
            Some(c) => {
                let usable = !(fold && (!c.is_ascii() || matches!(c, 'k' | 'K' | 's' | 'S')));
                match chars.get(next) {
                    // Optional: this character is not required.
                    Some('?' | '*' | '{') => end_run(&mut run, &mut best),
                    // Required, but what follows it is not adjacent.
                    Some('+') => {
                        if usable {
                            run.push(c);
                        }
                        end_run(&mut run, &mut best);
                    }
                    _ if usable => run.push(c),
                    _ => end_run(&mut run, &mut best),
                }
            }
            None => end_run(&mut run, &mut best),
        }
        i = next;
    }
    end_run(&mut run, &mut best);
    (!best.is_empty()).then(|| best.into_bytes())
}

/// Whether `pattern` has a `|` outside a class and not escaped.
fn has_alternation(pattern: &str) -> bool {
    let mut escaped = false;
    let mut class = 0;
    for c in pattern.chars() {
        match (escaped, c) {
            (true, _) => escaped = false,
            (false, '\\') => escaped = true,
            (false, '[') => class += 1,
            (false, ']') if class > 0 => class -= 1,
            (false, '|') if class == 0 => return true,
            _ => {}
        }
    }
    false
}
