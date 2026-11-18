//! Choosing an entry source for a plan: the live walk, a parallel or
//! sequential catalog walk, or a catalog walk over the entries an indexed
//! name pattern selects; and the stored fields each one needs.

use super::*;

/// Paths for a known-entry catalog walk, each with its catalog target, or
/// `None` for a start.
type KnownEntries = (Vec<std::path::PathBuf>, Vec<Option<ferret_catalog::Target>>);

impl Plan {
    /// Creates the sequential live source. It never opens a catalog.
    pub fn live_source(&self) -> LiveWalk {
        LiveWalk::new(self.paths.clone(), self.options.clone())
    }

    /// The stored fields this plan reads beyond the namespace: open the
    /// catalog walk's [`Tree`] with these.
    pub fn catalog_fields(&self) -> Fields {
        let mut fields = Fields::NONE;
        if self.options.xdev || self.options.follow != Follow::Physical {
            fields |= Fields::IDENTITY;
        }
        expression_fields(&self.expression, &mut fields);
        fields
    }

    /// Creates the shared DFS engine for parallel catalog execution.
    pub fn parallel_catalog_source(&self, tree: Tree) -> LiveWalk {
        self.catalog_source(tree).walk
    }

    /// Runs this plan over the catalog: over the entries a resident name
    /// `index` selects where its postings can answer, else as a catalog
    /// walk. A corrupt name table is reported as an error on the start that
    /// read it, and find continues with the ordinary catalog walk, exiting
    /// with status 1. The walk does not read the table's counts or postings,
    /// but it does read its names, so it does not recover from damaged name
    /// records. Hosts send `-I` and information plans to
    /// [`Plan::live_source`].
    pub fn run_indexed<E: Effects + Clone + Send>(
        &self,
        catalog: ferret_catalog::Catalog,
        index: Option<&crate::NameIndex>,
        mut effects: E,
        workers: usize,
    ) -> Result<Outcome, Unsupported> {
        let (source, corrupt) = self.indexed_catalog_source(catalog, index);
        if let Some(error) = &corrupt {
            effects.error(error);
        }
        let mut outcome = self.run_parallel(source, effects, workers)?;
        outcome.errors += u64::from(corrupt.is_some());
        Ok(outcome)
    }

    /// Counted postings are safe only for a name test followed by printing,
    /// without traversal controls, effects, symlink following or live scopes.
    /// Candidates still use the ordinary entry evaluator and output commit.
    /// Without a built `index` this is the catalog walk: building one to
    /// answer a single find costs more than the walk it would save. It is
    /// also the catalog walk, returned with the error, when the index finds
    /// its name table corrupt.
    fn indexed_catalog_source(
        &self,
        catalog: ferret_catalog::Catalog,
        index: Option<&crate::NameIndex>,
    ) -> (LiveWalk, Option<WalkError>) {
        let tree = catalog.tree();
        let selected = self
            .indexed_pattern()
            .zip(index.filter(|index| index.can_accelerate_find()))
            .filter(|_| !self.touches_nested_root(&tree))
            .map_or(Ok(None), |(pattern, index)| {
                self.indexed_entries(&catalog, index, pattern)
            });
        match selected {
            Ok(Some((paths, known))) => {
                let mut options = self.options.clone();
                options.max_depth = Some(0);
                (CatalogSource::known(tree, paths, known, options).walk, None)
            }
            Ok(None) => (self.parallel_catalog_source(tree), None),
            Err(error) => (self.parallel_catalog_source(tree), Some(error)),
        }
    }

    /// The name pattern of a `-name P -print` find that postings can answer.
    fn indexed_pattern(&self) -> Option<&Glob> {
        let Expression::And(left, right) = &self.expression else {
            return None;
        };
        let (Expression::Name(pattern), Expression::Print(_)) = (&**left, &**right) else {
            return None;
        };
        let plain = !self.no_ignore
            && self.options.max_depth.is_none()
            && self.options.min_depth == 0
            && !self.options.depth_first
            && !self.options.xdev
            && self.options.follow == Follow::Physical
            && self.unsupported.is_none();
        plain.then_some(pattern)
    }

    /// Nested configured roots are separate catalog graph roots but the find
    /// walker attaches them at physical boundaries. Keep that walker for a
    /// start that holds a nested root or lies inside one; nesting elsewhere
    /// does not touch this find.
    fn touches_nested_root(&self, catalog: &Tree) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let roots: Vec<_> = catalog
            .roots()
            .map(|(_, path)| Path::new(std::ffi::OsStr::from_bytes(path)))
            .collect();
        let nested: Vec<_> = roots
            .iter()
            .filter(|path| {
                roots
                    .iter()
                    .any(|other| other != *path && path.starts_with(other))
            })
            .collect();
        self.paths.iter().any(|start| {
            let logical = self.options.logical_path(start);
            nested
                .iter()
                .any(|root| root.starts_with(&logical) || logical.starts_with(root))
        })
    }

    /// Each start and the entries below it whose names match `pattern`, read
    /// from the name postings, with each entry's catalog target. `None` when
    /// a start is not a catalogued directory, postings are not the plan, or
    /// the index is stale; an error when its name table is corrupt.
    fn indexed_entries(
        &self,
        catalog: &ferret_catalog::Catalog,
        index: &crate::NameIndex,
        pattern: &Glob,
    ) -> Result<Option<KnownEntries>, WalkError> {
        use ferret_catalog::{Handle, Target};
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut paths = Vec::new();
        let mut known = Vec::new();
        for start in &self.paths {
            let logical = self.options.logical_path(start);
            let Some(resolved) = catalog.resolve(logical.as_os_str().as_bytes()) else {
                return Ok(None);
            };
            let Target::Inode(dir) = resolved.target else {
                return Ok(None);
            };
            if !resolved.remainder.is_empty() || !catalog.is_directory(dir) {
                return Ok(None);
            }
            let selection = match index.select(
                catalog,
                Some(Handle {
                    generation: catalog.generation(),
                    id: dir,
                }),
                &[],
                |name| pattern.matches(name),
            ) {
                Ok(selection) => selection,
                Err(crate::RunError::Stale(_)) => return Ok(None),
                Err(error) => {
                    return Err(WalkError {
                        path: start.clone(),
                        error: io::Error::new(io::ErrorKind::InvalidData, error),
                    });
                }
            };
            if selection.estimate.plan != crate::NamePlan::Postings {
                return Ok(None);
            }
            let Ok(rows) = selection.rows(catalog) else {
                return Ok(None);
            };
            // Include the starting entry even when its own basename matches.
            paths.push(start.clone());
            known.push(None);
            let mut prefix = Vec::new();
            catalog.dir_path(dir, &mut prefix);
            let mut full = Vec::new();
            for row in rows {
                let target = catalog.name(row).target();
                if !matches!(target, Target::Inode(_)) {
                    continue;
                }
                full.clear();
                catalog.path(row, &mut full);
                let Some(suffix) = full
                    .strip_prefix(prefix.as_slice())
                    .and_then(|suffix| suffix.strip_prefix(b"/"))
                else {
                    return Ok(None);
                };
                paths.push(start.join(OsString::from_vec(suffix.to_vec())));
                known.push(Some(target));
            }
        }
        Ok(Some((paths, known)))
    }

    /// Creates a catalog walk over `tree`, opened with at least
    /// [`Plan::catalog_fields`]; a field it lacks is read live.
    pub fn catalog_source(&self, tree: Tree) -> CatalogSource {
        let mut options = self.options.clone();
        options.guard = leading_guard(&self.expression);
        CatalogSource::new(tree, self.paths.clone(), options)
    }
}

fn expression_fields(expression: &Expression, out: &mut Fields) {
    expression.visit(&mut |leaf| match leaf {
        Expression::Test(test) => *out |= test.fields(),
        Expression::Action(action::Action::Output(_, format)) => *out |= format.fields(),
        Expression::Action(action::Action::List(..)) => {
            *out |= Fields::IDENTITY
                | Fields::SIZE
                | Fields::MODE
                | Fields::NLINK
                | Fields::OWNER
                | Fields::MTIME;
        }
        _ => {}
    });
}
