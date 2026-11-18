//! Search path globs and literal extraction. Each case names the input
//! where a plausible wrong extractor gives a different answer.

use ferret_glob::{Dialect, Glob};

use crate::pattern::{PathGlob, regex_literal};

/// The literal the planner takes from a search glob: a name glob's own, or
/// a path glob's last component's.
fn search_glob_literal(glob: &[u8]) -> Option<Vec<u8>> {
    if glob.contains(&b'/') {
        PathGlob::new(glob, false)
            .unwrap()
            .name()
            .and_then(Glob::required_literal)
            .map(<[u8]>::to_vec)
    } else {
        Glob::new(glob, Dialect::Search { fold: false })
            .unwrap()
            .required_literal()
            .map(<[u8]>::to_vec)
    }
}

fn literal(pattern: &str, fold: bool) -> Option<String> {
    regex_literal(pattern, fold).map(|l| String::from_utf8(l).unwrap())
}

#[test]
fn a_regex_literal_is_only_what_every_match_contains() {
    let cases: &[(&str, bool, Option<&str>)] = &[
        (r"^main\.rs$", false, Some("main.rs")),
        // Optional characters are not required: `abc` would miss "bc".
        ("a?bc", false, Some("bc")),
        ("abc*d", false, Some("ab")),
        // `+` keeps its character but ends the run: "abbc" lacks "abc".
        ("ab+c", false, Some("ab")),
        // A counted repetition's body is not text: not "2".
        ("a{2}", false, None),
        ("xy{2,3}zzz", false, Some("zzz")),
        // An alternation guarantees nothing, however long its arms.
        ("foobar|x", false, None),
        // Flags can change what a literal means (`(?x)` drops spaces).
        ("(?x)a b c", false, None),
        // Scanning stops at a group or class; nothing inside one counts.
        ("ab(cdef)ghijk", false, Some("ab")),
        ("[]a]xyz", false, None),
        // `\x41` is "A", not "41"; scanning stops there.
        (r"ab\x41cdef", false, Some("ab")),
        (r"\d+\.rs", false, Some(".rs")),
        (r"\<word", false, Some("word")),
        // Folded, `k` and `s` also match non-ASCII letters (KELVIN SIGN,
        // LONG S), which the ASCII-folding scanner cannot find.
        ("kbar", true, Some("bar")),
        ("tests", true, Some("te")),
        ("tests", false, Some("tests")),
        ("caf\u{e9}s", true, Some("caf")),
        (".*", false, None),
    ];
    for &(pattern, fold, expect) in cases {
        assert_eq!(
            literal(pattern, fold).as_deref(),
            expect,
            "{pattern:?} fold={fold}"
        );
    }
}

#[test]
fn a_glob_literal_comes_from_its_last_component() {
    let cases: &[(&[u8], Option<&[u8]>)] = &[
        (b"*.rs", Some(b".rs")),
        (b"src/**/*_test.go", Some(b"_test.go")),
        (b"**", None),
        (b"src/**", None),
        (b"a[bc]def", Some(b"def")),
        (b"x?yy", Some(b"yy")),
        // `longname/` is a directory; the name is `*.c`.
        (b"longname/*.c", Some(b".c")),
    ];
    for &(glob, expect) in cases {
        assert_eq!(
            search_glob_literal(glob).as_deref(),
            expect,
            "{}",
            glob.escape_ascii()
        );
    }
}

#[test]
fn search_globs_follow_path_rules() {
    let matches = |glob: &[u8], subject: &[u8]| {
        if glob.contains(&b'/') {
            PathGlob::new(glob, false).unwrap().matches(subject)
        } else {
            Glob::new(glob, Dialect::Search { fold: false })
                .unwrap()
                .matches(subject)
        }
    };
    let cases: &[(&[u8], &[u8], bool)] = &[
        (b"*.rs", b"main.rs", true),
        (b"*.rs", b"main.rsx", false),
        (b"*.rs", b"main.RS", false),
        (b"?.rs", b"a.rs", true),
        (b"?.rs", b"ab.rs", false),
        (b"[ab].c", b"b.c", true),
        (b"[!ab].c", b"b.c", false),
        (b"[!ab].c", b"z.c", true),
        (b"[a-c]x", b"bx", true),
        (b"a.c", b"abc", false),
        // A class never matches `/`, negated or as a range spanning it
        // (`.` is 0x2e, `0` is 0x30).
        (b"src/*[!x]*.rs", b"/w/src/a/b.rs", false),
        (b"src/*[!x]*.rs", b"/w/src/ab.rs", true),
        (b"d/a[.-0]b", b"/w/d/a/b", false),
        (b"d/a[.-0]b", b"/w/d/a.b", true),
        // Regex syntax in a glob is literal.
        (b"a+(b)", b"a+(b)", true),
        (b"a+(b)", b"aab", false),
        // A path glob matches trailing components, at a boundary.
        (b"src/**/*.rs", b"/w/src/a/b.rs", true),
        (b"src/**/*.rs", b"/w/src/b.rs", true),
        (b"src/**/*.rs", b"/w/mysrc/b.rs", false),
        (b"src/*.rs", b"/w/src/a/b.rs", false),
        (b"/w/*.rs", b"/w/a.rs", true),
        (b"/w/*.rs", b"/x/w/a.rs", false),
        (b"src/**", b"/w/src/a/b", true),
        // A trailing `**` needs a component; a star never spans one.
        (b"src/**", b"/w/src", false),
        (b"src/**", b"/w/src/", true),
        (b"/**", b"/", true),
        (b"d/a*b", b"/w/d/a/b", false),
        (b"d/a*b", b"/w/d/a.b", true),
        (b"a/**/**/b", b"/a/b", true),
        (b"a/**/b", b"/a/x/y/b", true),
        (b"**/b", b"/b", true),
        // No escapes: a backslash is a literal byte.
        (b"d/a\\*", b"/w/d/a\\x", true),
        // Without `**`, a path glob is its parts against as many trailing
        // components: a path with fewer has none to match, and an
        // anchored glob takes every component.
        (b"w/src/*.rs", b"src/a.rs", false),
        (b"src/*.rs", b"src/a.rs", true),
        (b"/w/*", b"/w/a/b", false),
        (b"/w/*/b", b"/w/a/b", true),
        (b"/*", b"/", true),
        (b"a//b", b"/w/a//b", true),
        (b"a//b", b"/w/a/b", false),
        // Bytes that are not UTF-8 are matched as bytes.
        (b"\xff*", b"\xffx", true),
    ];
    for &(glob, subject, expect) in cases {
        assert_eq!(
            matches(glob, subject),
            expect,
            "{} on {}",
            glob.escape_ascii(),
            subject.escape_ascii()
        );
    }
}

/// The direct comparison a path glob without `**` takes agrees with the
/// stepped matcher every glob can take, over globs and paths built from the
/// same few components, anchored or not, shorter and longer than each
/// other.
#[test]
fn a_path_glob_without_globstar_matches_as_stepping_does() {
    let parts: &[&[u8]] = &[b"", b"a", b"*", b"?", b"[ab]", b"a*"];
    let segments: &[&[u8]] = &[b"", b"a", b"b", b"ab"];
    let mut globs = Vec::new();
    for count in 1..=3 {
        for mut i in 0..parts.len().pow(count) {
            let mut glob = Vec::new();
            for k in 0..count {
                if k > 0 {
                    glob.push(b'/');
                }
                glob.extend_from_slice(parts[i % parts.len()]);
                i /= parts.len();
            }
            if glob.contains(&b'/') {
                globs.push(glob);
            }
        }
    }
    let mut paths = Vec::new();
    for count in 1..=4u32 {
        for mut i in 0..segments.len().pow(count) {
            let mut path = Vec::new();
            for k in 0..count {
                if k > 0 {
                    path.push(b'/');
                }
                path.extend_from_slice(segments[i % segments.len()]);
                i /= segments.len();
            }
            paths.push(path);
        }
    }
    let mut matched = 0;
    for glob in &globs {
        let compiled = PathGlob::new(glob, false).unwrap();
        for path in &paths {
            let stepped = compiled.stepped(path);
            assert_eq!(
                compiled.matches(path),
                stepped,
                "{} on {}",
                glob.escape_ascii(),
                path.escape_ascii()
            );
            matched += usize::from(stepped);
        }
    }
    // Both answers occur often, so agreement is not agreement on `false`.
    assert!(matched > 1000 && matched < globs.len() * paths.len() / 2);
}
