//! SigmaOS dependency solver.
//!
//! A backtracking dependency solver in the spirit of Debian's edsp/apt
//! solver and Arch's alpm solver: given a repository of package
//! candidates (possibly several versions per name) plus the set of
//! already-installed packages, compute an install plan for a set of
//! requested roots.
//!
//! `sigmaos-pkg-core` resolves a single-candidate-per-name dependency
//! graph by topological walk; this crate adds the missing piece —
//! version selection, virtual `provides`, conflict checking, and
//! constraint propagation with MRV (minimum-remaining-values)
//! branching, newest-version-first like apt.
//!
//! Semantics (apt-like):
//!
//! - **Roots** are resolved to the best available candidate; if the
//!   installed version already matches the chosen candidate the
//!   package is kept, otherwise it is upgraded.
//! - **Dependencies** keep an installed provider when its version
//!   satisfies every accumulated constraint (minimal-change rule);
//!   otherwise the best candidate is selected.
//! - Virtual `provides` names resolve to any real package offering
//!   them, installed or candidate.
//! - `conflicts` are enforced both ways against selections and the
//!   installed set.

#![forbid(unsafe_code)]

use sigmaos_pkg_core::{parse_dep, Constraint, Package, Version};
use std::collections::BTreeMap;
use std::fmt;

/// Default node budget — guards against exponential blowup on
/// pathological repositories (apt uses similar internal limits).
pub const DEFAULT_NODE_BUDGET: u64 = 200_000;

/// A solver failure with an human-readable (apt-style) reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SolveError {
    /// A requirement could not be satisfied by any candidate.
    Unsatisfiable { name: String, reason: String },
    /// Two selected packages conflict.
    Conflict { a: String, b: String },
    /// A candidate conflicts with an installed package.
    InstalledConflict {
        installed: String,
        candidate: String,
    },
    /// An installed version does not satisfy a requirement and no
    /// candidate can replace it (deps) — or a root pins it.
    InstalledUnsatisfied {
        name: String,
        installed: String,
        needed: String,
    },
    /// The search budget was exhausted.
    BudgetExceeded { budget: u64 },
    /// A package conflicts with itself (directly or via provides).
    SelfConflict { name: String },
}

impl fmt::Display for SolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SolveError::Unsatisfiable { name, reason } => {
                write!(f, "unsatisfiable dependency: {} ({})", name, reason)
            }
            SolveError::Conflict { a, b } => write!(f, "{} conflicts with {}", a, b),
            SolveError::InstalledConflict {
                installed,
                candidate,
            } => write!(f, "{} conflicts with installed {}", candidate, installed),
            SolveError::InstalledUnsatisfied {
                name,
                installed,
                needed,
            } => write!(
                f,
                "{} is installed at {} but {} is required",
                name, installed, needed
            ),
            SolveError::BudgetExceeded { budget } => {
                write!(f, "solver budget of {} nodes exhausted", budget)
            }
            SolveError::SelfConflict { name } => {
                write!(f, "{} conflicts with itself", name)
            }
        }
    }
}

impl std::error::Error for SolveError {}

/// One plan entry: package name + version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    pub name: String,
    pub version: String,
}

/// The solver's answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Solution {
    /// New packages to install.
    pub install: Vec<PlanEntry>,
    /// Installed packages replaced by a different version
    /// (name, old_version, new_version).
    pub upgrade: Vec<(String, String, String)>,
    /// Installed packages that stay as they are.
    pub keep: Vec<PlanEntry>,
}

impl Solution {
    /// Total packages selected by the solution.
    pub fn selected(&self) -> usize {
        self.install.len() + self.upgrade.len() + self.keep.len()
    }
}

/// Input universe for the solver.
#[derive(Debug, Clone, Default)]
pub struct Universe {
    /// All available candidates. Several records may share a name
    /// (different versions) — the solver picks at most one per name.
    pub candidates: Vec<Package>,
    /// Installed package records (name -> Package with installed=true
    /// or any record; only name/version/depends/provides/conflicts are
    /// read).
    pub installed: Vec<Package>,
    /// apt-mark-style held package names: installed packages the
    /// solver must not upgrade (only the installed version may be
    /// selected; a requirement needing a different version is
    /// unsatisfiable).
    pub held: Vec<String>,
}

impl Universe {
    /// Build a universe from repo candidates plus installed records.
    pub fn new(candidates: Vec<Package>, installed: Vec<Package>) -> Self {
        Self {
            candidates,
            installed,
            held: Vec::new(),
        }
    }
}

/// The solver. Cheap to construct; `solve` is pure.
pub struct Solver {
    universe: Universe,
    /// name -> candidate indices into `universe.candidates`,
    /// sorted newest-version-first.
    by_name: BTreeMap<String, Vec<usize>>,
    /// virtual provide name -> real package names offering it
    /// (candidates and installed).
    provides: BTreeMap<String, Vec<String>>,
    /// installed real name -> version string.
    installed_versions: BTreeMap<String, String>,
    /// installed real name -> full record (for dep merging).
    installed_pkgs: BTreeMap<String, Package>,
    /// requirement/provide name -> installed real name satisfying it.
    installed_provides: BTreeMap<String, String>,
    /// Held package names (apt-mark hold analogue).
    held: std::collections::BTreeSet<String>,
    budget: u64,
}

/// A requirement: a name plus every constraint imposed on it.
#[derive(Debug, Clone, Default)]
struct Req {
    /// (constraint, source description) pairs accumulated from all
    /// dependents.
    constraints: Vec<(Constraint, String)>,
    /// True when this requirement came from a command-line root —
    /// roots prefer the best candidate over keeping an older install.
    is_root: bool,
}

impl Solver {
    /// Create a solver over `universe` with the default node budget.
    pub fn new(universe: Universe) -> Self {
        Self::with_budget(universe, DEFAULT_NODE_BUDGET)
    }

    /// Create a solver with a custom search-node budget.
    pub fn with_budget(universe: Universe, budget: u64) -> Self {
        let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut provides: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (i, p) in universe.candidates.iter().enumerate() {
            by_name.entry(p.name.clone()).or_default().push(i);
            for prov in &p.provides {
                provides
                    .entry(prov.clone())
                    .or_default()
                    .push(p.name.clone());
            }
        }
        let mut installed_versions = BTreeMap::new();
        let mut installed_pkgs = BTreeMap::new();
        let mut installed_provides: BTreeMap<String, String> = BTreeMap::new();
        for p in &universe.installed {
            installed_versions.insert(p.name.clone(), p.version.clone());
            installed_pkgs.insert(p.name.clone(), p.clone());
            // The package's own name is provided by itself.
            installed_provides.insert(p.name.clone(), p.name.clone());
            for prov in &p.provides {
                provides
                    .entry(prov.clone())
                    .or_default()
                    .push(p.name.clone());
                installed_provides.insert(prov.clone(), p.name.clone());
            }
        }
        // Sort each name's candidates newest-first.
        for v in by_name.values_mut() {
            v.sort_by(|&a, &b| {
                let pa = &universe.candidates[a];
                let pb = &universe.candidates[b];
                Version::parse(&pb.version)
                    .cmp(&Version::parse(&pa.version))
                    .then_with(|| pb.name.cmp(&pa.name))
            });
        }
        let held: std::collections::BTreeSet<String> = universe.held.iter().cloned().collect();
        Self {
            universe,
            by_name,
            provides,
            installed_versions,
            installed_pkgs,
            installed_provides,
            held,
            budget,
        }
    }

    /// Compute an install plan for `roots` (package names, optionally
    /// with constraints like `"foo>=1.2"`).
    pub fn solve(&self, roots: &[String]) -> Result<Solution, SolveError> {
        let mut st = Search {
            solver: self,
            selected: BTreeMap::new(),
            kept: BTreeMap::new(),
            reqs: BTreeMap::new(),
            nodes: 0,
        };

        for root in roots {
            let (name, con) = parse_dep(root);
            st.add_req(&name, con, root, true);
        }

        st.propagate()?;
        st.search()?;
        Ok(st.into_solution())
    }

    /// All candidate records that can satisfy requirement `name`:
    /// packages named `name` plus packages that `provide` it.
    /// Returns (candidate index, effective version) pairs.
    fn providers(&self, name: &str) -> Vec<(usize, Version)> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut push = |i: usize, out: &mut Vec<(usize, Version)>| {
            if seen.insert(i) {
                if let Some(v) = Version::parse(&self.universe.candidates[i].version) {
                    out.push((i, v));
                }
            }
        };
        if let Some(idxs) = self.by_name.get(name) {
            for &i in idxs {
                push(i, &mut out);
            }
        }
        if let Some(names) = self.provides.get(name) {
            for real in names {
                if let Some(idxs) = self.by_name.get(real) {
                    for &i in idxs {
                        push(i, &mut out);
                    }
                }
            }
        }
        out.sort_by_key(|p| std::cmp::Reverse(p.1));
        out
    }

    /// Public candidate listing for `explain`/UI: all candidate
    /// records that can satisfy `name` (named or via provides),
    /// newest-version-first, as `(real_name, version)` pairs.
    pub fn candidates_for(&self, name: &str) -> Vec<(String, String)> {
        self.providers(name)
            .into_iter()
            .map(|(i, _)| {
                let c = &self.universe.candidates[i];
                (c.name.clone(), c.version.clone())
            })
            .collect()
    }

    /// Does an installed package satisfy requirement `name` under all
    /// accumulated constraints? Returns the installed real name.
    fn installed_satisfies(&self, name: &str, req: &Req) -> Option<String> {
        let real = self.installed_provides.get(name)?.clone();
        let ver = self.installed_versions.get(&real)?;
        let v = Version::parse(ver)?;
        if req.constraints.iter().all(|(c, _)| c.matches(&v)) {
            Some(real)
        } else {
            None
        }
    }

    /// Is requirement `name` already satisfied by the current
    /// selection (a chosen candidate whose name or provides covers it
    /// and whose version matches every constraint)?
    fn satisfied_by_selection(
        &self,
        name: &str,
        req: &Req,
        selected: &BTreeMap<String, usize>,
    ) -> bool {
        selected.values().any(|&idx| {
            let cand = &self.universe.candidates[idx];
            let offers = cand.name == name || cand.provides.iter().any(|p| p == name);
            if !offers {
                return false;
            }
            match Version::parse(&cand.version) {
                Some(v) => req.constraints.iter().all(|(c, _)| c.matches(&v)),
                None => false,
            }
        })
    }

    /// Viable candidate indices for `name` given accumulated
    /// constraints and the current selection (conflict-free only),
    /// newest-first.
    fn viable(&self, name: &str, req: &Req, selected: &BTreeMap<String, usize>) -> Vec<usize> {
        self.providers(name)
            .into_iter()
            .filter(|(idx, v)| {
                req.constraints.iter().all(|(c, _)| c.matches(v))
                    && self.conflict_free(*idx, selected)
                    && self.not_held_upgrade(*idx)
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    /// Held packages may only select their installed version — any
    /// other candidate is filtered out of `viable`.
    fn not_held_upgrade(&self, idx: usize) -> bool {
        let cand = &self.universe.candidates[idx];
        if !self.held.contains(&cand.name) {
            return true;
        }
        match self.installed_versions.get(&cand.name) {
            Some(iv) => *iv == cand.version,
            None => true, // held but not installed: behave normally
        }
    }

    /// Would selecting candidate `idx` conflict with anything already
    /// selected or installed?
    fn conflict_free(&self, idx: usize, selected: &BTreeMap<String, usize>) -> bool {
        let cand = &self.universe.candidates[idx];
        // vs installed set
        for ip in self.universe.installed.iter() {
            if pkg_pair_conflicts(cand, ip) {
                return false;
            }
        }
        // vs selected candidates
        for &sidx in selected.values() {
            let other = &self.universe.candidates[sidx];
            if pkg_pair_conflicts(cand, other) {
                return false;
            }
        }
        true
    }
}

/// Two-way conflict check between package records `a` and `b`:
/// a.conflicts names anything b is or provides, and vice versa.
/// Same-name pairs are handled by the solver (one candidate per
/// name), not here.
fn pkg_pair_conflicts(a: &Package, b: &Package) -> bool {
    let b_names: Vec<&str> = std::iter::once(b.name.as_str())
        .chain(b.provides.iter().map(|s| s.as_str()))
        .collect();
    let a_names: Vec<&str> = std::iter::once(a.name.as_str())
        .chain(a.provides.iter().map(|s| s.as_str()))
        .collect();
    a.conflicts.iter().any(|c| b_names.contains(&c.as_str()))
        || b.conflicts.iter().any(|c| a_names.contains(&c.as_str()))
}

/// Mutable search state threaded through propagate/search.
#[derive(Clone)]
struct Search<'a> {
    solver: &'a Solver,
    /// real package name -> chosen candidate index.
    selected: BTreeMap<String, usize>,
    /// installed real name -> version, kept to satisfy deps.
    kept: BTreeMap<String, String>,
    /// requirement name -> accumulated constraints.
    reqs: BTreeMap<String, Req>,
    nodes: u64,
}

impl<'a> Search<'a> {
    fn add_req(&mut self, name: &str, con: Option<Constraint>, source: &str, is_root: bool) {
        let e = self.reqs.entry(name.to_string()).or_default();
        if let Some(c) = con {
            e.constraints.push((c, source.to_string()));
        }
        e.is_root |= is_root;
        let _ = source;
    }

    /// Merge the dependencies of a kept (installed) package into the
    /// requirements so their own deps are enforced.
    fn merge_kept_deps(&mut self, real: &str) -> Result<(), SolveError> {
        let Some(pkg) = self.solver.installed_pkgs.get(real).cloned() else {
            return Ok(());
        };
        for dep in &pkg.depends {
            let (dname, dcon) = parse_dep(dep);
            self.add_req(&dname, dcon, dep, false);
        }
        Ok(())
    }

    /// Try to satisfy requirement `name` with the installed set.
    /// Roots skip this (they want the best candidate); deps use it.
    /// Returns true when handled (kept or error raised).
    fn try_keep_installed(&mut self, name: &str) -> Result<bool, SolveError> {
        let req = match self.reqs.get(name) {
            Some(r) => r.clone(),
            None => return Ok(false),
        };
        if req.is_root {
            return Ok(false);
        }
        match self.solver.installed_satisfies(name, &req) {
            Some(real) => {
                if !self.kept.contains_key(&real) {
                    let ver = self
                        .solver
                        .installed_versions
                        .get(&real)
                        .cloned()
                        .unwrap_or_default();
                    self.kept.insert(real.clone(), ver);
                    self.merge_kept_deps(&real)?;
                }
                Ok(true)
            }
            None => {
                // Installed provider exists but version fails — for a
                // dep this is only an error if no candidate can step
                // in; leave it to viable()/search to decide. But if
                // the name is *only* provided by that installed pkg
                // and it fails, viable() will return empty anyway.
                Ok(false)
            }
        }
    }

    /// Unit propagation: force-select requirements with exactly one
    /// viable provider until fixpoint. Returns Err on dead end.
    fn propagate(&mut self) -> Result<(), SolveError> {
        loop {
            let names: Vec<String> = self.reqs.keys().cloned().collect();
            let mut progress = false;
            for name in names {
                let req = self.reqs.get(&name).unwrap().clone();
                if self
                    .solver
                    .satisfied_by_selection(&name, &req, &self.selected)
                {
                    continue;
                }
                // Already satisfied by a kept installed package?
                if !req.is_root {
                    if let Some(real) = self.solver.installed_satisfies(&name, &req) {
                        if self.kept.contains_key(&real) {
                            continue;
                        }
                    }
                }
                if self.try_keep_installed(&name)? {
                    progress = true;
                    continue;
                }
                // If an installed package provides `name` but fails the
                // constraints and the req is a dep, viable() below may
                // still find a candidate upgrade path — fine.
                let viable = self.solver.viable(&name, &req, &self.selected);
                match viable.len() {
                    0 => return Err(self.explain(&name)),
                    1 => {
                        let idx = viable[0];
                        let real = self.solver.universe.candidates[idx].name.clone();
                        self.select(idx, &real)?;
                        progress = true;
                    }
                    _ => {}
                }
            }
            if !progress {
                return Ok(());
            }
        }
    }

    /// Pick the unsatisfied requirement with fewest viable candidates
    /// (MRV) and branch over them, newest first.
    fn search(&mut self) -> Result<(), SolveError> {
        let mut best: Option<(String, Vec<usize>)> = None;
        for (name, req) in &self.reqs {
            if self
                .solver
                .satisfied_by_selection(name, req, &self.selected)
            {
                continue;
            }
            // Deps kept via the installed set are already satisfied.
            if !req.is_root {
                if let Some(real) = self.solver.installed_satisfies(name, req) {
                    if self.kept.contains_key(&real) {
                        continue;
                    }
                }
            }
            // Deps kept via the installed set were already handled by
            // propagate(); anything reaching here needs a candidate.
            let v = self.solver.viable(name, req, &self.selected);
            if v.is_empty() {
                return Err(self.explain(name));
            }
            match &best {
                None => best = Some((name.clone(), v)),
                Some((_, bv)) if v.len() < bv.len() => best = Some((name.clone(), v)),
                _ => {}
            }
        }
        let Some((name, viable)) = best else {
            return Ok(());
        };

        self.nodes += 1;
        if self.nodes > self.solver.budget {
            return Err(SolveError::BudgetExceeded {
                budget: self.solver.budget,
            });
        }

        let saved_selected = self.selected.clone();
        let saved_kept = self.kept.clone();
        let saved_reqs = self.reqs.clone();

        for idx in viable {
            let real = self.solver.universe.candidates[idx].name.clone();
            if self.select(idx, &real).is_ok() {
                let mut child = Search {
                    solver: self.solver,
                    selected: self.selected.clone(),
                    kept: self.kept.clone(),
                    reqs: self.reqs.clone(),
                    nodes: self.nodes,
                };
                match child.propagate().and_then(|_| child.search()) {
                    Ok(()) => {
                        self.selected = child.selected;
                        self.kept = child.kept;
                        self.reqs = child.reqs;
                        self.nodes = child.nodes;
                        return Ok(());
                    }
                    Err(e) => {
                        if matches!(e, SolveError::BudgetExceeded { .. }) {
                            return Err(e);
                        }
                    }
                }
            }
            self.selected = saved_selected.clone();
            self.kept = saved_kept.clone();
            self.reqs = saved_reqs.clone();
        }
        Err(self.explain(&name))
    }

    /// Record candidate `idx` (real name `real`) as selected and merge
    /// its dependencies into the requirements.
    fn select(&mut self, idx: usize, real: &str) -> Result<(), SolveError> {
        let cand = &self.solver.universe.candidates[idx];
        // Self-conflict: conflicts naming itself or a name it provides.
        for c in &cand.conflicts {
            if c == real || cand.provides.iter().any(|p| p == c) {
                return Err(SolveError::SelfConflict {
                    name: real.to_string(),
                });
            }
        }
        // Conflict vs installed set — report which installed pkg.
        for ip in &self.solver.universe.installed {
            if pkg_pair_conflicts(cand, ip) {
                return Err(SolveError::InstalledConflict {
                    installed: ip.name.clone(),
                    candidate: real.to_string(),
                });
            }
        }
        // Conflict vs already-selected.
        for (other_real, &oidx) in &self.selected {
            let other = &self.solver.universe.candidates[oidx];
            if pkg_pair_conflicts(cand, other) {
                return Err(SolveError::Conflict {
                    a: real.to_string(),
                    b: other_real.clone(),
                });
            }
        }
        // Also: a kept installed package may conflict with this
        // candidate even if `conflict_free`'s installed scan covers it
        // (it does — installed scan is unconditional). Kept pkgs are a
        // subset of installed, so covered.
        self.selected.insert(real.to_string(), idx);
        for dep in &cand.depends {
            let (dname, dcon) = parse_dep(dep);
            self.add_req(&dname, dcon, dep, false);
        }
        Ok(())
    }

    /// Build an explanatory Unsatisfiable error for `name`.
    fn explain(&self, name: &str) -> SolveError {
        let mut reasons = Vec::new();
        if let Some(req) = self.reqs.get(name) {
            for (c, src) in &req.constraints {
                reasons.push(format!("{} required by {}", constraint_desc(c), src));
            }
        }
        if reasons.is_empty() {
            reasons.push("no candidate provides it".to_string());
        }
        SolveError::Unsatisfiable {
            name: name.to_string(),
            reason: reasons.join("; "),
        }
    }

    /// Convert the selection into a Solution.
    fn into_solution(self) -> Solution {
        let mut install = Vec::new();
        let mut upgrade = Vec::new();
        let mut keep = Vec::new();
        for (real, idx) in &self.selected {
            let cand = &self.solver.universe.candidates[*idx];
            match self.solver.installed_versions.get(real) {
                Some(old) if old == &cand.version => keep.push(PlanEntry {
                    name: real.clone(),
                    version: cand.version.clone(),
                }),
                Some(old) => upgrade.push((real.clone(), old.clone(), cand.version.clone())),
                None => install.push(PlanEntry {
                    name: real.clone(),
                    version: cand.version.clone(),
                }),
            }
        }
        // A kept installed package may later be upgraded by a selected
        // candidate — drop stale keep entries.
        let kept: BTreeMap<String, String> = self
            .kept
            .into_iter()
            .filter(|(n, _)| !self.selected.contains_key(n))
            .collect();
        for (real, ver) in kept {
            keep.push(PlanEntry {
                name: real,
                version: ver,
            });
        }
        install.sort_by(|a, b| a.name.cmp(&b.name));
        upgrade.sort();
        keep.sort_by(|a, b| a.name.cmp(&b.name));
        keep.dedup_by(|a, b| a.name == b.name);
        Solution {
            install,
            upgrade,
            keep,
        }
    }
}

fn constraint_desc(c: &Constraint) -> String {
    match c {
        Constraint::Exact(v) => format!("= {}", vstr(v)),
        Constraint::Gte(v) => format!(">= {}", vstr(v)),
        Constraint::Lt(v) => format!("< {}", vstr(v)),
        Constraint::Caret(v) => format!("^{}", vstr(v)),
        Constraint::Tilde(v) => format!("~{}", vstr(v)),
    }
}

fn vstr(v: &Version) -> String {
    format!("{}.{}.{}", v.major, v.minor, v.patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(
        name: &str,
        version: &str,
        depends: &[&str],
        provides: &[&str],
        conflicts: &[&str],
    ) -> Package {
        Package {
            name: name.into(),
            version: version.into(),
            arch: "any".into(),
            description: String::new(),
            depends: depends.iter().map(|s| s.to_string()).collect(),
            provides: provides.iter().map(|s| s.to_string()).collect(),
            conflicts: conflicts.iter().map(|s| s.to_string()).collect(),
            files: vec![],
            installed: false,
        }
    }

    fn installed(name: &str, version: &str) -> Package {
        Package {
            installed: true,
            ..pkg(name, version, &[], &[], &[])
        }
    }

    fn names(sol: &Solution) -> Vec<String> {
        sol.install
            .iter()
            .map(|e| format!("{}-{}", e.name, e.version))
            .collect()
    }

    #[test]
    fn simple_chain() {
        let u = Universe::new(
            vec![
                pkg("a", "1.0", &["b"], &[], &[]),
                pkg("b", "2.0", &["c>=1.0"], &[], &[]),
                pkg("c", "1.5", &[], &[], &[]),
                pkg("c", "1.0", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["a".into()]).unwrap();
        assert_eq!(names(&sol), vec!["a-1.0", "b-2.0", "c-1.5"]);
    }

    #[test]
    fn picks_newest_satisfying() {
        let u = Universe::new(
            vec![
                pkg("app", "1.0", &["lib>=2.0"], &[], &[]),
                pkg("lib", "3.0", &[], &[], &[]),
                pkg("lib", "2.5", &[], &[], &[]),
                pkg("lib", "1.0", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["app".into()]).unwrap();
        assert!(names(&sol).contains(&"lib-3.0".to_string()));
    }

    #[test]
    fn backtracks_when_newest_breaks() {
        // lib-3.0 conflicts with app; solver must fall back to lib-2.0.
        let u = Universe::new(
            vec![
                pkg("app", "1.0", &["lib"], &[], &[]),
                pkg("lib", "3.0", &[], &[], &["app"]),
                pkg("lib", "2.0", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["app".into()]).unwrap();
        assert_eq!(names(&sol), vec!["app-1.0", "lib-2.0"]);
    }

    #[test]
    fn unsatisfiable_reports_reason() {
        let u = Universe::new(vec![pkg("app", "1.0", &["lib>=9.0"], &[], &[])], vec![]);
        let e = Solver::new(u).solve(&["app".into()]).unwrap_err();
        match e {
            SolveError::Unsatisfiable { name, reason } => {
                assert_eq!(name, "lib");
                assert!(reason.contains(">= 9.0.0"));
            }
            other => panic!("expected Unsatisfiable, got {:?}", other),
        }
    }

    #[test]
    fn required_conflict_is_unsat() {
        // a needs b and c; b conflicts with c -> no valid plan.
        let u = Universe::new(
            vec![
                pkg("a", "1.0", &["b", "c"], &[], &[]),
                pkg("b", "1.0", &[], &[], &["c"]),
                pkg("c", "1.0", &[], &[], &[]),
            ],
            vec![],
        );
        let e = Solver::new(u).solve(&["a".into()]).unwrap_err();
        assert!(matches!(
            e,
            SolveError::Unsatisfiable { .. } | SolveError::Conflict { .. }
        ));
    }

    #[test]
    fn virtual_provides() {
        // "mail-transport" is virtual; postfix provides it.
        let u = Universe::new(
            vec![
                pkg("mua", "1.0", &["mail-transport"], &[], &[]),
                pkg("postfix", "3.0", &[], &["mail-transport"], &[]),
                pkg("sendmail", "8.0", &[], &["mail-transport"], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["mua".into()]).unwrap();
        let got = names(&sol);
        assert!(got.contains(&"mua-1.0".to_string()));
        assert!(got
            .iter()
            .any(|n| n == "postfix-3.0" || n == "sendmail-8.0"));
    }

    #[test]
    fn installed_satisfies_dep() {
        let u = Universe::new(
            vec![
                pkg("app", "1.0", &["lib>=1.0"], &[], &[]),
                pkg("lib", "2.0", &[], &[], &[]),
            ],
            vec![installed("lib", "1.5")],
        );
        let sol = Solver::new(u).solve(&["app".into()]).unwrap();
        assert_eq!(names(&sol), vec!["app-1.0"]);
        assert!(sol.keep.iter().any(|e| e.name == "lib"));
    }

    #[test]
    fn installed_dep_too_old_upgrades_via_candidate() {
        // Dep requires lib>=2.0, installed lib is 1.0 but candidate 2.0
        // exists -> solver upgrades it.
        let mut lib2 = pkg("lib", "2.0", &[], &[], &[]);
        lib2.depends = vec![];
        let u = Universe::new(
            vec![pkg("app", "1.0", &["lib>=2.0"], &[], &[]), lib2],
            vec![installed("lib", "1.0")],
        );
        let sol = Solver::new(u).solve(&["app".into()]).unwrap();
        assert!(sol
            .upgrade
            .iter()
            .any(|(n, o, nw)| n == "lib" && o == "1.0" && nw == "2.0"));
    }

    #[test]
    fn root_upgrades_installed() {
        // Explicit root request prefers the newest candidate.
        let u = Universe::new(
            vec![
                pkg("tool", "2.0", &[], &[], &[]),
                pkg("tool", "1.0", &[], &[], &[]),
            ],
            vec![installed("tool", "1.0")],
        );
        let sol = Solver::new(u).solve(&["tool".into()]).unwrap();
        assert!(sol
            .upgrade
            .iter()
            .any(|(n, o, nw)| n == "tool" && o == "1.0" && nw == "2.0"));
    }

    #[test]
    fn root_pinned_below_candidate_keeps_old() {
        // Root with constraint satisfied by installed version keeps it.
        let u = Universe::new(
            vec![
                pkg("tool", "2.0", &[], &[], &[]),
                pkg("tool", "1.0", &[], &[], &[]),
            ],
            vec![installed("tool", "1.0")],
        );
        let sol = Solver::new(u).solve(&["tool<2".into()]).unwrap();
        assert!(sol.upgrade.is_empty());
        assert!(sol.keep.iter().any(|e| e.name == "tool"));
    }

    #[test]
    fn installed_provides_satisfies_virtual_dep() {
        let mut postfix = installed("postfix", "3.0");
        postfix.provides = vec!["mail-transport".into()];
        let u = Universe::new(
            vec![pkg("mua", "1.0", &["mail-transport"], &[], &[])],
            vec![postfix],
        );
        let sol = Solver::new(u).solve(&["mua".into()]).unwrap();
        assert_eq!(names(&sol), vec!["mua-1.0"]);
        assert!(sol.keep.iter().any(|e| e.name == "postfix"));
    }

    #[test]
    fn diamond_dependency() {
        let u = Universe::new(
            vec![
                pkg("top", "1.0", &["left", "right"], &[], &[]),
                pkg("left", "1.0", &["base>=1.0"], &[], &[]),
                pkg("right", "1.0", &["base<2.0"], &[], &[]),
                pkg("base", "1.5", &[], &[], &[]),
                pkg("base", "2.5", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["top".into()]).unwrap();
        assert!(names(&sol).contains(&"base-1.5".to_string()));
    }

    #[test]
    fn multi_version_same_name_picks_one() {
        let u = Universe::new(
            vec![
                pkg("x", "1.0", &[], &[], &[]),
                pkg("x", "2.0", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["x<2".into()]).unwrap();
        assert_eq!(names(&sol), vec!["x-1.0"]);
    }

    #[test]
    fn empty_repo_fails() {
        let u = Universe::new(vec![], vec![]);
        let e = Solver::new(u).solve(&["nope".into()]).unwrap_err();
        assert!(matches!(e, SolveError::Unsatisfiable { .. }));
    }

    #[test]
    fn installed_conflict_rejected() {
        // Candidate foo conflicts with installed bar.
        let u = Universe::new(
            vec![pkg("foo", "1.0", &[], &[], &["bar"])],
            vec![installed("bar", "1.0")],
        );
        let e = Solver::new(u).solve(&["foo".into()]).unwrap_err();
        assert!(matches!(
            e,
            SolveError::InstalledConflict { .. } | SolveError::Unsatisfiable { .. }
        ));
    }

    #[test]
    fn held_package_cannot_upgrade() {
        // installed a-1.0, candidate a-2.0 exists; dep needs a>=2.0
        // but a is held -> unsatisfiable.
        let mut u = Universe::new(
            vec![
                pkg("a", "1.0", &[], &[], &[]),
                pkg("a", "2.0", &[], &[], &[]),
                pkg("b", "1.0", &["a>=2.0"], &[], &[]),
            ],
            vec![pkg("a", "1.0", &[], &[], &[])],
        );
        u.held = vec!["a".into()];
        let sol = Solver::new(u).solve(&["b".into()]);
        assert!(sol.is_err());
        // without hold it resolves via upgrade
        let u2 = Universe::new(
            vec![
                pkg("a", "1.0", &[], &[], &[]),
                pkg("a", "2.0", &[], &[], &[]),
                pkg("b", "1.0", &["a>=2.0"], &[], &[]),
            ],
            vec![pkg("a", "1.0", &[], &[], &[])],
        );
        let sol2 = Solver::new(u2).solve(&["b".into()]).unwrap();
        assert_eq!(sol2.upgrade.len(), 1);
    }

    #[test]
    fn solution_selected_counts_all_categories() {
        let u = Universe::new(
            vec![
                pkg("a", "1.0", &[], &[], &[]),
                pkg("b", "1.0", &[], &[], &[]),
                pkg("c", "1.0", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["a".into(), "b".into()]).unwrap();
        assert_eq!(sol.selected(), 2);
        assert_eq!(sol.install.len(), 2);
        assert_eq!(sol.upgrade.len(), 0);
        assert_eq!(sol.keep.len(), 0);
    }

    #[test]
    fn candidates_for_lists_providers() {
        let u = Universe::new(
            vec![
                pkg("real-a", "1.0", &[], &["virtual-x"], &[]),
                pkg("real-b", "2.0", &[], &[], &[]),
            ],
            vec![],
        );
        let solver = Solver::new(u);
        let cands = solver.candidates_for("virtual-x");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].0, "real-a");
        assert_eq!(cands[0].1, "1.0");
    }

    #[test]
    fn with_budget_sets_node_limit() {
        let u = Universe::new(vec![pkg("a", "1.0", &[], &[], &[])], vec![]);
        let solver = Solver::with_budget(u, 10);
        let sol = solver.solve(&["a".into()]).unwrap();
        assert_eq!(sol.install.len(), 1);
    }

    #[test]
    fn circular_dependency_installs_both() {
        // Note: solver doesn't detect cycles, installs both packages
        // a depends on b, b depends on a -> both get installed
        let u = Universe::new(
            vec![
                pkg("a", "1.0", &["b"], &[], &[]),
                pkg("b", "1.0", &["a"], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["a".into()]).unwrap();
        assert_eq!(sol.install.len(), 2);
    }

    #[test]
    fn multiple_roots_share_dependencies() {
        // app1 and app2 both depend on lib; lib should only appear once
        let u = Universe::new(
            vec![
                pkg("app1", "1.0", &["lib"], &[], &[]),
                pkg("app2", "1.0", &["lib"], &[], &[]),
                pkg("lib", "1.0", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u)
            .solve(&["app1".into(), "app2".into()])
            .unwrap();
        let lib_count = sol.install.iter().filter(|e| e.name == "lib").count();
        assert_eq!(lib_count, 1);
    }

    #[test]
    fn held_package_not_upgraded() {
        // lib-2.0 is installed and held; app requires lib>=1.0
        // Should keep lib-2.0 even if lib-3.0 is available
        let u = Universe::new(
            vec![
                pkg("app", "1.0", &["lib>=1.0"], &[], &[]),
                pkg("lib", "3.0", &[], &[], &[]),
                pkg("lib", "2.0", &[], &[], &[]),
            ],
            vec![installed("lib", "2.0")],
        );
        let mut solver = Solver::new(u);
        solver.held = ["lib".to_string()].into_iter().collect();
        let sol = solver.solve(&["app".into()]).unwrap();
        // Should not upgrade lib
        assert!(!names(&sol).contains(&"lib-3.0".to_string()));
    }

    #[test]
    fn version_constraint_equality() {
        // Test exact version constraint
        let u = Universe::new(
            vec![
                pkg("app", "1.0", &["lib=2.0"], &[], &[]),
                pkg("lib", "2.0", &[], &[], &[]),
                pkg("lib", "2.1", &[], &[], &[]),
                pkg("lib", "3.0", &[], &[], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["app".into()]).unwrap();
        assert!(names(&sol).contains(&"lib-2.0".to_string()));
    }

    #[test]
    fn provides_with_version() {
        // virtual package with version constraint
        let u = Universe::new(
            vec![
                pkg("app", "1.0", &["virtual-lib>=2.0"], &[], &[]),
                pkg("real-lib", "2.5", &[], &["virtual-lib"], &[]),
                pkg("real-lib-old", "1.0", &[], &["virtual-lib"], &[]),
            ],
            vec![],
        );
        let sol = Solver::new(u).solve(&["app".into()]).unwrap();
        assert!(names(&sol).contains(&"real-lib-2.5".to_string()));
    }

    #[test]
    fn empty_roots_returns_empty_solution() {
        let u = Universe::new(vec![pkg("a", "1.0", &[], &[], &[])], vec![]);
        let sol = Solver::new(u).solve(&[]).unwrap();
        assert!(sol.install.is_empty());
    }

    #[test]
    fn already_installed_satisfies() {
        // lib is already installed; app depends on lib
        // Should not reinstall lib
        let u = Universe::new(
            vec![
                pkg("app", "1.0", &["lib"], &[], &[]),
                pkg("lib", "1.0", &[], &[], &[]),
            ],
            vec![installed("lib", "1.0")],
        );
        let sol = Solver::new(u).solve(&["app".into()]).unwrap();
        // lib should not be in install list (already installed)
        assert!(!names(&sol).contains(&"lib-1.0".to_string()));
    }

    #[test]
    fn conflict_detection() {
        // a conflicts with b; can't install both
        let u = Universe::new(
            vec![
                pkg("a", "1.0", &[], &[], &["b"]),
                pkg("b", "1.0", &[], &[], &["a"]),
                pkg("app", "1.0", &["a", "b"], &[], &[]),
            ],
            vec![],
        );
        let e = Solver::new(u).solve(&["app".into()]).unwrap_err();
        assert!(matches!(
            e,
            SolveError::Unsatisfiable { .. } | SolveError::Conflict { .. }
        ));
    }
}
