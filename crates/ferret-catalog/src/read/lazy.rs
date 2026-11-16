//! [`LazyCatalog`]: an opened generation whose sections load on demand, each
//! checked as it arrives. It hands out only loaded values: a whole
//! [`Catalog`], or a projection of the sections one reader needs.

use std::os::unix::fs::FileExt;

use super::*;
use crate::lock;
use crate::overlay::Pending;

/// One generation, opened but not loaded: the manifest, the checkpoint's
/// head and the change log's framing are checked; each section is read and
/// checked when something first needs it (D38 B). Every value it hands out
/// is loaded, so nothing read from one can fail or find a section missing.
pub struct LazyCatalog {
    layout: Layout,
    file: File,
    sections: Box<[OnceLock<Arc<[u8]>>; SECTIONS.len()]>,
    /// Held while a section is read and checked, so that a second loader
    /// waits for it rather than reading it again.
    loading: Box<[Mutex<()>; SECTIONS.len()]>,
    /// Bytes read from the file so far, header and table included.
    read: AtomicU64,
    /// What the checks of loaded sections found, for later checks.
    facts: Facts,
    overlay: Option<Pending>,
    name_references: Arc<OnceLock<Vec<u32>>>,
    dormant_base: Arc<OnceLock<crate::dormant::State>>,
}

impl LazyCatalog {
    /// Opens the catalog in `dir`. Checks the manifest, the checkpoint header
    /// and the change log's framing; no section payload is loaded. `Ok(None)`
    /// when nothing has been committed there yet.
    pub fn open(dir: &Path) -> Result<Option<Self>, OpenError> {
        Ok(crate::log::Published::open(dir)?.map(crate::log::Published::into_lazy))
    }

    pub(crate) fn open_checkpoint(file: File, manifest: &Manifest) -> Result<Self, OpenError> {
        let len = file.metadata().map_err(OpenError::Io)?.len();
        let mut head = vec![0; (len as usize).min(TABLE_END)];
        file.read_exact_at(&mut head, 0).map_err(OpenError::Io)?;
        let layout = format::decode_table(&head, len).map_err(OpenError::Decode)?;
        manifest.check(&layout).map_err(OpenError::Decode)?;
        Ok(Self {
            layout,
            file,
            sections: Default::default(),
            loading: Default::default(),
            read: AtomicU64::new(head.len() as u64),
            facts: Facts::default(),
            overlay: None,
            name_references: Default::default(),
            dormant_base: Default::default(),
        })
    }

    pub(crate) fn with_log(mut self, manifest: Manifest, log: crate::log::Log) -> Self {
        if log.transaction_count() != 0 {
            self.overlay = Some(Pending::new(manifest, log));
        }
        self
    }

    pub(crate) fn manifest(&self) -> Manifest {
        Manifest::from_layout(&self.layout)
    }

    /// Live inodes and names in the checkpoint, before its log.
    pub(crate) fn checkpoint_counts(&self) -> (u32, u32) {
        (self.layout.inodes as u32, self.layout.names as u32)
    }

    /// This generation's identity; equals the loaded catalog's.
    pub fn generation(&self) -> Generation {
        self.overlay
            .as_ref()
            .map_or(self.layout.generation, Pending::generation)
    }

    /// Bytes read from the file so far: the head of the file, each loaded
    /// section and the log payloads read.
    pub fn bytes_read(&self) -> u64 {
        self.read.load(Ordering::Relaxed) + self.overlay.as_ref().map_or(0, Pending::bytes_read)
    }

    /// Loads and checks every section: what a reader of the whole generation
    /// (a writer, a one-shot query, the daemon) needs. A large file's
    /// sections are read and checked on a few threads first.
    pub fn load_all(&self) -> Result<Catalog, OpenError> {
        // Below this, starting threads costs more than the checks they share.
        const PREFETCH_BYTES: usize = 1 << 20;
        let bytes: usize = SECTIONS
            .iter()
            .map(|&section| {
                let (start, end) = self.layout.range(section);
                end - start
            })
            .sum();
        if bytes >= PREFETCH_BYTES {
            self.prefetch(&[]);
        }
        self.load(&SECTIONS)?;
        if let Some(o) = &self.overlay {
            o.validate_all(&|needs| self.base(needs))?;
        }
        Ok(self.view())
    }

    /// Loads every section, then converts the result to interned names
    /// ([`Catalog::into_resident`]). The build reads only the names; when it
    /// runs on several threads, the other sections load alongside it.
    /// `load_all` then checks everything in order, as before, and reports
    /// the first failure a serial load would.
    pub fn into_resident(self) -> Result<Catalog, OpenError> {
        let rows = self.layout.names as u32;
        let names = match crate::ResidentNames::threads(rows) {
            1 => None,
            _ => {
                let tasks = vec![true, false];
                let mut built = fan_out(tasks, 2, |names| match names {
                    true => self
                        .load_one(Section::Names)
                        .ok()
                        .map(|()| crate::ResidentNames::build(self.snapshot().name_reader(), rows)),
                    false => {
                        self.prefetch(&[Section::NameHeap, Section::Names]);
                        None
                    }
                });
                built.swap_remove(0)
            }
        };
        Ok(self.load_all()?.with_resident_names(names))
    }

    /// A view with `sections` and each section they need loaded, the rest
    /// empty. Only a projection type that reads no other section may hold
    /// one.
    pub(crate) fn project(&self, sections: &[Section]) -> Result<Catalog, OpenError> {
        self.load(sections)?;
        Ok(self.view())
    }

    /// Whether `section` and the overlay rows a view of it reads are loaded.
    #[cfg(test)]
    pub(crate) fn is_loaded(&self, section: Section) -> bool {
        self.sections[section as usize].get().is_some()
            && self.overlay.as_ref().is_none_or(|o| o.loaded(section))
    }

    /// Configured root paths for routing, without loading name tables or
    /// building the namespace graph. Checks the root/string checksums and
    /// path bounds and applies committed root changes. This does not prove
    /// inode liveness: a [`crate::Tree`]'s roots do.
    pub fn configured_paths(&self) -> Result<Vec<Vec<u8>>, OpenError> {
        self.load_one(Section::Strings)?;
        let (start, end) = self.layout.range(Section::Roots);
        let roots = match self.sections[Section::Roots as usize].get() {
            Some(roots) => roots.to_vec(),
            None => {
                let mut bytes = vec![0; end - start];
                self.file
                    .read_exact_at(&mut bytes, start as u64)
                    .map_err(OpenError::Io)?;
                self.read.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                bytes
            }
        };
        let corrupt = || OpenError::Decode(DecodeError::Corrupt("roots"));
        if crate::generation::checksum(&roots) != self.layout.checksums[Section::Roots as usize] {
            return Err(corrupt());
        }
        let strings = self.loaded(Section::Strings);
        let mut paths = std::collections::BTreeMap::new();
        let mut last = None;
        for row in roots.chunks_exact(PAIR_ROW) {
            let id = u32_at(row, 0);
            let offset = u32_at(row, 4) as usize;
            if id as usize >= self.layout.dirs || last.is_some_and(|last| id <= last) {
                return Err(corrupt());
            }
            let rest = strings.get(offset..).ok_or_else(corrupt)?;
            let end = rest
                .iter()
                .position(|&byte| byte == 0)
                .ok_or_else(corrupt)?;
            paths.insert(id, rest[..end].to_vec());
            last = Some(id);
        }
        if let Some(o) = &self.overlay {
            let rows = o.family(&|needs| self.base(needs), Family::Namespace)?;
            for record in rows.records(overlay::ROOT) {
                match record {
                    Record::RootPut { id, path } => {
                        paths.insert(*id, path.clone());
                    }
                    Record::RootDelete { id } => {
                        paths.remove(id);
                    }
                    _ => unreachable!("root projection contains only root records"),
                }
            }
        }
        Ok(paths.into_values().collect())
    }

    /// Loads `sections`, and each section they depend on, validating each as
    /// it arrives, with the overlay rows a view of them reads. A section
    /// already loaded is not read again. A failure leaves whatever loaded
    /// before it loaded.
    fn load(&self, sections: &[Section]) -> Result<(), OpenError> {
        for &section in sections {
            self.load_one(section)?;
            if let Some(o) = &self.overlay {
                o.step(&|needs| self.base(needs), section)?;
            }
        }
        Ok(())
    }

    /// The checkpoint with `needs` loaded, for an overlay check.
    fn base(&self, needs: &[Section]) -> Result<Catalog, OpenError> {
        for &section in needs {
            self.load_one(section)?;
        }
        Ok(self.snapshot())
    }

    /// The loaded checkpoint sections, the rest empty, without the log.
    fn snapshot(&self) -> Catalog {
        let loaded = |section: Section| self.sections[section as usize].get().is_some();
        Catalog {
            layout: self.layout.clone(),
            source: Arc::new(Source::Sections {
                sections: Box::new(std::array::from_fn(|i| {
                    self.sections[i].get().cloned().unwrap_or_default()
                })),
                loaded: SECTIONS
                    .iter()
                    .filter(|&&section| loaded(section))
                    .fold(0, |mask, &section| mask | 1 << section as usize),
                names: None,
                read: self.read.load(Ordering::Relaxed),
            }),
            overlay: None,
            // A cache is shared only once the section it derives from is
            // loaded, so no view can fill it from an empty one.
            name_references: match loaded(Section::Names) {
                true => self.name_references.clone(),
                false => Default::default(),
            },
            dormant_base: match loaded(Section::Dormant) {
                true => self.dormant_base.clone(),
                false => Default::default(),
            },
        }
    }

    /// What has loaded, checkpoint and log, as one view.
    fn view(&self) -> Catalog {
        let base = self.snapshot();
        match &self.overlay {
            None => base,
            Some(o) => Catalog::over(Arc::new(o.snapshot(base))),
        }
    }

    /// Reads and checks the sections but `skip` on a few threads, ignoring
    /// failures: [`Self::load_all`] then finds them loaded, and loads any
    /// that failed again in order, so it reports what a serial load would.
    /// Each section with nothing to wait for heads a chain, and every other
    /// section follows its largest need in that need's chain, at any depth,
    /// so it starts as soon as the need is checked rather than when every
    /// chain is. Longest chains go first.
    fn prefetch(&self, skip: &[Section]) {
        const WORKERS: usize = 4;
        let size = |section: Section| {
            let (start, end) = self.layout.range(section);
            end - start
        };
        let mut chains: Vec<Vec<Section>> = Vec::new();
        let mut chain_of = [None; SECTIONS.len()];
        let mut pending: Vec<_> = SECTIONS.into_iter().filter(|s| !skip.contains(s)).collect();
        // Needs are acyclic, so each pass places at least one section.
        while !pending.is_empty() {
            let before = pending.len();
            pending.retain(|&section| {
                let needs = section.needs().iter().filter(|n| !skip.contains(n));
                if needs.clone().any(|&n| chain_of[n as usize].is_none()) {
                    return true;
                }
                let lead = needs.max_by_key(|&&n| size(n));
                let index = match lead.and_then(|&n| chain_of[n as usize]) {
                    Some(index) => index,
                    None => {
                        chains.push(Vec::new());
                        chains.len() - 1
                    }
                };
                chains[index].push(section);
                chain_of[section as usize] = Some(index);
                false
            });
            if pending.len() == before {
                break;
            }
        }
        chains
            .sort_by_key(|chain| std::cmp::Reverse(chain.iter().map(|&s| size(s)).sum::<usize>()));
        fan_out(chains, WORKERS, |chain| {
            for section in chain {
                let _ = self.load_one(section);
            }
        });
    }

    fn load_one(&self, section: Section) -> Result<(), OpenError> {
        let slot = &self.sections[section as usize];
        if slot.get().is_some() {
            return Ok(());
        }
        for &need in section.needs() {
            self.load_one(need)?;
        }
        // Needs are loaded before this is taken, so no thread holds two.
        let _loading = lock(&self.loading[section as usize]);
        if slot.get().is_some() {
            return Ok(());
        }
        let (start, end) = self.layout.range(section);
        // Collected from a sized iterator, the slice is allocated once, in
        // place: converting a boxed slice would copy every section again.
        let mut bytes: Arc<[u8]> = std::iter::repeat_n(0, end - start).collect();
        let Some(buffer) = Arc::get_mut(&mut bytes) else {
            unreachable!("a new slice has no other owner");
        };
        self.file
            .read_exact_at(buffer, start as u64)
            .map_err(OpenError::Io)?;
        self.read.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        format::check(section, &self.layout, &self.facts, |s| {
            if s == section {
                &bytes[..]
            } else {
                self.loaded(s)
            }
        })
        .map_err(OpenError::Decode)?;
        let Ok(()) = slot.set(bytes) else {
            unreachable!("set only under its load lock");
        };
        Ok(())
    }

    /// A loaded section's bytes: a need of the one being checked, loaded
    /// first.
    fn loaded(&self, section: Section) -> &[u8] {
        self.sections[section as usize]
            .get()
            .map_or(&[][..], |bytes| bytes)
    }
}

/// The loader a writer's view uses: its checkpoint is already whole.
pub(crate) fn whole(base: &Catalog) -> impl Fn(&[Section]) -> Result<Catalog, OpenError> + '_ {
    |_| Ok(base.clone())
}
