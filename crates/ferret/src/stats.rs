//! `ferret stats`: the catalog's counts and section sizes, and a census of
//! what it holds: entries by type, depth and name length,
//! content states, file sizes, extensions, hard links and duplicate
//! content. Reads every section, so it costs what the file costs to read.
//! A running daemon answers from its selected pin and is not started by
//! this command; otherwise the published catalog is read locally.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use ferret_catalog::{
    BudgetUsage, Catalog, CompactionLimits, ContentState, InoId, Kind, NameId, Target,
};

use crate::cli::{Context, Exit, error};
use crate::index::bytes;

/// `ferret stats`.
pub fn run(context: &Context) -> Exit {
    let published = match ferret_catalog::log::Published::open(&context.index) {
        Ok(Some(published)) => published,
        Ok(None) => {
            error(&format!(
                "no index in {}: run `ferret index DIR` first",
                context.index.display()
            ));
            return Exit::Error;
        }
        Err(e) => {
            error(&crate::index::open_failed(context, &e));
            return Exit::Error;
        }
    };
    let usage = match published.budget_usage() {
        Ok(usage) => usage,
        Err(e) => {
            error(&e.to_string());
            return Exit::Error;
        }
    };
    let catalog = match published.into_lazy().load_all() {
        Ok(catalog) => catalog,
        Err(e) => {
            error(&e.to_string());
            return Exit::Error;
        }
    };
    crate::cli::print("stats", text(&context.index, &usage, &catalog).as_bytes())
}

/// The human census. `index` is the path printed in the header, which for a
/// daemon answer is the client's path rather than the daemon's canonical one.
pub(crate) fn text(index: &Path, usage: &BudgetUsage, catalog: &Catalog) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "index {}", index.display());
    budget(&mut text, usage, CompactionLimits::default());
    report(catalog, &mut Census::of(catalog), &mut text);
    text
}

/// The log budget lines: usage against the limits that request compaction,
/// read from the type the writer applies rather than restated here.
fn budget(out: &mut String, usage: &BudgetUsage, limits: CompactionLimits) {
    let _ = writeln!(
        out,
        "log {} bytes / {}, {} records / {}, {} transactions",
        usage.log_bytes, limits.log_bytes, usage.records, limits.records, usage.transactions
    );
    let _ = writeln!(
        out,
        "dirty inodes {}/{}, names {}/{} ({}%); dead base inodes {}, names {} ({}%)",
        usage.dirty_inodes,
        usage.base_inodes,
        usage.dirty_names,
        usage.base_names,
        limits.dirty_percent,
        usage.dead_inodes,
        usage.dead_names,
        limits.dead_percent
    );
}

/// Buckets `0`, `1`, `2–3`, `4–7`, …: bucket `i > 0` holds `2^(i-1)` up to
/// `2^i - 1`.
#[derive(Default)]
struct Histogram {
    counts: Vec<u64>,
    /// Summed values per bucket, for the size histogram's bytes.
    sums: Vec<u64>,
    values: Vec<u32>,
}

impl Histogram {
    fn add(&mut self, value: u64) {
        let bucket = (u64::BITS - value.leading_zeros()) as usize;
        if self.counts.len() <= bucket {
            self.counts.resize(bucket + 1, 0);
            self.sums.resize(bucket + 1, 0);
        }
        self.counts[bucket] += 1;
        self.sums[bucket] += value;
    }

    /// Also keeps `value` for percentiles; only for small values.
    fn add_kept(&mut self, value: u32) {
        self.add(value.into());
        self.values.push(value);
    }

    fn percentiles(&mut self) -> String {
        self.values.sort_unstable();
        let at = |q: f64| {
            let n = self.values.len();
            match n {
                0 => 0,
                _ => self.values[((n - 1) as f64 * q).round() as usize],
            }
        };
        format!(
            "median {}, p90 {}, p99 {}, max {}",
            at(0.5),
            at(0.9),
            at(0.99),
            at(1.0)
        )
    }

    fn range(bucket: usize) -> (u64, u64) {
        match bucket {
            0 => (0, 0),
            _ => (1 << (bucket - 1), (1 << bucket) - 1),
        }
    }
}

#[derive(Default)]
struct Census {
    files: u64,
    symlinks: u64,
    traversed: u64,
    ignored: u64,
    specials: u64,
    /// All names by kind, including stat-free ignored rows.
    names_by_kind: [u64; 7],
    depth: Histogram,
    name_len: Histogram,
    file_size: Histogram,
    /// Per content state: file inodes and their bytes.
    states: [(u64, u64); 4],
    /// Extension (lower-cased) to file names and bytes.
    extensions: HashMap<Vec<u8>, (u64, u64)>,
    /// File inodes with more than one name, and the names beyond the first.
    linked: (u64, u64),
    /// Documents held by more than one inode, the inodes beyond the first,
    /// and those inodes' bytes.
    duplicates: (u64, u64, u64),
    /// File inodes naming a document the docs section does not hold: a
    /// corrupt reference, since the decoder does not check an inode's DocId.
    dangling: u64,
}

impl Census {
    fn of(catalog: &Catalog) -> Census {
        let mut census = Census::default();
        let depth = census.walk_directories(catalog);
        let names_of = census.count_names(catalog, &depth);
        let held = census.count_inodes(catalog, &names_of);
        census.count_duplicates(held);
        census
    }

    /// Counts traversed directories, returning each directory's depth below
    /// its root.
    fn walk_directories(&mut self, catalog: &Catalog) -> HashMap<InoId, u32> {
        let mut depth = HashMap::new();
        let mut pending: Vec<_> = catalog.roots().map(|(id, _)| (id, 0u32)).collect();
        while let Some((dir, d)) = pending.pop() {
            depth.insert(dir, d);
            self.traversed += u64::from(catalog.is_traversed(dir));
            pending.extend(catalog.children(dir).filter_map(
                |id| match catalog.name(id).target() {
                    Target::Inode(child) if catalog.is_directory(child) => Some((child, d + 1)),
                    _ => None,
                },
            ));
        }
        depth
    }

    /// Counts names by kind, depth, length and extension, returning how many
    /// names each inode has.
    fn count_names(&mut self, catalog: &Catalog, depth: &HashMap<InoId, u32>) -> Vec<u32> {
        let mut names_of = vec![0u32; catalog.next_inode().0 as usize];
        for (_, name) in catalog.name_reader().runs_from(NameId(0)) {
            let kind = match name.target() {
                Target::Inode(inode) => {
                    names_of[inode.0 as usize] += 1;
                    catalog.kind(inode)
                }
                Target::Ignored(kind) => {
                    self.ignored += 1;
                    kind
                }
            };
            self.names_by_kind[kind as usize] += 1;
            self.depth.add_kept(depth[&name.parent] + 1);
            self.name_len.add_kept(name.bytes.len() as u32);
            if kind == Kind::File && matches!(name.target(), Target::Inode(_)) {
                let size = catalog.size(name.child);
                let entry = self.extensions.entry(extension(name.bytes)).or_default();
                entry.0 += 1;
                entry.1 += size;
            }
        }
        names_of
    }

    /// Counts non-directory inodes by kind, size, content state and links,
    /// returning (document, bytes) per holding inode, in inode order. Counted
    /// by sorting, not by an array indexed by DocId: ids are sparse after
    /// churn, and nothing is sized by `next_doc` (D36 B).
    fn count_inodes(&mut self, catalog: &Catalog, names_of: &[u32]) -> Vec<(u32, u64)> {
        let mut held = Vec::new();
        for id in catalog.inode_ids().filter(|&id| !catalog.is_directory(id)) {
            match catalog.kind(id) {
                Kind::Symlink => {
                    self.symlinks += 1;
                    continue;
                }
                Kind::File => {}
                _ => {
                    self.specials += 1;
                    continue;
                }
            }
            self.files += 1;
            let size = catalog.size(id);
            self.file_size.add(size);
            let state = &mut self.states[catalog.state(id) as usize];
            state.0 += 1;
            state.1 += size;
            let names = names_of[id.0 as usize];
            if names > 1 {
                self.linked.0 += 1;
                self.linked.1 += u64::from(names - 1);
            }
            match catalog.doc(id) {
                Some(doc) if catalog.doc_hash(doc).is_some() => held.push((doc.0, size)),
                Some(_) => self.dangling += 1,
                None => {}
            }
        }
        held
    }

    /// Counts documents `held` by more than one inode, and the extra holders
    /// and bytes.
    fn count_duplicates(&mut self, mut held: Vec<(u32, u64)>) {
        // Stable, so each document's first holder stays first.
        held.sort_by_key(|&(doc, _)| doc);
        for group in held.chunk_by(|a, b| a.0 == b.0).filter(|g| g.len() > 1) {
            self.duplicates.0 += 1;
            self.duplicates.1 += group.len() as u64 - 1;
            self.duplicates.2 += group[1..].iter().map(|&(_, size)| size).sum::<u64>();
        }
    }
}

/// The lower-cased text after a name's last `.`; empty for none, and for a
/// name that is only an extension (`.bashrc`).
fn extension(name: &[u8]) -> Vec<u8> {
    match name.iter().rposition(|&b| b == b'.') {
        Some(at) if at > 0 => name[at + 1..].to_ascii_lowercase(),
        _ => Vec::new(),
    }
}

fn report(catalog: &Catalog, census: &mut Census, out: &mut String) {
    report_entries(catalog, census, out);
    report_sections(catalog, out);
    report_content(census, out);
    report_distributions(census, out);
    report_extensions(census, out);
}

/// Names, inodes and documents, by kind.
fn report_entries(catalog: &Catalog, census: &Census, out: &mut String) {
    let names = u64::from(catalog.name_count());
    let [
        dir_names,
        file_names,
        link_names,
        pipes,
        sockets,
        blocks,
        characters,
    ] = census.names_by_kind;
    let _ = writeln!(
        out,
        "\nentries   {names} names: {dir_names} directories, {file_names} files, \
         {link_names} symlinks"
    );
    let _ = writeln!(
        out,
        "inodes    {} ({} directories, {} traversed without cataloguing; {} files; {} symlinks)",
        catalog.inode_count(),
        catalog.dir_count(),
        census.traversed,
        census.files,
        census.symlinks
    );
    if census.ignored > 0 {
        let _ = writeln!(out, "ignored   {} names without inode rows", census.ignored);
    }
    if pipes + sockets + blocks + characters > 0 {
        let _ = writeln!(
            out,
            "specials  {pipes} FIFO names, {sockets} socket names, {blocks} block-device names, {characters} character-device names; {} visible inodes",
            census.specials
        );
    }
    let live = catalog.doc_count();
    let next = catalog.next_doc().0;
    let _ = writeln!(
        out,
        "documents {live} live; {} dead (ids assigned and no longer held, dropped per D36 B); \
         next id {next}",
        next - live
    );
    let _ = writeln!(out, "sniffer   version {}", catalog.sniffer_version());
}

/// Each section's bytes, per name, and its packed columns.
fn report_sections(catalog: &Catalog, out: &mut String) {
    let names = u64::from(catalog.name_count());
    let total: u64 = catalog.section_sizes().map(|(_, len)| len).sum();
    let per_name = |n: u64| match names {
        0 => 0.0,
        _ => n as f64 / names as f64,
    };
    let _ = writeln!(
        out,
        "\nsections  {} in all, {:.1} B per name (the {} B head of the file aside)",
        bytes(total),
        per_name(total),
        catalog.head_len()
    );
    for (section, len) in catalog.section_sizes() {
        let _ = write!(
            out,
            "  {:<10} {:>12} {:>9.1} B/name",
            format!("{section:?}"),
            bytes(len),
            per_name(len)
        );
        // A packed column's width, and its dictionary's size if it has one.
        let columns = catalog.column_widths().filter(|&(s, ..)| s == section);
        for (i, (_, width, dict)) in columns.enumerate() {
            let _ = write!(out, "{}{width}", if i == 0 { "  bits " } else { "+" });
            if dict > 0 {
                let _ = write!(out, " ({dict} values)");
            }
        }
        out.push('\n');
    }
}

/// File inodes by content state, hard links and duplicate documents.
fn report_content(census: &Census, out: &mut String) {
    let _ = writeln!(out, "\ncontent (file inodes)");
    for (label, state) in [
        ("hashed", ContentState::Hashed),
        ("binary", ContentState::Binary),
        ("unindexed", ContentState::Unindexed),
        ("fault", ContentState::Fault),
    ] {
        let (n, b) = census.states[state as usize];
        let _ = writeln!(out, "  {label:<10} {n:>10} {:>12}", bytes(b));
    }
    let _ = match census.linked {
        (0, _) => writeln!(out, "  hard links: no file has a second name in the index"),
        (files, extra) => writeln!(
            out,
            "  hard links: {files} files have {extra} names beyond their first"
        ),
    };
    let (docs, extra, extra_bytes) = census.duplicates;
    let _ = writeln!(
        out,
        "  duplicates: {docs} documents are held by {extra} more inodes, {}",
        bytes(extra_bytes)
    );
    if census.dangling > 0 {
        let _ = writeln!(
            out,
            "  corrupt: {} files name a document the index does not hold",
            census.dangling
        );
    }
}

/// Depth, name length and file size histograms.
fn report_distributions(census: &mut Census, out: &mut String) {
    let _ = writeln!(
        out,
        "\ndepth below the root: {}",
        census.depth.percentiles()
    );
    histogram(out, &census.depth, false);
    let _ = writeln!(
        out,
        "\nname length in bytes: {}",
        census.name_len.percentiles()
    );
    histogram(out, &census.name_len, false);
    let _ = writeln!(out, "\nfile size");
    histogram(out, &census.file_size, true);
}

/// The most common extensions.
fn report_extensions(census: &Census, out: &mut String) {
    let mut extensions: Vec<_> = census.extensions.iter().collect();
    extensions.sort_unstable_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(b.0)));
    let _ = writeln!(
        out,
        "\nextensions, by file names ({} distinct)",
        extensions.len()
    );
    for (ext, (n, b)) in extensions.iter().take(15) {
        let ext = match ext.is_empty() {
            true => "(none)".to_owned(),
            false => format!(".{}", ext.escape_ascii()),
        };
        let _ = writeln!(out, "  {ext:<12} {n:>10} {:>12}", bytes(*b));
    }
}

fn histogram(out: &mut String, histogram: &Histogram, sizes: bool) {
    for (bucket, &n) in histogram.counts.iter().enumerate() {
        if n == 0 {
            continue;
        }
        let (low, high) = Histogram::range(bucket);
        let label = match (sizes, low == high) {
            (true, true) => bytes(low),
            (true, false) => format!("{}–{}", bytes(low), bytes(high)),
            (false, true) => low.to_string(),
            (false, false) => format!("{low}–{high}"),
        };
        let _ = write!(out, "  {label:<22} {n:>10}");
        if sizes {
            let _ = write!(out, " {:>12}", bytes(histogram.sums[bucket]));
        }
        out.push('\n');
    }
}

/// The same census as human stats, against the daemon's selected query pin.
pub(crate) fn json_fields(o: &mut crate::json::Object<'_>, session: &crate::engine::QuerySession) {
    let catalog = session.catalog();
    let c = Census::of(catalog);
    let mut extensions = c.extensions.iter().collect::<Vec<_>>();
    extensions.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut raw_entries = 0u64;
    let mut unknown = 0u64;
    for dir in catalog.dir_ids() {
        match catalog.entry_count(dir) {
            Some(n) => raw_entries += u64::from(n),
            None => unknown += 1,
        }
    }
    o.object("census", |o| {
        o.int("names", catalog.name_count())
            .int("inodes", catalog.inode_count())
            .int("directories", catalog.dir_count())
            .int("files", c.files)
            .int("symlinks", c.symlinks)
            .int("traversed", c.traversed)
            .int("ignored", c.ignored)
            .int("specials", c.specials)
            .int("documents", catalog.doc_count())
            .int("next_document", catalog.next_doc().0)
            .int("raw_entries", raw_entries)
            .int("unknown_entry_counts", unknown)
            .integers("names_by_kind", c.names_by_kind)
            .integers("depth", c.depth.counts.iter().copied())
            .integers("name_length", c.name_len.counts.iter().copied())
            .integers("file_size", c.file_size.counts.iter().copied())
            .integers("file_size_bytes", c.file_size.sums.iter().copied())
            .int("linked_inodes", c.linked.0)
            .int("extra_links", c.linked.1)
            .int("duplicate_documents", c.duplicates.0)
            .int("duplicate_inodes", c.duplicates.1)
            .int("duplicate_bytes", c.duplicates.2)
            .int("dangling_documents", c.dangling)
            .objects(
                "extensions",
                extensions,
                |o, (extension, (names, bytes))| {
                    o.bytes("extension", extension)
                        .int("names", *names)
                        .int("bytes", *bytes);
                },
            )
            .object("content_states", |o| {
                for (key, (n, b)) in ["unindexed", "binary", "hashed", "fault"]
                    .into_iter()
                    .zip(c.states)
                {
                    o.object(key, |o| {
                        o.int("inodes", n).int("bytes", b);
                    });
                }
            });
    });
    let names = session.name_index();
    let (postings, scopes, delta) = names.byte_counts();
    let (postings_plans, scope_walks, candidates) = names.counters();
    o.object("d54", |o| {
        o.int("catalog_bytes", catalog.bytes_read())
            .int("planner_bytes", names.bytes() as u64)
            .int(
                "name_postings_bytes",
                catalog.resident_names().map_or(0, |n| n.bytes()) as u64,
            )
            .int("term_postings_bytes", postings as u64)
            .int("scope_counts_bytes", scopes as u64)
            .int("delta_name_bytes", delta as u64)
            .int("postings_plans", postings_plans)
            .int("scope_walk_plans", scope_walks)
            .int("estimated_candidates", candidates)
            .opt_int(
                "scope_build_us",
                names.scope_build_time().map(|d| d.as_micros() as i128),
            )
            .opt_int(
                "term_build_us",
                names.term_build_time().map(|d| d.as_micros() as i128),
            );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage() -> BudgetUsage {
        BudgetUsage {
            log_bytes: 10,
            records: 2,
            transactions: 1,
            base_inodes: 7,
            base_names: 8,
            dirty_inodes: 3,
            dirty_names: 4,
            dead_inodes: 5,
            dead_names: 6,
        }
    }

    #[test]
    fn budget_lines_render_the_default_limits_unchanged() {
        let mut out = String::new();
        budget(&mut out, &usage(), CompactionLimits::default());
        assert_eq!(
            out,
            "log 10 bytes / 67108864, 2 records / 500000, 1 transactions\n\
             dirty inodes 3/7, names 4/8 (1%); dead base inodes 5, names 6 (5%)\n"
        );
    }

    #[test]
    fn budget_lines_render_the_limits_they_are_given() {
        let limits = CompactionLimits {
            log_bytes: 4096,
            records: 9,
            dirty_percent: 11,
            dead_percent: 13,
        };
        let mut out = String::new();
        budget(&mut out, &usage(), limits);
        assert_eq!(
            out,
            "log 10 bytes / 4096, 2 records / 9, 1 transactions\n\
             dirty inodes 3/7, names 4/8 (11%); dead base inodes 5, names 6 (13%)\n"
        );
    }
}
