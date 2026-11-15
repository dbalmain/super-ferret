//! Checks run after a family loads: auxiliary rows and inode kinds against
//! the base, every new inode's fields, and documents' reference counts and
//! hashes, either across the whole overlay or only a checked parent's delta.

use super::*;

/// An inode's kind: its lifetime row in `ns`, else the checkpoint's.
fn kind(base: &Catalog, ns: &Projection, id: u32) -> Kind {
    match life_kind(ns, id) {
        Some(kind) => kind,
        None => base.kind(InoId(id)),
    }
}

impl Pending {
    /// What has loaded so far, over `base`, as a view: the overlay a check
    /// reads and the catalog it answers through.
    fn view(&self, base: Catalog) -> (Arc<Overlay>, Catalog) {
        let overlay = Arc::new(self.snapshot(base));
        (overlay.clone(), Catalog::over(overlay))
    }
    pub(crate) fn check_aux(&self, base_loader: &Loader) -> Result<(), OpenError> {
        let ns = self.family(base_loader, Family::Namespace)?;
        let base = &base_loader(&[Section::Links])?;
        if self.aux_checked.get().is_none() {
            let aux = self.family(base_loader, Family::Aux)?;
            let rows = self.unproven(|| {
                ns.records(LIFE)
                    .chain(aux.records(LINK))
                    .chain(aux.records(WORKTREE))
            });
            rows.into_iter()
                .try_for_each(|r| self.check_aux_record(base, ns, r))?;
            let _ = self.aux_checked.set(());
        }
        if self.kinds_checked.get().is_none()
            && let Some(fields) = self.families[Family::Inodes as usize].get()
        {
            let rows = self.unproven(|| fields.records(INODE));
            rows.into_iter()
                .try_for_each(|r| self.check_inode_kind(base, ns, r))?;
            let _ = self.kinds_checked.set(());
        }
        Ok(())
    }
    /// The rows still to validate. A checked predecessor proves the inherited
    /// rows, so only current changes; disk replay has no predecessor proof,
    /// so every row `all` yields.
    fn unproven<'a, I: Iterator<Item = &'a Record>>(
        &'a self,
        all: impl FnOnce() -> I,
    ) -> Vec<&'a Record> {
        if self.parent.is_some() {
            self.delta.iter().map(Arc::as_ref).collect()
        } else {
            all().collect()
        }
    }
    fn check_aux_record(
        &self,
        base: &Catalog,
        ns: &Projection,
        r: &Record,
    ) -> Result<(), OpenError> {
        let kind = |id: u32| kind(base, ns, id);
        match r {
            Record::LifePut { id, kind, .. }
                if *id < base.base_inode_count() && base.kind(InoId(*id)) != *kind =>
            {
                Err(bad("base inode lifetime type changed"))
            }
            Record::LinkPut { id, .. }
                if self.live_inode(ns, base, *id) && kind(*id) != Kind::Symlink =>
            {
                Err(bad("link target on non-symlink"))
            }
            Record::WorkTreePut { id, .. }
                if self.live_inode(ns, base, *id)
                    && !life_kind(ns, *id)
                        .map_or(*id < base.base_dir_count(), |kind| kind == Kind::Dir) =>
            {
                Err(bad("work tree on non-directory inode"))
            }
            _ => Ok(()),
        }
    }
    fn check_inode_kind(
        &self,
        base: &Catalog,
        ns: &Projection,
        r: &Record,
    ) -> Result<(), OpenError> {
        if let Record::InodePut { id, kind, .. } = r
            && self.live_inode(ns, base, *id)
            && *kind != self::kind(base, ns, *id)
        {
            return Err(bad("inode/life kind mismatch"));
        }
        Ok(())
    }
    pub(crate) fn check_fields(&self, base: &Loader) -> Result<(), OpenError> {
        if self.fields_checked.get().is_some() {
            return Ok(());
        }
        let rows = self.family(base, Family::Inodes)?;
        let first_new = base(&[])?.base_inode_count();
        for r in self.family(base, Family::Namespace)?.records(LIFE) {
            if let Record::LifePut { id, .. } = r
                && *id >= first_new
                && rows.get(INODE, *id).is_none()
            {
                return Err(bad("new inode has no fields"));
            }
        }
        if self.families[Family::Aux as usize].get().is_some() {
            self.check_aux(base)?;
        }
        let _ = self.fields_checked.set(());
        Ok(())
    }
    pub(crate) fn check_documents(&self, base: &Loader) -> Result<(), OpenError> {
        if self.docs_checked.get().is_some()
            || self.families[Family::Inodes as usize].get().is_none()
            || self.families[Family::Docs as usize].get().is_none()
        {
            return Ok(());
        }
        if let Some(parent) = &self.parent
            && self.families[Family::Aux as usize].get().is_some()
        {
            let (o, view) = self.view(base(&[])?);
            self.validate_delta(&o, &view, parent)?;
            let _ = self.docs_checked.set(());
            return Ok(());
        }
        let (o, view) = self.view(base(&[Section::DocRefs])?);
        let doc_delta = Self::base_reference_deltas(&o, &view)?;
        let mut affected: BTreeSet<_> = doc_delta.keys().copied().collect();
        Self::check_doc_records(&o, &mut affected)?;
        for id in affected {
            let actual = i64::from(o.base.doc_references(crate::DocId(id)).unwrap_or(0))
                + doc_delta.get(&id).copied().unwrap_or(0);
            let declared = i64::from(view.doc_references(crate::DocId(id)).unwrap_or(0));
            if actual != declared {
                return Err(bad("document reference count"));
            }
        }
        let _ = self.docs_checked.set(());
        Ok(())
    }
    /// The reference each changed inode moved from its base document to its
    /// document in `view`, per document; rejects an inode naming an absent
    /// document.
    fn base_reference_deltas(o: &Overlay, view: &Catalog) -> Result<BTreeMap<u32, i64>, OpenError> {
        let mut doc_delta = BTreeMap::<u32, i64>::new();
        let mut changed = BTreeSet::new();
        for r in o.projection(Family::Inodes).records(INODE) {
            if let Record::InodePut { id, .. } = r {
                changed.insert(*id);
            }
        }
        for r in o.projection(Family::Namespace).records(LIFE) {
            if let Record::InodeDelete { id } = r {
                changed.insert(*id);
            }
        }
        for id in changed {
            if id < o.base.base_inode_count()
                && let Some(doc) = o.base.doc(InoId(id))
            {
                *doc_delta.entry(doc.0).or_default() -= 1;
            }
            if o.live_inode(id)
                && let Some(doc) = view.doc(InoId(id))
            {
                if view.doc_hash(doc).is_none() {
                    return Err(bad("inode names absent document"));
                }
                *doc_delta.entry(doc.0).or_default() += 1;
            }
        }
        Ok(doc_delta)
    }
    /// Checks the document records against the base: no hash changes, no
    /// retired id reused, and the live document count. Adds each document a
    /// record names to `affected`.
    fn check_doc_records(o: &Overlay, affected: &mut BTreeSet<u32>) -> Result<(), OpenError> {
        let mut live_docs = i64::from(o.base.doc_count());
        for r in o.projection(Family::Docs).records(DOC) {
            match r {
                Record::DocPut { id, hash, .. } => {
                    if let Some(old) = o.base.doc_hash(crate::DocId(*id)) {
                        if old != *hash {
                            return Err(bad("document hash changed"));
                        }
                    } else {
                        live_docs += 1;
                    }
                    affected.insert(*id);
                }
                Record::DocDelete { id }
                | Record::DocDormant { id, .. }
                | Record::DocForget { id } => {
                    if o.base.doc_hash(crate::DocId(*id)).is_some() {
                        live_docs -= 1;
                    }
                    affected.insert(*id);
                }
                _ => {}
            }
        }
        if live_docs != i64::from(o.manifest.counts[3]) {
            return Err(bad("live document count"));
        }
        Ok(())
    }
    /// Checks what no single family's load could: name and document
    /// references across the whole overlay, or a checked parent's delta.
    /// Every family is loaded.
    pub(crate) fn validate_all(&self, base: &Loader) -> Result<(), OpenError> {
        if self.checked.get().is_some() {
            return Ok(());
        }
        self.check_fields(base)?;
        // Dormant hash uniqueness and the cap were checked per transaction
        // as the Docs family loaded (`dormant::State::advance`).
        let (o, view) = self.view(base(&[])?);
        if let Some(parent) = &self.parent {
            self.validate_delta(&o, &view, parent)?;
            let _ = self.docs_checked.set(());
            let _ = self.checked.set(());
            return Ok(());
        }
        let ns = o.namespace();
        let needs_refs = ns.references.values().any(|&d| d != 0)
            || o.projection(Family::Namespace)
                .records(LIFE)
                .next()
                .is_some();
        let refs = if needs_refs {
            o.base.name_references()
        } else {
            &[]
        };
        for r in o.projection(Family::Namespace).records(LIFE) {
            let (id, expected) = match r {
                Record::LifePut { id, names, .. } => (*id, i64::from(*names)),
                Record::InodeDelete { id } => (*id, 0),
                _ => continue,
            };
            let actual = i64::from(refs.get(id as usize).copied().unwrap_or(0))
                + ns.references.get(&id).copied().unwrap_or(0);
            if actual != expected {
                return Err(bad("inode name reference count"));
            }
        }
        for (&id, &delta) in &ns.references {
            let actual = i64::from(refs.get(id as usize).copied().unwrap_or(0)) + delta;
            if actual < 0
                || (!o.live_inode(id) && actual != 0)
                || (o.live_inode(id) && !view.is_directory(InoId(id)) && actual == 0)
            {
                return Err(bad("dangling name/inode reference"));
            }
        }
        self.check_documents(base)?;
        for r in o.projection(Family::Aux).records(LINK) {
            if let Record::LinkPut { id, .. } = r
                && o.live_inode(*id)
                && view.kind(InoId(*id)) != Kind::Symlink
            {
                return Err(bad("link target on non-symlink"));
            }
        }
        for r in o.projection(Family::Aux).records(WORKTREE) {
            if let Record::WorkTreePut { id, .. } = r
                && o.live_inode(*id)
                && !view.is_directory(InoId(*id))
            {
                return Err(bad("work tree on absent/non-directory inode"));
            }
        }
        let _ = self.checked.set(());
        Ok(())
    }
    fn validate_delta(
        &self,
        o: &Overlay,
        view: &Catalog,
        parent: &Overlay,
    ) -> Result<(), OpenError> {
        let (mut docs, changed) = self.delta_touches(o, view)?;
        Self::count_references(o, view, parent, changed, &mut docs)?;
        Self::check_documents_moved(o, view, parent, docs)
    }
    /// The documents this delta's records name, each with a zero reference
    /// delta, and the inodes it changes; rejects a link or work tree on an
    /// inode of the wrong kind.
    fn delta_touches(
        &self,
        o: &Overlay,
        view: &Catalog,
    ) -> Result<(BTreeMap<u32, i64>, BTreeSet<u32>), OpenError> {
        let mut docs = BTreeMap::<u32, i64>::new();
        let mut changed = BTreeSet::new();
        for r in &self.delta {
            match r.as_ref() {
                Record::InodePut { id, .. } | Record::InodeDelete { id } => {
                    changed.insert(*id);
                }
                Record::DocPut { id, .. }
                | Record::DocDelete { id }
                | Record::DocDormant { id, .. }
                | Record::DocForget { id } => {
                    docs.entry(*id).or_default();
                }
                Record::LinkPut { id, .. }
                    if o.live_inode(*id) && view.kind(InoId(*id)) != Kind::Symlink =>
                {
                    return Err(bad("link target on non-symlink"));
                }
                Record::WorkTreePut { id, .. }
                    if o.live_inode(*id) && !view.is_directory(InoId(*id)) =>
                {
                    return Err(bad("work tree on absent/non-directory inode"));
                }
                _ => {}
            }
        }
        Ok((docs, changed))
    }
    /// Adds to `docs` the reference each `changed` inode moved from its
    /// parent document to its document in `view`.
    fn count_references(
        o: &Overlay,
        view: &Catalog,
        parent: &Overlay,
        changed: BTreeSet<u32>,
        docs: &mut BTreeMap<u32, i64>,
    ) -> Result<(), OpenError> {
        for id in changed {
            let old = parent
                .inode(id)
                .map(|r| match r {
                    Record::InodePut { doc, .. } => *doc,
                    _ => None,
                })
                .unwrap_or_else(|| {
                    (id < o.base.base_inode_count())
                        .then(|| o.base.doc(InoId(id)).map(|d| d.0))
                        .flatten()
                });
            if parent.live_inode(id)
                && let Some(doc) = old
            {
                *docs.entry(doc).or_default() -= 1;
            }
            if o.live_inode(id) {
                if let Some(Record::InodePut { kind, .. }) = o.inode(id)
                    && *kind != view.kind(InoId(id))
                {
                    return Err(bad("inode/life kind mismatch"));
                }
                if let Some(doc) = view.doc(InoId(id)) {
                    *docs.entry(doc.0).or_default() += 1;
                }
            }
        }
        Ok(())
    }
    /// Checks each document's references in `view` against its parent's plus
    /// `docs`, that no retired document returns or changes hash, and the live
    /// document count.
    fn check_documents_moved(
        o: &Overlay,
        view: &Catalog,
        parent: &Overlay,
        docs: BTreeMap<u32, i64>,
    ) -> Result<(), OpenError> {
        let mut count = i64::from(parent.manifest.counts[3]);
        for (id, delta) in docs {
            let prior = match parent.projection(Family::Docs).get(DOC, id) {
                Some(Record::DocPut { references, .. }) => Some(*references),
                Some(
                    Record::DocDelete { .. } | Record::DocDormant { .. } | Record::DocForget { .. },
                ) => None,
                _ => o.base.doc_references(crate::DocId(id)),
            };
            let now = view.doc_references(crate::DocId(id));
            if i64::from(prior.unwrap_or(0)) + delta != i64::from(now.unwrap_or(0)) {
                return Err(bad("document reference count"));
            }
            if prior.is_none() && now.is_some() {
                count += 1;
            }
            if prior.is_some() && now.is_none() {
                count -= 1;
            }
            let old_hash = match parent.projection(Family::Docs).get(DOC, id) {
                Some(Record::DocPut { hash, .. }) => Some(*hash),
                Some(
                    Record::DocDelete { .. } | Record::DocDormant { .. } | Record::DocForget { .. },
                ) => None,
                _ => o.base.doc_hash(crate::DocId(id)),
            };
            if let (Some(a), Some(b)) = (old_hash, view.doc_hash(crate::DocId(id)))
                && a != b
            {
                return Err(bad("document hash changed"));
            }
        }
        if count != i64::from(o.manifest.counts[3]) {
            return Err(bad("live document count"));
        }
        Ok(())
    }
}
