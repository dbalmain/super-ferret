use crate::{Atom, Dialect, Error, Glob};

const GITIGNORE: Dialect = Dialect::Gitignore;
const OVERRIDE: Dialect = Dialect::Override;
const FIND: Dialect = Dialect::Find { fold: false };
const IFIND: Dialect = Dialect::Find { fold: true };
const SEARCH: Dialect = Dialect::Search { fold: false };
const ISEARCH: Dialect = Dialect::Search { fold: true };

/// Each row: pattern, dialects, subject, and whether it matches (or the
/// compile error). Rows come in groups that discriminate between dialects
/// reading the same bytes differently.
#[test]
fn dialects_read_the_same_bytes_differently() {
    type Row<'a> = (&'a [u8], &'a [Dialect], &'a [u8], Result<bool, Error>);
    let all: &[Dialect] = &[GITIGNORE, OVERRIDE, FIND, IFIND, SEARCH, ISEARCH];
    let escaping: &[Dialect] = &[GITIGNORE, OVERRIDE, FIND, IFIND];
    let rows: &[Row] = &[
        // Shared syntax.
        (b"*.rs", all, b"main.rs", Ok(true)),
        (b"*.rs", all, b"main.rsx", Ok(false)),
        (b"?.rs", all, b"ab.rs", Ok(false)),
        (b"[!ab].c", all, b"b.c", Ok(false)),
        (b"[^ab].c", all, b"z.c", Ok(true)),
        (b"[]a]", all, b"]", Ok(true)),
        (b"[!]a]", all, b"]", Ok(false)),
        (b"[a-c]x", all, b"bx", Ok(true)),
        (b"[a-]", all, b"-", Ok(true)),
        (b"[a-c-e]", all, b"-", Ok(true)),
        (b"[a-c-e]", all, b"d", Ok(false)),
        // A Glob never splits its subject: `*` spans `/` in every dialect,
        // and callers that need components split first (find's `-path` is
        // the one caller that wants the whole path).
        (b"a*b", all, b"a/b", Ok(true)),
        (b"a?b", all, b"a/b", Ok(true)),
        // `{a,b}` is literal in every dialect: rg expands alternation over
        // the whole pattern before it is split into components.
        (b"{a,b}", all, b"{a,b}", Ok(true)),
        (b"{a,b}", all, b"a", Ok(false)),
        // Escapes: a backslash quotes the next byte, except in search.
        (b"\\*", escaping, b"*", Ok(true)),
        (b"\\*", escaping, b"x", Ok(false)),
        (b"\\*", &[SEARCH, ISEARCH], b"\\x", Ok(true)),
        (b"[\\]]", escaping, b"]", Ok(true)),
        (b"[a\\-c]", escaping, b"b", Ok(false)),
        (b"[a\\-c]", escaping, b"-", Ok(true)),
        // Trailing backslash.
        (
            b"a\\",
            &[GITIGNORE, OVERRIDE],
            b"a",
            Err(Error::TrailingBackslash),
        ),
        (b"a\\", &[FIND, IFIND], b"a\\", Ok(false)),
        (b"a\\", &[SEARCH, ISEARCH], b"a\\", Ok(true)),
        // Unclosed brackets.
        (b"a[b", &[GITIGNORE, OVERRIDE], b"a[b", Err(Error::Class)),
        (b"a[b", &[FIND, IFIND, SEARCH, ISEARCH], b"a[b", Ok(true)),
        // POSIX classes, and git's narrower `[:space:]`.
        (b"[[:digit:]]", &[GITIGNORE, FIND, IFIND], b"7", Ok(true)),
        (b"[[:digit:]]", &[OVERRIDE, SEARCH], b"7", Ok(false)),
        (b"[[:digit:]]", &[OVERRIDE, SEARCH], b"d]", Ok(true)),
        (b"[[:space:]]", &[GITIGNORE], b"\x0c", Ok(false)),
        (b"[[:space:]]", &[FIND], b"\x0c", Ok(true)),
        (b"[[:nope:]]", &[GITIGNORE], b"n", Err(Error::Class)),
        (b"[![:nope:]]", &[FIND], b"n", Ok(false)),
        (b"[[:alp\\ha:]]", &[GITIGNORE], b"a", Err(Error::Class)),
        (b"[[=a=]]", &[FIND], b"a", Ok(true)),
        (b"[[=a=]]", &[GITIGNORE], b"=]", Ok(true)),
        // Git's raw-bracket reading of a class after a range hyphen.
        (b"[a-[:alpha:]]", &[GITIGNORE], b"a]", Ok(true)),
        (b"[a-[:alpha:]]", &[GITIGNORE], b"b]", Ok(false)),
        (b"[a-[:alpha:]]", &[FIND], b"a]", Ok(false)),
        (b"q[a-[:alpha:]]", &[GITIGNORE], b"ql]", Ok(true)),
        (b"q[a-[:alpha:]]", &[GITIGNORE], b"q:]", Ok(true)),
        (b"q[a-[:alpha:]]", &[GITIGNORE], b"qb]", Ok(false)),
        (b"q[a-[:alpha:]]", &[FIND], b"ql]", Ok(false)),
        // ... and one with an escape reads the same way, as git has no name
        // to reject there.
        (b"q[a-[:x\\y:]]", &[GITIGNORE], b"qy]", Ok(true)),
        (b"q[-[:alpha:]]", &[GITIGNORE], b"qz", Ok(true)),
        (b"q[a-c-[:alpha:]]", &[GITIGNORE], b"q-", Ok(true)),
        // Reversed ranges.
        (b"[z-a]", &[GITIGNORE], b"z", Ok(true)),
        (b"[z-a]", &[GITIGNORE], b"m", Ok(false)),
        (b"[z-a]", &[FIND], b"z", Ok(false)),
        (
            b"[z-a]",
            &[OVERRIDE, SEARCH],
            b"z",
            Err(Error::ReversedRange),
        ),
        // Search subtracts with `--` (D155 B); the others read a hyphen.
        (b"[0-9--4]", &[SEARCH], b"4", Ok(false)),
        (b"[0-9--4]", &[SEARCH], b"5", Ok(true)),
        (b"[0-9--4]", &[SEARCH], b".", Ok(false)),
        (b"[0-9--4]", &[FIND, OVERRIDE], b"4", Ok(true)),
        (b"[0-9--4]", &[FIND, OVERRIDE], b".", Ok(true)),
        (b"[!0-9--4]", &[SEARCH], b"4", Ok(true)),
        (b"[!0-9--4]", &[SEARCH], b"5", Ok(false)),
        (b"[a--b]", &[SEARCH], b"a", Ok(true)),
        (b"[a--b]", &[SEARCH], b"b", Ok(false)),
        (b"[a--b]", &[OVERRIDE], b"a", Err(Error::ReversedRange)),
        (b"[a-z--aeiou]", &[SEARCH], b"e", Ok(false)),
        (b"[a-z--aeiou]", &[SEARCH], b"t", Ok(true)),
        (b"[a-z--aeiou--t]", &[SEARCH], b"t", Ok(false)),
        (b"[a-z--aeiou--t]", &[SEARCH], b"s", Ok(true)),
        (b"[a-z--E]", &[ISEARCH], b"e", Ok(false)),
        (b"[a-z--E]", &[ISEARCH], b"F", Ok(true)),
        (b"[+--]", &[SEARCH], b",", Ok(true)),
        (b"[--4]", &[SEARCH], b"0", Ok(true)),
        // Operators are found left to right without overlap: `[a---b]` is
        // `a` less `-b`, not `a-` less `b`.
        (b"[a---b]", &[SEARCH], b"a", Ok(true)),
        (b"[a---b]", &[SEARCH], b"-", Ok(false)),
        (b"[!a---b]", &[SEARCH], b"-", Ok(true)),
        (b"[a\\---b]", &[SEARCH], b"-", Ok(false)),
        (b"[]--a]", &[SEARCH], b"]", Ok(true)),
        (b"[a--a]", &[SEARCH], b"a", Ok(false)),
        // An operand between two operators may be empty, as in regex.
        (b"[a----b]", &[SEARCH], b"a", Ok(true)),
        (b"[a----b]", &[SEARCH], b"-", Ok(false)),
        (b"[!a----b]", &[SEARCH], b"a", Ok(false)),
        (b"[!a----b]", &[SEARCH], b"-", Ok(true)),
        (b"[a-----b]", &[SEARCH], b"a", Ok(true)),
        (b"[a-----b]", &[SEARCH], b"-", Ok(false)),
        (b"[a-c--d]", &[SEARCH], b"b", Ok(true)),
        // Folding: literals and ranges fold, find's C-locale classes and
        // `[=x=]` do not.
        (b"*.RS", &[IFIND, ISEARCH], b"a.rs", Ok(true)),
        (b"*.RS", &[FIND, SEARCH, GITIGNORE], b"a.rs", Ok(false)),
        (b"[A-C]x", &[IFIND, ISEARCH], b"bX", Ok(true)),
        (b"[[:upper:]]", &[IFIND], b"a", Ok(false)),
        (b"[[=A=]]", &[IFIND], b"a", Ok(false)),
        (b"[[=A=]-C]", &[IFIND], b"b", Ok(true)),
        // A folded range straddling letters: find folds its endpoints, as
        // GNU does; search takes the range plus each letter's other case,
        // as the regex lowering it replaced did.
        (b"[A-z]", &[ISEARCH], b"_", Ok(true)),
        (b"[A-z]", &[IFIND], b"_", Ok(false)),
        (b"[A-z]", &[IFIND, ISEARCH], b"Q", Ok(true)),
        (b"[0-_]", &[ISEARCH], b"q", Ok(true)),
        (b"[0-_]", &[IFIND], b"q", Ok(false)),
        (b"[0-_]", &[IFIND], b"5", Ok(true)),
        (b"[Z-a]", &[ISEARCH], b"z", Ok(true)),
        (b"[Z-a]", &[ISEARCH], b"_", Ok(true)),
        (b"[Z-a]", &[IFIND], b"z", Ok(false)),
        (b"[Z-a]", &[IFIND], b"_", Ok(false)),
        (b"[0-Z]", &[IFIND, ISEARCH], b"q", Ok(true)),
        (b"[0-Z]", &[ISEARCH], b"_", Ok(false)),
        (b"[0-Z]", &[IFIND], b"_", Ok(true)),
    ];
    for (pattern, dialects, subject, expected) in rows {
        for dialect in *dialects {
            let got = Glob::new(pattern, *dialect).map(|glob| glob.matches(subject));
            assert_eq!(
                got,
                *expected,
                "{} {dialect:?} on {}",
                pattern.escape_ascii(),
                subject.escape_ascii()
            );
        }
    }
}

#[test]
fn atoms_join_literal_runs_and_star_runs() {
    let glob = Glob::new(b"a\\*b**[x]?", GITIGNORE).unwrap();
    let [Atom::Literal(run), Atom::Star, Atom::Class(_), Atom::Any] = &*glob.atoms else {
        panic!("{:?}", glob.atoms);
    };
    assert_eq!(&**run, b"a*b");
    assert!(glob.can_match());
    assert!(
        !Glob::new(b"x[![:print:][:cntrl:]\x80-\xff]", FIND)
            .unwrap()
            .can_match()
    );
    assert!(Glob::new(b"**", FIND).unwrap().matches(b""));
    assert!(!Glob::new(b"?*", FIND).unwrap().matches(b""));
}

// Membership observed with git 2.54 for every filesystem-representable
// single-byte name except slash, dot, and dot-dot, which Unix resolves as
// path syntax; NUL cannot occur in a path. Hex pairs are the matched bytes.
const GIT_MEMBERSHIP: &[(&str, &str)] = &[
    (
        "alnum",
        "303132333435363738394142434445464748494a4b4c4d4e4f505152535455565758595a6162636465666768696a6b6c6d6e6f707172737475767778797a",
    ),
    (
        "alpha",
        "4142434445464748494a4b4c4d4e4f505152535455565758595a6162636465666768696a6b6c6d6e6f707172737475767778797a",
    ),
    ("blank", "0920"),
    (
        "cntrl",
        "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f7f",
    ),
    ("digit", "30313233343536373839"),
    (
        "graph",
        "2122232425262728292a2b2c2d303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e",
    ),
    (
        "lower",
        "6162636465666768696a6b6c6d6e6f707172737475767778797a",
    ),
    (
        "print",
        "202122232425262728292a2b2c2d303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e",
    ),
    (
        "punct",
        "2122232425262728292a2b2c2d3a3b3c3d3e3f405b5c5d5e5f607b7c7d7e",
    ),
    ("space", "090a0d20"),
    (
        "upper",
        "4142434445464748494a4b4c4d4e4f505152535455565758595a",
    ),
    ("xdigit", "30313233343536373839414243444546616263646566"),
];

#[test]
fn gitignore_classes_match_the_git_254_byte_tables() {
    for (name, hex) in GIT_MEMBERSHIP {
        let glob = Glob::new(format!("[[:{name}:]]").as_bytes(), GITIGNORE).unwrap();
        let observed: Vec<u8> = hex
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        for byte in 1..=u8::MAX {
            if byte == b'/' || byte == b'.' {
                continue;
            }
            assert_eq!(
                glob.matches(&[byte]),
                observed.contains(&byte),
                "{name} {byte:#04x}"
            );
        }
        assert_eq!(glob.matches(&[0]), *name == "cntrl", "{name} NUL");
        let punctuation = matches!(*name, "graph" | "print" | "punct");
        assert_eq!(glob.matches(b"/"), punctuation, "{name} slash");
        assert_eq!(glob.matches(b"."), punctuation, "{name} dot");
    }
}

// Independent dynamic-programming specification for the allocation-free
// matcher. Overlapping stars must retry the suffix at later positions, and
// a leading star's tail check must agree with the general loop.
fn reference(glob: &Glob, text: &[u8]) -> bool {
    let mut row = vec![false; text.len() + 1];
    row[0] = true;
    for atom in &glob.atoms {
        let mut next = vec![false; row.len()];
        for at in 0..row.len() {
            if !row[at] {
                continue;
            }
            match atom {
                Atom::Star => next[at..].fill(true),
                Atom::Any if at < text.len() => next[at + 1] = true,
                Atom::Class(class) if at < text.len() && class.contains(text[at]) => {
                    next[at + 1] = true;
                }
                Atom::Literal(run) => {
                    let end = at + run.len();
                    let head = text.get(at..end);
                    if head.is_some_and(|head| {
                        head == &**run || (glob.fold && head.eq_ignore_ascii_case(run))
                    }) {
                        next[end] = true;
                    }
                }
                _ => {}
            }
        }
        row = next;
    }
    row[text.len()]
}

fn words(alphabet: &[&[u8]], length: usize) -> Vec<Vec<u8>> {
    let mut words = vec![Vec::new()];
    let mut level = vec![Vec::new()];
    for _ in 0..length {
        level = level
            .iter()
            .flat_map(|prefix| {
                alphabet.iter().map(|suffix| {
                    let mut word = prefix.clone();
                    word.extend_from_slice(suffix);
                    word
                })
            })
            .collect();
        words.extend(level.iter().cloned());
    }
    words
}

#[test]
fn stars_and_fixed_width_tails_match_the_language_specification() {
    let patterns = words(
        &[b"a", b"b", b"*", b"?", b"[ab]", b"[!ab]", b"\\*", b"\\"],
        3,
    );
    let texts = words(&[b"a", b"b", b"A", b"/", b".", b"\xff"], 3);
    for dialect in [FIND, IFIND, SEARCH, ISEARCH] {
        for bytes in &patterns {
            let glob = Glob::new(bytes, dialect).unwrap();
            for text in &texts {
                assert_eq!(
                    glob.matches(text),
                    reference(&glob, text),
                    "{bytes:?} {text:?} {dialect:?}"
                );
            }
        }
    }
}

#[test]
fn pathological_stars_have_bounded_work() {
    for n in [64, 256, 1024] {
        let text = "a".repeat(n);
        let stars = format!("{}b", "*a".repeat(n / 8));
        let literals = format!("{}b", "a".repeat(n));
        let classes = format!("{}b", "[a]".repeat(n / 8));
        for (label, source, path) in [
            ("star runs", stars, text.clone()),
            ("long literal", literals, format!("{text}c")),
            ("classes", classes, format!("{text}c")),
        ] {
            let glob = Glob::new(source.as_bytes(), GITIGNORE).unwrap();
            let mut steps = 0;
            let matched = glob.matches_observed(path.as_bytes(), || steps += 1);
            assert!(!matched, "{label} unexpectedly matched at n={n}");
            // Counts matcher loop/retry iterations. Literal byte comparisons
            // and class lookups are not included; each is bounded by the
            // compiled pattern width per matcher iteration.
            let bound = 8 * source.len() * path.len();
            assert!(steps <= bound, "{label} n={n}: {steps} > {bound}");
        }
    }
}

#[test]
fn a_long_subtraction_chain_compiles_in_constant_stack() {
    // 100,000 operators: recursion per operator would overflow a test
    // thread's 2 MiB stack long before this.
    let source = format!("[a{}]", "--b".repeat(100_000));
    let glob = Glob::new(source.as_bytes(), SEARCH).unwrap();
    assert!(glob.matches(b"a"));
    assert!(!glob.matches(b"b"));
}

#[test]
fn a_long_gitignore_bracket_compiles_in_linear_time() {
    // 100,000 `-[:alpha:]` groups: a parser that regroups the members so far
    // at every `[` took quadratic time here. Each hyphen follows a class, so
    // none is a range and every class is real.
    let source = format!("q[{}]", "-[:alpha:]".repeat(100_000));
    let glob = Glob::new(source.as_bytes(), GITIGNORE).unwrap();
    assert!(glob.matches(b"q-"));
    assert!(glob.matches(b"qz"));
    assert!(!glob.matches(b"q0"));
}
