//! Immutable sorted runs, shared across views. Geometric carries copy changed
//! rows only; per-row sequences preserve newest wins across unequal-size
//! bursts.
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Row<K, V> {
    pub(crate) key: K,
    pub(crate) sequence: u64,
    pub(crate) value: V,
}

struct Run<K, V> {
    weight: usize,
    rows: Vec<Row<K, V>>,
}

pub(crate) struct Runs<K, V> {
    levels: Vec<Option<Arc<Run<K, V>>>>,
}
impl<K, V> Default for Runs<K, V> {
    fn default() -> Self {
        Self { levels: Vec::new() }
    }
}
impl<K, V> Clone for Runs<K, V> {
    fn clone(&self) -> Self {
        Self {
            levels: self.levels.clone(),
        }
    }
}
impl<K: Ord + Clone, V: Clone> Runs<K, V> {
    pub(crate) fn insert(&mut self, mut rows: Vec<Row<K, V>>) {
        if rows.is_empty() {
            return;
        }
        let mut weight = rows.len();
        // Stable sort: the last producer value wins a repeated key within a
        // transaction. Merging carries never resurrects its older value.
        rows.reverse();
        rows.sort_by(|a, b| a.key.cmp(&b.key));
        rows.dedup_by(|a, b| a.key == b.key);
        loop {
            let level = weight.ilog2() as usize;
            if self.levels.len() <= level {
                self.levels.resize_with(level + 1, || None);
            }
            let Some(old) = self.levels[level].take() else {
                self.levels[level] = Some(Arc::new(Run { weight, rows }));
                break;
            };
            weight += old.weight;
            let mut combined = Vec::with_capacity(rows.len() + old.rows.len());
            let (mut a, mut b) = (rows.iter().peekable(), old.rows.iter().peekable());
            while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
                match x.key.cmp(&y.key) {
                    std::cmp::Ordering::Less => {
                        if let Some(row) = a.next() {
                            combined.push(row.clone());
                        }
                    }
                    std::cmp::Ordering::Greater => {
                        if let Some(row) = b.next() {
                            combined.push(row.clone());
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        let a_wins = x.sequence >= y.sequence;
                        let winner = if a_wins { a.next() } else { b.next() };
                        if let Some(row) = winner {
                            combined.push(row.clone());
                        }
                        // Advance whichever side did not win.
                        if a_wins {
                            b.next();
                        } else {
                            a.next();
                        }
                    }
                }
            }
            combined.extend(a.cloned());
            combined.extend(b.cloned());
            rows = combined;
        }
    }
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.get_by(|k| k.cmp(key))
    }
    /// Looks a row up by a comparator against the key, rather than an owned
    /// `K` compared with `Ord`. Lets a caller probe with a borrowed or
    /// composite key (e.g. `(u32, &[u8])` against a stored `(u32, Vec<u8>)`)
    /// without allocating one just to call [`Runs::get`]. `cmp(k)` must agree
    /// with the ordering `K: Ord` would give for the key being searched for.
    pub(super) fn get_by(&self, cmp: impl Fn(&K) -> std::cmp::Ordering) -> Option<&V> {
        self.levels
            .iter()
            .flatten()
            .filter_map(|run| {
                if run.rows.first().is_none_or(|r| cmp(&r.key).is_gt())
                    || run.rows.last().is_none_or(|r| cmp(&r.key).is_lt())
                {
                    return None;
                }
                run.rows
                    .binary_search_by(|r| cmp(&r.key))
                    .ok()
                    .map(|i| &run.rows[i])
            })
            .max_by_key(|r| r.sequence)
            .map(|r| &r.value)
    }
    pub(super) fn latest_range(&self, start: K, end: K) -> Vec<&Row<K, V>> {
        let mut rows: Vec<_> = self.range(start, end).collect();
        rows.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| b.sequence.cmp(&a.sequence)));
        rows.dedup_by(|a, b| a.key == b.key);
        rows
    }
    /// As [`Runs::latest_range`], asking `stopped` before each row it reads,
    /// superseded ones included, and before sorting: `None` once it answers
    /// true.
    pub(super) fn latest_range_until(
        &self,
        start: K,
        end: K,
        stopped: &dyn Fn() -> bool,
    ) -> Option<Vec<&Row<K, V>>> {
        let mut rows = Vec::new();
        for run in self.levels.iter().flatten() {
            let first = run.rows.partition_point(|r| r.key < start);
            let last = run.rows.partition_point(|r| r.key < end);
            for row in &run.rows[first..last] {
                if stopped() {
                    return None;
                }
                if self.is_latest(row) {
                    rows.push(row);
                }
            }
        }
        if stopped() {
            return None;
        }
        rows.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| b.sequence.cmp(&a.sequence)));
        rows.dedup_by(|a, b| a.key == b.key);
        Some(rows)
    }
    pub(super) fn range(&self, start: K, end: K) -> impl Iterator<Item = &Row<K, V>> {
        self.levels
            .iter()
            .flatten()
            .flat_map(move |run| {
                let first = run.rows.partition_point(|r| r.key < start);
                let last = run.rows.partition_point(|r| r.key < end);
                run.rows[first..last].iter()
            })
            .filter(|row| self.is_latest(row))
    }
    /// No run holds a newer row for the key.
    fn is_latest(&self, row: &Row<K, V>) -> bool {
        self.levels.iter().flatten().all(|run| {
            run.rows
                .binary_search_by(|r| r.key.cmp(&row.key))
                .map_or(true, |i| run.rows[i].sequence <= row.sequence)
        })
    }
    pub(super) fn run_count(&self) -> usize {
        self.levels.iter().flatten().count()
    }
}
