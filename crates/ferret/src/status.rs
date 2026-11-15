//! Common local/daemon JSON fields. Catalog protection and opacity describe
//! checked state; watch coverage and pending age describe separate freshness.
use crate::cli::{Context, Exit};
use crate::engine::{Engine, QuerySession};
use crate::json::Object;

pub(crate) fn resources(o: &mut Object<'_>) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let value = |key: &str| {
        status
            .lines()
            .find_map(|s| s.strip_prefix(key))
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<u64>().ok())
    };
    let input = ferret_catalog::InputLimits::default();
    let log = ferret_catalog::CompactionLimits::default();
    o.opt_int("current_rss_kb", value("VmRSS:"))
        .opt_int("peak_rss_kb", value("VmHWM:"))
        .object("writer_input_budget", |o| {
            o.int("records", input.records as u64)
                .int("owned_bytes", input.owned_bytes as u64);
        })
        .object("writer_log_budget", |o| {
            o.int("bytes", log.log_bytes)
                .int("records", log.records)
                .int("dirty_percent", log.dirty_percent)
                .int("dead_percent", log.dead_percent);
        });
}

/// Durable retained/opaque coverage, independent of the last refresh report.
pub(crate) fn protection(catalog: &ferret_catalog::Catalog) -> (usize, usize) {
    let protected = catalog
        .dir_ids()
        .filter(|&id| catalog.retained_at(id).is_some())
        .count();
    let opaque = catalog
        .dir_ids()
        .filter(|&id| catalog.entry_count(id).is_none() && catalog.retained_at(id).is_none())
        .count();
    (protected, opaque)
}

/// Live coverage counts shared with read-only health diagnostics.
pub(crate) fn coverage(
    view: Option<&ferret_index::View>,
    live: &ferret_index::DocSet,
) -> (u64, u64, u64) {
    let uncovered = view.map_or(u64::from(live.len()), |v| {
        u64::from(v.uncovered_set(live).len())
    });
    let unreadable = view.map_or(0, |v| {
        v.manifest()
            .unreadable
            .iter()
            .filter(|&&d| live.contains(d))
            .count() as u64
    });
    (u64::from(live.len()) - uncovered, uncovered, unreadable)
}

pub(crate) fn catalog_fields(o: &mut Object<'_>, session: &QuerySession) {
    index_fields(o, Some(session));
    let catalog = session.catalog();
    let (protected, opaque) = protection(catalog);
    // Status reads protection from the published catalog, as polling does,
    // never from the last report, which covers only the scopes it observed.
    o.int("protected_scopes", protected as u64)
        .bool("fault_retained", protected != 0)
        .int("opaque_directories", opaque as u64)
        .int("catalog_bytes", catalog.bytes_read())
        .int(
            "index_resident_bytes",
            session.content().map_or(0, |v| v.resident_bytes()) as u64,
        )
        .int("planner_bytes", session.name_index().bytes() as u64)
        .int(
            "name_postings_bytes",
            catalog.resident_names().map_or(0, |n| n.bytes()) as u64,
        );
}

/// Local status, used when no daemon is running. The printed sizes are the
/// resident catalog (`catalog_bytes` counts every family load), the name
/// planner (including its overlay delta), interned name postings, and the
/// opened content segments. A smaller open changes those numbers, so this
/// stays the full engine open.
pub(crate) fn local(context: &Context, census: bool) -> Exit {
    let engine = match Engine::open_with_content(&context.index, false) {
        Ok(engine) => engine,
        Err(error) => {
            crate::cli::error(&error.to_string());
            return Exit::Error;
        }
    };
    // A daemon builds its scope counts when it opens; report what it holds.
    if let Some(engine) = &engine {
        let session = engine.pin();
        let Ok(()) = session.name_index().warm(session.catalog()) else {
            unreachable!("one pinned view");
        };
    }
    if census && engine.is_none() {
        crate::cli::error(&format!(
            "no index in {}: run `ferret index DIR` first",
            context.index.display()
        ));
        return Exit::Error;
    }
    let mut out = Vec::new();
    let mut o = Object::new(&mut out);
    o.bool("host_running", false)
        .str("current_operation", "idle")
        .bool("merge_running", false)
        .null("last_successful_refresh")
        .null("last_complete_backstop")
        .int("watch_installed", 0)
        .int("watch_needed", 0)
        .int("watch_failed", 0)
        .null("watch_uncovered")
        .int("pending_scopes", 0)
        .int("pending_bytes", 0)
        .byte_strings("polling_roots", [])
        .null("oldest_pending_ms")
        .null("backstop_reason")
        .bool("writer_busy", false)
        .int("writer_commands", 0)
        .int("refreshes", 0)
        .null("last_refresh_reason")
        .null("refresh_error")
        .null("writer_input_usage")
        .null("controller");
    resources(&mut o);
    if let Some(engine) = &engine {
        let session = engine.pin();
        crate::find_json::generation(&mut o, Some(session.generation()));
        catalog_fields(&mut o, &session);
        o.integers("pinned_internal_epochs", engine.pinned_epochs());
        if census {
            crate::stats::json_fields(&mut o, &session);
        }
    } else {
        index_fields(&mut o, None);
        o.null("generation")
            .int("protected_scopes", 0)
            .int("opaque_directories", 0)
            .int("catalog_bytes", 0)
            .int("index_resident_bytes", 0)
            .int("planner_bytes", 0)
            .int("name_postings_bytes", 0)
            .bool("fault_retained", false)
            .integers("pinned_internal_epochs", []);
    }
    o.end();
    out.push(b'\n');
    crate::cli::print("status", &out)
}

fn index_fields(o: &mut Object<'_>, session: Option<&QuerySession>) {
    let live = session.map(QuerySession::live);
    let view = session.and_then(QuerySession::content);
    let empty = ferret_index::DocSet::empty(0);
    let (covered, uncovered, unreadable) = coverage(view, live.unwrap_or(&empty));
    o.object("index", |o| {
        o.int("covered", covered)
            .int("uncovered", uncovered)
            .int("unreadable", unreadable)
            .int("segments", view.map_or(0, |v| v.segments().len() as u64))
            .int(
                "bytes",
                view.map_or(0, |v| {
                    v.manifest().segments.iter().map(|s| s.bytes).sum::<u64>()
                }),
            )
            .int(
                "degraded_pair_files",
                view.map_or(0, |v| v.degraded_pairs() as u64),
            )
            .opt_int("last_follow", view.and_then(|v| v.manifest().last_follow))
            .opt_int("last_merge", view.and_then(|v| v.manifest().last_merge));
    });
}
