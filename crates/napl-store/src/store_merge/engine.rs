//! The C-10 three-way merge over module sources and their generated code.

use std::collections::{BTreeMap, BTreeSet};

use super::align::{merge_sequence, Piece};
use super::segment::{atoms_of, sentences_of, Atom, AtomKind, Region};

/// A module's generated files, path to exact text.
pub type Generated = BTreeMap<String, String>;

/// One module on one side: its exact prompt source and its committed
/// generated output, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInput {
    pub source: String,
    pub generated: Option<Generated>,
}

/// Every module of one side, keyed by module path.
pub type Modules = BTreeMap<String, ModuleInput>;

/// The list-valued frontmatter fields that merge by set union.
pub const LIST_FIELDS: [&str; 3] = ["deps", "covers", "satisfies"];

/// One conflict, at the level where the two sides could not be reconciled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    Sentence {
        module: String,
        atom_index: usize,
        sub_index: usize,
        base: String,
        ours: Option<String>,
        theirs: Option<String>,
    },
    Atom {
        module: String,
        atom_index: usize,
        base: String,
        ours: Option<String>,
        theirs: Option<String>,
    },
    FrontmatterScalar {
        module: String,
        atom_index: usize,
        field: String,
        base: String,
        ours: String,
        theirs: String,
    },
    Generated {
        module: String,
        base: Option<Generated>,
        ours: Option<Generated>,
        theirs: Option<Generated>,
    },
    Module {
        module: String,
        base: Option<String>,
        ours: Option<String>,
        theirs: Option<String>,
    },
}

/// The merge's result: every module merged, or the conflicts plus the modules
/// that did merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Merged(Modules),
    Conflicted {
        conflicts: Vec<Conflict>,
        merged: Modules,
    },
}

impl Conflict {
    /// The module path the conflict belongs to.
    pub fn module(&self) -> &str {
        match self {
            Conflict::Sentence { module, .. }
            | Conflict::Atom { module, .. }
            | Conflict::FrontmatterScalar { module, .. }
            | Conflict::Generated { module, .. }
            | Conflict::Module { module, .. } => module,
        }
    }

    /// The level token: `sentence`, `atom`, `frontmatter-scalar`, `generated`
    /// or `module`.
    pub fn level(&self) -> &'static str {
        match self {
            Conflict::Sentence { .. } => "sentence",
            Conflict::Atom { .. } => "atom",
            Conflict::FrontmatterScalar { .. } => "frontmatter-scalar",
            Conflict::Generated { .. } => "generated",
            Conflict::Module { .. } => "module",
        }
    }

    /// The same conflict seen from the other side: ours and theirs exchanged.
    pub fn swapped(&self) -> Conflict {
        let mut out = self.clone();
        match &mut out {
            Conflict::Sentence { ours, theirs, .. }
            | Conflict::Atom { ours, theirs, .. }
            | Conflict::Module { ours, theirs, .. } => std::mem::swap(ours, theirs),
            Conflict::FrontmatterScalar { ours, theirs, .. } => std::mem::swap(ours, theirs),
            Conflict::Generated { ours, theirs, .. } => std::mem::swap(ours, theirs),
        }
        out
    }
}

impl Outcome {
    /// The conflicts, empty for a clean merge.
    pub fn conflicts(&self) -> &[Conflict] {
        match self {
            Outcome::Merged(_) => &[],
            Outcome::Conflicted { conflicts, .. } => conflicts,
        }
    }

    /// The modules that merged.
    pub fn modules(&self) -> &Modules {
        match self {
            Outcome::Merged(modules) => modules,
            Outcome::Conflicted { merged, .. } => merged,
        }
    }

    /// The outcome seen from the other side.
    pub fn swapped(&self) -> Outcome {
        match self {
            Outcome::Merged(modules) => Outcome::Merged(modules.clone()),
            Outcome::Conflicted { conflicts, merged } => Outcome::Conflicted {
                conflicts: conflicts.iter().map(Conflict::swapped).collect(),
                merged: merged.clone(),
            },
        }
    }
}

fn same_state(left: Option<&ModuleInput>, right: Option<&ModuleInput>) -> bool {
    left == right
}

fn parse_list(value: &str) -> Option<Vec<String>> {
    let inner = value.trim().strip_prefix('[')?.strip_suffix(']')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    Some(inner.split(',').map(|item| item.trim().to_string()).collect())
}

fn field_value(text: &str, key: &str) -> String {
    text.get(key.len() + 1..).unwrap_or_default().trim().to_string()
}

fn key_of(text: &str) -> Option<String> {
    super::segment::field_key(text.lines().next().unwrap_or_default())
}

fn union_list(key: &str, base: &str, ours: &str, theirs: &str) -> Option<String> {
    let b = parse_list(&field_value(base, key))?;
    let o = parse_list(&field_value(ours, key))?;
    let t = parse_list(&field_value(theirs, key))?;
    let removed: BTreeSet<&String> = b
        .iter()
        .filter(|item| !o.contains(item) || !t.contains(item))
        .collect();
    let mut merged: BTreeSet<String> = b
        .iter()
        .filter(|item| !removed.contains(item))
        .cloned()
        .collect();
    merged.extend(o.iter().chain(t.iter()).filter(|item| !b.contains(item)).cloned());
    let joined: Vec<String> = merged.into_iter().collect();
    Some(format!("{key}: [{}]\n", joined.join(", ")))
}

fn frontmatter_descend(
    module: &str,
    base_atoms: &[Atom],
    index: usize,
    base: &str,
    ours: Option<&str>,
    theirs: Option<&str>,
) -> Vec<Piece<Conflict>> {
    let atom_conflict = || {
        vec![Piece::Conflict(Conflict::Atom {
            module: module.to_string(),
            atom_index: index,
            base: base.to_string(),
            ours: ours.map(str::to_string),
            theirs: theirs.map(str::to_string),
        })]
    };
    let (Some(o), Some(t)) = (ours, theirs) else {
        return atom_conflict();
    };
    let Some(key) = base_atoms.get(index).and_then(|atom| atom.key.clone()) else {
        return atom_conflict();
    };
    if key_of(o).as_deref() != Some(key.as_str()) || key_of(t).as_deref() != Some(key.as_str()) {
        return atom_conflict();
    }
    if LIST_FIELDS.contains(&key.as_str()) {
        if let Some(text) = union_list(&key, base, o, t) {
            return vec![Piece::Text(text)];
        }
    }
    vec![Piece::Conflict(Conflict::FrontmatterScalar {
        module: module.to_string(),
        atom_index: index,
        base: field_value(base, &key),
        ours: field_value(o, &key),
        theirs: field_value(t, &key),
        field: key,
    })]
}

fn body_descend(
    module: &str,
    offset: usize,
    base_atoms: &[Atom],
    index: usize,
    base: &str,
    ours: Option<&str>,
    theirs: Option<&str>,
) -> Vec<Piece<Conflict>> {
    let atom_index = offset + index;
    let prose = base_atoms.get(index).map(|atom| atom.kind) == Some(AtomKind::Prose);
    let (Some(o), Some(t), true) = (ours, theirs, prose) else {
        return vec![Piece::Conflict(Conflict::Atom {
            module: module.to_string(),
            atom_index,
            base: base.to_string(),
            ours: ours.map(str::to_string),
            theirs: theirs.map(str::to_string),
        })];
    };
    let mut sentence_descend = |sub_index: usize, b: &str, so: Option<&str>, st: Option<&str>| {
        vec![Piece::Conflict(Conflict::Sentence {
            module: module.to_string(),
            atom_index,
            sub_index,
            base: b.to_string(),
            ours: so.map(str::to_string),
            theirs: st.map(str::to_string),
        })]
    };
    merge_sequence(
        &sentences_of(base),
        &sentences_of(o),
        &sentences_of(t),
        &mut sentence_descend,
    )
}

fn texts(atoms: &[Atom], region: Region) -> Vec<String> {
    atoms
        .iter()
        .filter(|atom| atom.region == region)
        .map(|atom| atom.text.clone())
        .collect()
}

fn of_region(atoms: &[Atom], region: Region) -> Vec<Atom> {
    atoms.iter().filter(|atom| atom.region == region).cloned().collect()
}

/// Merge three versions of one prompt source at atom and sentence level.
fn merge_source(module: &str, base: &str, ours: &str, theirs: &str) -> Vec<Piece<Conflict>> {
    let (b, o, t) = (atoms_of(base), atoms_of(ours), atoms_of(theirs));
    let base_front = of_region(&b, Region::Frontmatter);
    let base_body = of_region(&b, Region::Body);
    let mut front_descend = |index: usize, bt: &str, ot: Option<&str>, tt: Option<&str>| {
        frontmatter_descend(module, &base_front, index, bt, ot, tt)
    };
    let mut pieces = merge_sequence(
        &texts(&b, Region::Frontmatter),
        &texts(&o, Region::Frontmatter),
        &texts(&t, Region::Frontmatter),
        &mut front_descend,
    );
    let offset = base_front.len();
    let mut descend = |index: usize, bt: &str, ot: Option<&str>, tt: Option<&str>| {
        body_descend(module, offset, &base_body, index, bt, ot, tt)
    };
    pieces.extend(merge_sequence(
        &texts(&b, Region::Body),
        &texts(&o, Region::Body),
        &texts(&t, Region::Body),
        &mut descend,
    ));
    pieces
}

fn join_pieces(pieces: &[Piece<Conflict>]) -> Option<String> {
    let mut text = String::new();
    for piece in pieces {
        match piece {
            Piece::Text(part) => text.push_str(part),
            Piece::Conflict(_) => return None,
        }
    }
    Some(text)
}

fn module_conflict(path: &str, base: Option<&ModuleInput>, ours: Option<&ModuleInput>, theirs: Option<&ModuleInput>) -> Conflict {
    let source = |side: Option<&ModuleInput>| side.map(|module| module.source.clone());
    Conflict::Module {
        module: path.to_string(),
        base: source(base),
        ours: source(ours),
        theirs: source(theirs),
    }
}

fn merge_module(
    path: &str,
    base: Option<&ModuleInput>,
    ours: Option<&ModuleInput>,
    theirs: Option<&ModuleInput>,
) -> (Option<ModuleInput>, Vec<Conflict>) {
    if same_state(ours, theirs) || same_state(theirs, base) {
        return (ours.cloned(), Vec::new());
    }
    if same_state(ours, base) {
        return (theirs.cloned(), Vec::new());
    }
    let (Some(b), Some(o), Some(t)) = (base, ours, theirs) else {
        return (None, vec![module_conflict(path, base, ours, theirs)]);
    };
    let regenerated = o.generated != b.generated || t.generated != b.generated;
    let mut conflicts: Vec<Conflict> = Vec::new();
    let source = if o.source == t.source || t.source == b.source {
        Some(o.source.clone())
    } else if o.source == b.source {
        Some(t.source.clone())
    } else {
        let pieces = merge_source(path, &b.source, &o.source, &t.source);
        conflicts.extend(pieces.iter().filter_map(|piece| match piece {
            Piece::Conflict(conflict) => Some(conflict.clone()),
            Piece::Text(_) => None,
        }));
        join_pieces(&pieces)
    };
    if regenerated {
        conflicts.push(Conflict::Generated {
            module: path.to_string(),
            base: b.generated.clone(),
            ours: o.generated.clone(),
            theirs: t.generated.clone(),
        });
    }
    let state = source.map(|source| ModuleInput {
        source,
        generated: if regenerated { None } else { b.generated.clone() },
    });
    (state, conflicts)
}

/// The three-way merge of two sides against their merge base (01 section 8.2
/// items 2 to 5). A module both sides changed differently in which either side
/// changed the generated code is a `generated` conflict; a module added on both
/// sides differently, or deleted on one side and changed on the other, is a
/// `module` conflict.
pub fn merge_modules(base: &Modules, ours: &Modules, theirs: &Modules) -> Outcome {
    let paths: BTreeSet<&String> = base.keys().chain(ours.keys()).chain(theirs.keys()).collect();
    let mut modules: Modules = BTreeMap::new();
    let mut conflicts: Vec<Conflict> = Vec::new();
    for path in paths {
        let (state, found) = merge_module(path, base.get(path), ours.get(path), theirs.get(path));
        conflicts.extend(found);
        if let Some(state) = state {
            modules.insert(path.clone(), state);
        }
    }
    if conflicts.is_empty() {
        Outcome::Merged(modules)
    } else {
        Outcome::Conflicted {
            conflicts,
            merged: modules,
        }
    }
}
