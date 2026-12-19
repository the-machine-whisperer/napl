//! The cheap conflict predictor (S-04 step 4): atom-level alignment only, no
//! sentence descent and no text assembly.

use std::collections::BTreeSet;

use super::align::{align, Op};
use super::engine::{Conflict, ModuleInput, Modules, LIST_FIELDS};
use super::segment::{atoms_of, field_key, Atom, Region};

/// Where a conflict sits, at the predictor's granularity: a whole module, a
/// module's generated code, or one base atom of a module.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConflictSite {
    Module(String),
    Generated(String),
    Atom(String, usize),
}

/// The site a merge conflict projects to: a sentence conflict is a conflict of
/// its atom.
pub fn site_of(conflict: &Conflict) -> ConflictSite {
    let module = conflict.module().to_string();
    match conflict {
        Conflict::Sentence { atom_index, .. }
        | Conflict::Atom { atom_index, .. }
        | Conflict::FrontmatterScalar { atom_index, .. } => ConflictSite::Atom(module, *atom_index),
        Conflict::Generated { .. } => ConflictSite::Generated(module),
        Conflict::Module { .. } => ConflictSite::Module(module),
    }
}

/// The token form of a site, for reports.
pub fn site_token(site: &ConflictSite) -> String {
    match site {
        ConflictSite::Module(module) => format!("{module}#module"),
        ConflictSite::Generated(module) => format!("{module}#generated"),
        ConflictSite::Atom(module, index) => format!("{module}#atom/{index}"),
    }
}

fn region_atoms(atoms: &[Atom], region: Region) -> Vec<Atom> {
    atoms.iter().filter(|atom| atom.region == region).cloned().collect()
}

fn texts(atoms: &[Atom]) -> Vec<String> {
    atoms.iter().map(|atom| atom.text.clone()).collect()
}

fn list_merge_holds(base: &Atom, ours: &Op<String>, theirs: &Op<String>) -> bool {
    let (Op::Replace(o), Op::Replace(t), Some(key)) = (ours, theirs, base.key.as_deref()) else {
        return false;
    };
    let same_key = |text: &str| field_key(text.lines().next().unwrap_or_default()).as_deref() == Some(key);
    LIST_FIELDS.contains(&key) && same_key(o) && same_key(t)
}

fn both_changed(ours: &Op<String>, theirs: &Op<String>) -> bool {
    match (ours, theirs) {
        (Op::Keep, _) | (_, Op::Keep) | (Op::Delete, Op::Delete) => false,
        (Op::Replace(o), Op::Replace(t)) => o != t,
        _ => true,
    }
}

fn predict_region(module: &str, offset: usize, base: &[Atom], ours: &[Atom], theirs: &[Atom], out: &mut BTreeSet<ConflictSite>) {
    let base_texts = texts(base);
    let aligned_ours = align(&base_texts, &texts(ours));
    let aligned_theirs = align(&base_texts, &texts(theirs));
    for (index, atom) in base.iter().enumerate() {
        let (o, t) = (&aligned_ours.ops[index], &aligned_theirs.ops[index]);
        if !both_changed(o, t) {
            continue;
        }
        let tolerated = match atom.region {
            Region::Frontmatter => list_merge_holds(atom, o, t),
            Region::Body => false,
        };
        if !tolerated {
            out.insert(ConflictSite::Atom(module.to_string(), offset + index));
        }
    }
}

fn predict_module(path: &str, base: Option<&ModuleInput>, ours: Option<&ModuleInput>, theirs: Option<&ModuleInput>, out: &mut BTreeSet<ConflictSite>) {
    if ours == theirs || theirs == base || ours == base {
        return;
    }
    let (Some(b), Some(o), Some(t)) = (base, ours, theirs) else {
        out.insert(ConflictSite::Module(path.to_string()));
        return;
    };
    if o.generated != b.generated || t.generated != b.generated {
        out.insert(ConflictSite::Generated(path.to_string()));
    }
    if o.source == t.source || o.source == b.source || t.source == b.source {
        return;
    }
    let (ba, oa, ta) = (atoms_of(&b.source), atoms_of(&o.source), atoms_of(&t.source));
    let front = region_atoms(&ba, Region::Frontmatter);
    predict_region(path, 0, &front, &region_atoms(&oa, Region::Frontmatter), &region_atoms(&ta, Region::Frontmatter), out);
    predict_region(path, front.len(), &region_atoms(&ba, Region::Body), &region_atoms(&oa, Region::Body), &region_atoms(&ta, Region::Body), out);
}

/// Predict the conflict sites of merging two sides against their base. It
/// never descends into sentences, so a prose atom both sides changed differently
/// is predicted to conflict even where its sentences would merge.
pub fn predict(base: &Modules, ours: &Modules, theirs: &Modules) -> BTreeSet<ConflictSite> {
    let paths: BTreeSet<&String> = base.keys().chain(ours.keys()).chain(theirs.keys()).collect();
    let mut out: BTreeSet<ConflictSite> = BTreeSet::new();
    for path in paths {
        predict_module(path, base.get(path), ours.get(path), theirs.get(path), &mut out);
    }
    out
}
