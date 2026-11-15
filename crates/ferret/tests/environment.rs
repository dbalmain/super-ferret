//! The inventory follows the real runtime readers, including debug-only seams.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn quoted_names(source: &str) -> BTreeSet<&str> {
    source
        .split('"')
        .skip(1)
        .step_by(2)
        .filter(|name| {
            !name.is_empty()
                && !name.ends_with('_')
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
        })
        .collect()
}

fn read_names(source: &str) -> BTreeSet<&str> {
    source
        .split("env::var")
        .skip(1)
        .map(|call| {
            let Some((_, argument)) = call.split_once('(') else {
                panic!("missing environment reader argument");
            };
            let Some(name) = argument.trim_start().strip_prefix('"') else {
                panic!("seam readers must name their variables literally");
            };
            let Some((name, _)) = name.split_once('"') else {
                panic!("unterminated environment variable name");
            };
            name
        })
        .collect()
}

fn function<'a>(source: &'a str, name: &str) -> &'a str {
    let Some(start) = source.find(&format!("fn {name}(")) else {
        panic!("missing function {name}");
    };
    let Some(body) = source[start..].find('{').map(|offset| start + offset) else {
        panic!("missing body for {name}");
    };
    let mut depth = 0;
    for (offset, byte) in source[body..].bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[start..=body + offset];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated function {name}");
}

fn sources(dir: &Path, paths: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("tests" | "tests.rs" | "build.rs")
        ) {
            continue;
        }
        if path.is_dir() {
            sources(&path, paths)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            paths.push(path);
        }
    }
    Ok(())
}

#[test]
fn environment_inventory_matches_runtime_readers() {
    // Previously ENV.md was a hand-maintained list, so an added read or stale
    // table row could silently change the documented inputs.
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let host = fs::read_to_string(workspace.join("crates/ferret/src/environment.rs")).unwrap();
    assert_eq!(
        host.matches("env::var").count(),
        function(&host, "read").matches("env::var").count(),
        "all host reads must stay in read"
    );
    let mut actual: BTreeSet<String> = quoted_names(function(&host, "read"))
        .into_iter()
        .map(str::to_owned)
        .collect();
    let seams = [
        ("ferret-catalog/src/lib.rs", "fault_environment"),
        ("ferret-index/src/store.rs", "hit"),
        ("ferret-query/src/threads.rs", "refused_for_tests"),
    ];
    let mut allowed = vec![workspace.join("crates/ferret/src/environment.rs")];
    for (file, name) in seams {
        let path = workspace.join("crates").join(file);
        let source = fs::read_to_string(&path).unwrap();
        let reader = function(&source, name);
        assert_eq!(
            source.matches("env::var").count(),
            reader.matches("env::var").count(),
            "all seam reads must stay in {name}"
        );
        actual.extend(read_names(reader).into_iter().map(str::to_owned));
        allowed.push(path);
    }
    // Find's lazy zone selection is exercised in library-only GNU subprocesses.
    let zone = workspace.join("crates/ferret-query/src/find/zone.rs");
    let source = fs::read_to_string(&zone).unwrap();
    for name in ["directory", "load"] {
        actual.extend(
            read_names(function(&source, name))
                .into_iter()
                .map(str::to_owned),
        );
    }
    assert_eq!(
        source.matches("env::var").count(),
        ["directory", "load"]
            .into_iter()
            .map(|name| { function(&source, name).matches("env::var").count() })
            .sum::<usize>(),
        "all zone reads must stay in directory/load"
    );
    allowed.push(zone);

    let mut paths = Vec::new();
    sources(&workspace.join("crates"), &mut paths).unwrap();
    for path in paths {
        let source = fs::read_to_string(&path).unwrap();
        // Inline unit-test modules are trailing; out-of-line declarations must
        // not hide product items following `mod tests;` (crawl's lib.rs).
        let product = source.split("#[cfg(test)]\nmod tests {").next().unwrap();
        if product.contains("env::var") {
            assert!(
                allowed.contains(&path),
                "environment read outside the readers: {}",
                path.display()
            );
        }
    }

    let inventory = fs::read_to_string(workspace.join("docs/ENV.md")).unwrap();
    let runtime = inventory.split("## Unit-test callbacks").next().unwrap();
    let documented: BTreeSet<String> = runtime
        .lines()
        .filter(|line| line.starts_with("| `"))
        .flat_map(|line| {
            line.split('|')
                .nth(1)
                .unwrap()
                .split('`')
                .skip(1)
                .step_by(2)
        })
        .map(str::to_owned)
        .collect();
    assert_eq!(
        actual, documented,
        "runtime environment readers and ENV.md drifted"
    );
}
