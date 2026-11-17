//! Merge planning, temporary output streaming and ordered publication. Explicit
//! builds use bounded disjoint waves; admitted daemon merges remain single-run.

use super::files::retire;
use super::paced::PacedInput;
use super::*;
use crate::regular;

impl IndexWriter {
    /// Plans a bounded wave of disjoint original runs. Selection on remaining
    /// inputs stops at the first gap: no merge may concatenate across a hole.
    /// Output sizes are unknown until streaming; the next wave rechecks policy
    /// against the actual published sizes rather than predicting their levels.
    pub fn prepare_merges(
        &self,
        catalog: &CatalogView,
        budget: &Budget,
    ) -> Result<Vec<MergePlan>, Error> {
        // Each merge has a term and trigram thread. Four pairs cap simultaneous
        // dictionaries, posting buffers and input page windows on large hosts.
        let limit = (available_threads() / 2).clamp(1, 4);
        let Some(first) = self.prepare_merge(catalog, budget, false)? else {
            return Ok(Vec::new());
        };
        let mut remaining: Vec<_> = self
            .current
            .manifest
            .segments
            .iter()
            .copied()
            .enumerate()
            .collect();
        let mut plans = Vec::new();
        let mut run = first.run;
        loop {
            let original = remaining[run.start].0..remaining[run.end - 1].0 + 1;
            if original.len() != run.len() {
                break;
            }
            let read: u64 = remaining[run.clone()]
                .iter()
                .map(|(_, s)| s.total_bytes())
                .sum();
            if read > budget.bytes {
                break;
            }
            plans.push(MergePlan {
                view: self.current.clone(),
                run: original,
            });
            remaining.drain(run);
            if plans.len() == limit {
                break;
            }
            let entries: Vec<_> = remaining.iter().map(|(_, entry)| *entry).collect();
            let Some(next) = merge::choose(&entries, &|s| {
                alive(s, catalog.live, &self.current.manifest.unreadable)
            }) else {
                break;
            };
            run = next;
        }
        Ok(plans)
    }

    /// Streams a prepared wave to temporary files, joins every worker, then
    /// installs and publishes each result in plan order. The host must revoke
    /// every plan's ranges before pinning `catalog`, and retain content
    /// ownership throughout this call. No cleanup can race a worker's
    /// temporary output.
    pub fn merge_selected_batch(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        plans: Vec<MergePlan>,
    ) -> Result<usize, Error> {
        if plans.len() > 4
            || !self.compatible(catalog)
            || plans.iter().any(|p| !Arc::ptr_eq(&self.current, &p.view))
        {
            return Err(Error::StaleMerge);
        }
        // Reject overlapping plans even if a caller combines separate waves.
        for (i, plan) in plans.iter().enumerate() {
            if plans[..i]
                .iter()
                .any(|p| p.run.start < plan.run.end && plan.run.start < p.run.end)
            {
                return Err(Error::StaleMerge);
            }
        }
        self.guard(|writer| writer.merge_batch(catalog, budget, plans))
    }

    fn merge_batch(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        plans: Vec<MergePlan>,
    ) -> Result<usize, Error> {
        let mut jobs = Vec::new();
        for (i, plan) in plans.into_iter().enumerate() {
            let Some(mut run) = self.plan_run(catalog, budget, plan.run.clone()) else {
                return Err(Error::StaleMerge);
            };
            run.manifest.next_number += i as u64;
            jobs.push((plan, run));
        }
        let outputs = std::thread::scope(|scope| {
            let writer = &*self;
            let mut handles = Vec::new();
            for (plan, mut run) in jobs {
                #[cfg(test)]
                let inherit = seams();
                handles.push(scope.spawn(move || {
                    #[cfg(test)]
                    inherit();
                    let output = if run.docs == 0 {
                        Ok(None)
                    } else {
                        writer
                            .write_run(&mut run, catalog, budget, plan.run.clone())
                            .map(Some)
                    };
                    (plan, run, output)
                }));
            }
            // Collect before inspecting errors: even a failed first job must
            // join its siblings before guard removes their unnamed files.
            handles
                .into_iter()
                .map(|handle| match handle.join() {
                    Ok(output) => output,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect::<Vec<_>>()
        });
        let outputs = outputs
            .into_iter()
            .map(|(plan, run, output)| output.map(|output| (plan, run, output)))
            .collect::<Result<Vec<_>, _>>()?;
        let count = outputs.len();
        for (plan, run, output) in outputs {
            if (budget.stopped)() {
                return Err(Error::Cancelled);
            }
            let first = plan.entries()[0].number;
            let start = self
                .current
                .manifest
                .segments
                .iter()
                .position(|entry| entry.number == first)
                .ok_or(Error::StaleMerge)?;
            let mut manifest = self.current.manifest.clone();
            manifest.last_merge = run.manifest.last_merge;
            manifest
                .unreadable
                .retain(|&doc| catalog.live.contains(doc));
            if let Some(ref pair) = output {
                manifest.next_number = manifest.next_number.max(pair.0.number + 1);
            }
            let installed = output
                .map(|pair| Self::install_pair(&self.dir, pair, budget.stopped))
                .transpose()?;
            self.replace_run(manifest, start..start + plan.run.len(), installed)?;
        }
        Ok(count)
    }

    /// Merges the segments at `run` into one, if their bytes fit the budget.
    pub(super) fn merge_run(
        &mut self,
        catalog: &CatalogView,
        budget: &Budget,
        run: std::ops::Range<usize>,
    ) -> Result<Option<Merged>, Error> {
        // Remember identities without replacing the published content view:
        // cancellation preserves its manifest, descriptors and pin identity.
        self.current.pending_merge.get_or_init(|| {
            self.current.manifest.segments[run.clone()]
                .iter()
                .map(|s| s.number)
                .collect()
        });
        if (budget.stopped)() {
            return Err(Error::Cancelled);
        }
        let Some(mut plan) = self.plan_run(catalog, budget, run.clone()) else {
            return Ok(None);
        };
        if plan.docs == 0 {
            // Nothing survives: drop the inputs without writing. Their
            // range stays below the frontier, so it is not re-covered.
            let retired = self.replace_run(plan.manifest, run, None)?;
            return Ok(Some(Merged {
                inputs: retired.len(),
                read: plan.read,
                written: 0,
                purged: plan.purged,
                segment: None,
            }));
        }
        let written = self.write_run(&mut plan, catalog, budget, run.clone())?;
        let written = Self::install_pair(&self.dir, written, budget.stopped)?;
        let entry = written.0;
        if (budget.stopped)() {
            return Err(Error::Cancelled);
        }
        let retired = self.replace_run(plan.manifest, run, Some(written))?;
        Ok(Some(Merged {
            inputs: retired.len(),
            read: plan.read,
            written: entry.total_bytes(),
            purged: plan.purged,
            segment: Some(entry),
        }))
    }

    /// What merging the segments at `run` reads and keeps, or `None` when
    /// their bytes exceed the budget.
    fn plan_run(
        &self,
        catalog: &CatalogView,
        budget: &Budget,
        run: std::ops::Range<usize>,
    ) -> Option<RunPlan> {
        let mut manifest = self.current.manifest.clone();
        manifest.last_merge = Some(timestamp());
        manifest
            .unreadable
            .retain(|&doc| catalog.live.contains(doc));
        let entries = &self.current.manifest.segments[run.clone()];
        let read: u64 = entries.iter().map(SegmentEntry::total_bytes).sum();
        if read > budget.bytes {
            return None;
        }
        let (first, last) = (entries.first()?.first, entries.last()?.last);
        let docs: u32 = entries
            .iter()
            .map(|s| alive(s, catalog.live, &manifest.unreadable))
            .sum();
        let purged = entries.iter().map(|s| u64::from(s.docs)).sum::<u64>() - u64::from(docs);
        Some(RunPlan {
            manifest,
            read,
            first,
            last,
            docs,
            purged,
        })
    }

    /// Writes the merged segment pair for `run` under the plan's next
    /// number, returning it with the records it added and removed.
    fn write_run(
        &self,
        plan: &mut RunPlan,
        catalog: &CatalogView,
        budget: &Budget,
        run: std::ops::Range<usize>,
    ) -> Result<WrittenPair, Error> {
        let merge_pace = |bytes| {
            if (budget.stopped)() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, Error::Cancelled));
            }
            (budget.pace)(bytes)
        };
        let inputs = self.current.segments[run.clone()]
            .iter()
            .map(|segment| PacedInput::open(segment.source(), &merge_pace))
            .collect::<Result<Vec<_>, _>>()?;
        let trigram_inputs = self.current.trigrams[run.clone()]
            .iter()
            .map(|segment| PacedInput::open(segment.source(), &merge_pace))
            .collect::<Result<Vec<_>, _>>()?;
        // A merge carries filters, never builds them: it writes a pair file
        // only when the writer's pair filters are on and an input has one.
        let carried = &self.current.pairs[run];
        let carry = self.pair_filters && carried.iter().any(Option::is_some);
        let pair_inputs = carried
            .iter()
            .filter(|_| carry)
            .map(|pair| {
                pair.as_ref()
                    .map(|pair| PairFile::open(PacedInput::new(pair.source(), &merge_pace)?))
                    .transpose()
                    .map(Option::flatten)
            })
            .collect::<Result<Vec<_>, ReadError>>()?;
        let number = plan.manifest.next_number;
        plan.manifest.next_number += 1;
        let (first, last) = (plan.first, plan.last);
        let dir = &self.dir;
        // Each output spills its postings to its own scratch file.
        let fill = |inputs: &[Segment<PacedInput<'_>>], file: &File, tri: bool| {
            let extension = if tri { "tri-postings" } else { "postings" };
            let scratch = dir.join(format!("tmp-{number}.{extension}"));
            let postings = regular::replace(&scratch)?;
            let writer = if tri {
                Writer::keyed_spilling(first, last, TRIGRAM_VERSION, file.try_clone()?, postings)?
            } else {
                Writer::spilling(first, last, file.try_clone()?, postings)?
            };
            let result = merge::stream(inputs, catalog.live, writer, &merge_pace, budget.stopped);
            let _ = fs::remove_file(&scratch);
            result
        };
        let written = Self::prepare_pair(
            &self.dir,
            number,
            plan.docs,
            first,
            last,
            budget.stopped,
            (
                |file| fill(&inputs, file, false),
                move |file| fill(&trigram_inputs, file, true),
                carry.then_some(|file: &File| {
                    Ok(crate::pair::storage::write(
                        file,
                        (first, last),
                        |doc| {
                            if !catalog.live.contains(doc) {
                                return Ok(None);
                            }
                            match pair_inputs.iter().flatten().find(|p| {
                                let (a, b) = p.range();
                                (a..=b).contains(&doc)
                            }) {
                                Some(pair) => pair.filter(doc),
                                None => Ok(None),
                            }
                        },
                        &merge_pace,
                    )?)
                }),
            ),
        )?;
        Ok(written)
    }

    /// Publishes `manifest` with the segments at `run` replaced by `merged`,
    /// or dropped when there is none, then retires the replaced files.
    /// Returns their entries.
    pub(super) fn replace_run(
        &mut self,
        mut manifest: Manifest,
        run: std::ops::Range<usize>,
        merged: Option<WrittenPair>,
    ) -> Result<Vec<SegmentEntry>, Error> {
        let (entry, segment, trigram, pair) = match merged {
            Some((entry, segment, trigram, pair)) => {
                (Some(entry), Some(segment), Some(trigram), Some(pair))
            }
            None => (None, None, None, None),
        };
        let retired: Vec<_> = manifest.segments.splice(run.clone(), entry).collect();
        let mut segments = self.current.segments.clone();
        segments.splice(run.clone(), segment);
        let mut trigrams = self.current.trigrams.clone();
        trigrams.splice(run.clone(), trigram);
        let mut pairs = self.current.pairs.clone();
        pairs.splice(run, pair);
        self.publish(manifest, segments, trigrams, pairs)?;
        retire(&self.dir, &retired);
        hit(Point::Retired)?;
        Ok(retired)
    }
}

/// What merging a run of segments reads and keeps, decided before any
/// input is opened.
struct RunPlan {
    /// The manifest to publish, with dead unreadable documents dropped.
    manifest: Manifest,
    /// Input segment bytes.
    read: u64,
    first: u32,
    last: u32,
    /// Live documents that survive the merge.
    docs: u32,
    purged: u64,
}
