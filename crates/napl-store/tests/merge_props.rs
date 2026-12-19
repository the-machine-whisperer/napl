#![cfg(feature = "proto-merge")]
//! V-13: the C-10 merge's properties over random atom and sentence edits applied
//! to real prompt files (napl's own prompts) and to synthetic ones.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use napl_store::store_merge::{
    atoms_of, merge_claims, AtomKind, merge_modules, relate, sentences_of, Claim, Conflict, Generated, ModuleInput,
    Modules, Outcome, Region, Relation,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, FileFailurePersistence};

const WORDS: [&str; 24] = [
    "store", "merge", "prompt", "sentence", "atom", "module", "agent", "commit", "head", "pack",
    "branch", "claim", "range", "snapshot", "parent", "base", "graph", "event", "state", "code",
    "review", "policy", "anchor", "drift",
];

const MODULE_PATHS: [&str; 3] = ["crates/alpha/alpha.napl", "crates/beta/beta.napl", "crates/gamma/gamma.napl"];

fn prompt_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        if path.is_dir() && !name.starts_with('.') && name != "target" && name != "node_modules" {
            prompt_files(&path, out);
        } else if name.ends_with(".napl") {
            out.push(path);
        }
    }
}

fn real_prompts() -> &'static Vec<String> {
    static PROMPTS: OnceLock<Vec<String>> = OnceLock::new();
    PROMPTS.get_or_init(|| {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files: Vec<PathBuf> = Vec::new();
        prompt_files(&crates, &mut files);
        files
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .collect()
    })
}

fn sentence(seed: u32) -> String {
    let mut words: Vec<String> = Vec::new();
    let count = 3 + (seed % 5) as usize;
    for step in 0..count {
        let pick = (seed.wrapping_mul(2_654_435_761).wrapping_add(step as u32 * 40_503) >> 7) as usize;
        words.push(WORDS[pick % WORDS.len()].to_string());
    }
    let mut first = words[0].clone();
    first[..1].make_ascii_uppercase();
    words[0] = first;
    format!("{} {seed}.", words.join(" "))
}

fn paragraph(seed: u32, sentences: u32) -> String {
    let parts: Vec<String> = (0..sentences).map(|k| sentence(seed.wrapping_add(k * 7919))).collect();
    format!("{}\n\n", parts.join(" "))
}

fn synthetic(seed: u32, atoms: u32) -> String {
    let mut out = format!("---\nmodule: m{seed}\ndeps: [a, b]\ncovers: []\nstatus: draft\n---\n# Module {seed}\n\n");
    for k in 0..atoms {
        match (seed + k) % 4 {
            0 => out.push_str(&format!("## Part {k}\n\n")),
            1 => out.push_str(&format!("- {}\n- {}\n\n", sentence(seed + k), sentence(seed + k + 1))),
            _ => out.push_str(&paragraph(seed.wrapping_add(k * 31), 1 + (k % 4))),
        }
    }
    out
}

fn real_window(file: u16, start: u16, len: u8) -> String {
    let prompts = real_prompts();
    if prompts.is_empty() {
        return synthetic(u32::from(file), 6);
    }
    let source = &prompts[usize::from(file) % prompts.len()];
    let body: Vec<String> = atoms_of(source)
        .into_iter()
        .filter(|atom| atom.key.is_none() && !atom.text.starts_with("---"))
        .map(|atom| atom.text)
        .collect();
    if body.is_empty() {
        return synthetic(u32::from(file), 6);
    }
    let from = usize::from(start) % body.len();
    let to = (from + 1 + usize::from(len)).min(body.len());
    let mut out = String::from("---\nmodule: real\ndeps: [napl_store]\nsatisfies: []\nstatus: live\n---\n");
    for text in &body[from..to] {
        out.push_str(text);
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone)]
struct Edit {
    kind: u8,
    at: u16,
    seed: u32,
}

fn edit_strategy() -> impl Strategy<Value = Edit> {
    (0u8..13, any::<u16>(), any::<u32>()).prop_map(|(kind, at, seed)| Edit { kind, at, seed })
}

fn edit_sentences(atom: &str, edit: &Edit) -> String {
    let mut sentences = sentences_of(atom);
    let trailing: String = {
        let last = sentences.last().cloned().unwrap_or_default();
        last[last.trim_end().len()..].to_string()
    };
    if let Some(last) = sentences.last_mut() {
        let trimmed = last.trim_end().to_string();
        *last = format!("{trimmed} ");
    }
    let at = usize::from(edit.at) % sentences.len().max(1);
    match edit.kind % 3 {
        0 if !sentences.is_empty() => sentences[at] = format!("{} ", sentence(edit.seed)),
        1 => sentences.insert(at, format!("{} ", sentence(edit.seed))),
        _ if sentences.len() > 1 => {
            sentences.remove(at);
        }
        _ => sentences.push(format!("{} ", sentence(edit.seed))),
    }
    let joined = sentences.concat();
    format!("{}{}", joined.trim_end(), if trailing.is_empty() { "\n\n".to_string() } else { trailing })
}

fn edit_frontmatter(lines: &mut [String], edit: &Edit) {
    let item = WORDS[edit.seed as usize % WORDS.len()];
    for line in lines.iter_mut() {
        if edit.kind == 8 && (line.starts_with("deps: [") || line.starts_with("covers: [") || line.starts_with("satisfies: [")) {
            let (key, rest) = line.split_once(": ").unwrap_or_default();
            let inner = rest.trim_end().trim_start_matches('[').trim_end_matches(']');
            let mut items: Vec<String> = inner.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            if let Some(found) = items.iter().position(|s| s == item) {
                items.remove(found);
            } else {
                items.push(item.to_string());
            }
            *line = format!("{key}: [{}]\n", items.join(", "));
            return;
        }
        if edit.kind == 9 && line.starts_with("status: ") {
            *line = format!("status: {item}\n");
            return;
        }
    }
}

fn pooled(seed: u32) -> String {
    paragraph(seed % 3, 1)
}

fn apply(source: &str, edit: &Edit) -> String {
    let atoms = atoms_of(source);
    let mut texts: Vec<String> = atoms.iter().map(|atom| atom.text.clone()).collect();
    let front = atoms.iter().take_while(|atom| atom.text.starts_with("---") || atom.key.is_some()).count();
    if (8..=10).contains(&edit.kind) {
        edit_frontmatter(&mut texts[..front], edit);
        return texts.concat();
    }
    let body = texts.len() - front;
    let at = front + if body == 0 { 0 } else { usize::from(edit.at) % body };
    match edit.kind {
        0..=2 if at < texts.len() && atoms[at].kind == AtomKind::Prose => {
            texts[at] = edit_sentences(&texts[at], edit);
        }
        0..=3 if at < texts.len() => texts[at] = paragraph(edit.seed, 1 + edit.seed % 3),
        4 | 5 => texts.insert(at.min(texts.len()), paragraph(edit.seed, 1 + edit.seed % 2)),
        11 => {
            texts.insert(at.min(texts.len()), pooled(edit.seed));
            texts.insert(at.min(texts.len()), pooled(edit.seed));
        }
        12 => texts.insert(at.min(texts.len()), pooled(edit.seed)),
        6 if at < texts.len() && body > 1 => {
            texts.remove(at);
        }
        _ => texts.push(paragraph(edit.seed, 2)),
    }
    texts.concat()
}

fn regenerate(base: &Option<Generated>, seed: u32) -> Option<Generated> {
    let mut files = base.clone().unwrap_or_default();
    files.insert("src/lib.rs".to_string(), format!("pub fn f() -> u32 {{ {seed} }}\n"));
    Some(files)
}

#[derive(Debug, Clone)]
struct SideEdits {
    module: u8,
    edits: Vec<Edit>,
    regenerate: bool,
}

fn side_strategy() -> impl Strategy<Value = SideEdits> {
    (0u8..3, prop::collection::vec(edit_strategy(), 0..4), prop::bool::weighted(0.15))
        .prop_map(|(module, edits, regenerate)| SideEdits { module, edits, regenerate })
}

fn base_modules(real: bool, file: u16, start: u16, len: u8, seed: u32) -> Modules {
    let mut modules = Modules::new();
    for (index, path) in MODULE_PATHS.iter().enumerate() {
        let source = if real && index == 0 {
            real_window(file, start, len % 24)
        } else {
            synthetic(seed.wrapping_add(index as u32 * 101), 2 + u32::from(len % 6))
        };
        let generated = (index != 2).then(|| {
            let mut files = Generated::new();
            files.insert("src/lib.rs".to_string(), format!("pub fn f() -> u32 {{ {index} }}\n"));
            files
        });
        modules.insert(path.to_string(), ModuleInput { source, generated });
    }
    modules
}

fn edited(base: &Modules, side: &SideEdits) -> Modules {
    let mut out = base.clone();
    let path = MODULE_PATHS[usize::from(side.module) % MODULE_PATHS.len()];
    if let Some(module) = out.get_mut(path) {
        for edit in &side.edits {
            module.source = apply(&module.source, edit);
        }
        if side.regenerate {
            module.generated = regenerate(&module.generated, side.edits.len() as u32 + u32::from(side.module) * 13);
        }
    }
    out
}

fn sentence_set(source: &str) -> BTreeSet<String> {
    atoms_of(source).iter().flat_map(|atom| sentences_of(&atom.text)).collect()
}

fn claims_of(modules: &Modules, pick: u32) -> Vec<Claim> {
    let mut out: Vec<Claim> = Vec::new();
    for (path, module) in modules {
        for (k, text) in sentence_set(&module.source).into_iter().enumerate() {
            if (k as u32 + pick).is_multiple_of(3) {
                out.push(Claim { module: path.clone(), sentence: text, range: format!("src/lib.rs:{}", k % 4) });
            }
        }
    }
    out
}

fn check_case(base: &Modules, ours: &Modules, theirs: &Modules, pick: u32) -> Result<(), TestCaseError> {
    let first = merge_modules(base, ours, theirs);
    let again = merge_modules(base, ours, theirs);
    prop_assert_eq!(&first, &again, "deterministic");
    let mirrored = merge_modules(base, theirs, ours);
    prop_assert_eq!(&first, &mirrored.swapped(), "symmetric");
    prop_assert_eq!(merge_modules(base, ours, ours), Outcome::Merged(ours.clone()), "idempotent: merge(B, O, O) = O");
    prop_assert_eq!(merge_modules(base, ours, base), Outcome::Merged(ours.clone()), "idempotent: merge(B, O, B) = O");
    let ours_claims = claims_of(ours, pick);
    let theirs_claims = claims_of(theirs, pick + 1);
    let claims = merge_claims(first.modules(), &ours_claims, &theirs_claims);
    for claim in &claims.kept {
        let module = first.modules().get(&claim.module);
        prop_assert!(module.is_some_and(|m| sentence_set(&m.source).contains(&claim.sentence)), "safe: kept claim {:?}", claim);
    }
    for claim in &claims.dropped {
        let module = first.modules().get(&claim.module);
        prop_assert!(!module.is_some_and(|m| sentence_set(&m.source).contains(&claim.sentence)), "complete: dropped claim {:?}", claim);
    }
    let union: BTreeSet<&Claim> = ours_claims.iter().chain(theirs_claims.iter()).collect();
    prop_assert_eq!(claims.kept.len() + claims.dropped.len(), union.len(), "the claim union is partitioned");
    Ok(())
}

fn config() -> Config {
    Config {
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        ..Config::default()
    }
}

proptest! {
    #![proptest_config(config())]
    #[test]
    fn merge_is_deterministic_symmetric_idempotent_and_safe(
        real in prop::bool::weighted(0.6),
        file in any::<u16>(),
        start in any::<u16>(),
        len in any::<u8>(),
        seed in any::<u32>(),
        ours_side in side_strategy(),
        theirs_side in side_strategy(),
        pick in 0u32..3,
    ) {
        let base = base_modules(real, file, start, len, seed);
        let ours = edited(&base, &ours_side);
        let theirs = edited(&base, &theirs_side);
        check_case(&base, &ours, &theirs, pick)?;
    }
}

#[test]
fn the_generator_reads_real_prompts() {
    assert!(real_prompts().len() >= 3, "napl's own prompts are the corpus");
}

#[test]
fn a_criss_cross_has_two_bases_and_a_line_has_none() {
    let graph = |node: &str| -> Vec<String> {
        match node {
            "o" => vec!["x".into(), "y".into()],
            "t" => vec!["x".into(), "y".into()],
            "x" | "y" => vec!["r".into()],
            "l" => vec!["r".into()],
            _ => Vec::new(),
        }
    };
    let mut parents = graph;
    assert_eq!(relate("o", "t", &mut parents), Relation::Diverged { bases: vec!["x".into(), "y".into()] });
    assert_eq!(relate("l", "r", &mut parents), Relation::UpToDate);
    assert_eq!(relate("r", "l", &mut parents), Relation::FastForward);
    assert_eq!(relate("x", "l", &mut parents), Relation::Diverged { bases: vec!["r".into()] });
    assert_eq!(relate("q", "z", &mut parents), Relation::Diverged { bases: Vec::new() });
}

fn single(source: &str) -> Modules {
    let mut generated = Generated::new();
    generated.insert("src/lib.rs".to_string(), "pub fn f() {}\n".to_string());
    let mut modules = Modules::new();
    modules.insert(
        "m".to_string(),
        ModuleInput { source: source.to_string(), generated: Some(generated) },
    );
    modules
}

fn merged_source(outcome: &Outcome) -> Option<String> {
    outcome.modules().get("m").map(|module| module.source.clone())
}

fn atom_counts(source: &str) -> BTreeMap<String, usize> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for atom in atoms_of(source) {
        *counts.entry(atom.text).or_default() += 1;
    }
    counts
}

fn pool_paragraph(slot: u8) -> String {
    format!("Pooled paragraph {slot} states one claim.\n\n")
}

#[derive(Debug, Clone)]
struct Insert {
    gap: u8,
    slot: u8,
    copies: u8,
}

fn insert_strategy() -> impl Strategy<Value = Insert> {
    (any::<u8>(), 0u8..3, 1u8..4).prop_map(|(gap, slot, copies)| Insert { gap, slot, copies })
}

fn body_of(source: &str) -> Vec<String> {
    atoms_of(source).into_iter().filter(|atom| atom.region == Region::Body).map(|atom| atom.text).collect()
}

fn open_gaps(source: &str) -> Vec<usize> {
    let body = body_of(source);
    (1..=body.len()).filter(|gap| body[gap - 1].ends_with("\n\n")).collect()
}

fn gap_of(insert: &Insert, gaps: &[usize]) -> usize {
    gaps[usize::from(insert.gap) % gaps.len()]
}

fn with_inserts(source: &str, inserts: &[Insert]) -> String {
    let atoms = atoms_of(source);
    let front: String = atoms.iter().filter(|atom| atom.region == Region::Frontmatter).map(|atom| atom.text.as_str()).collect();
    let body = body_of(source);
    let open = open_gaps(source);
    let mut gaps: Vec<String> = vec![String::new(); body.len() + 1];
    for insert in inserts {
        for _ in 0..insert.copies {
            gaps[gap_of(insert, &open)].push_str(&pool_paragraph(insert.slot));
        }
    }
    let mut out = front;
    for (index, text) in body.iter().enumerate() {
        out.push_str(&gaps[index]);
        out.push_str(text);
    }
    out.push_str(&gaps[body.len()]);
    out
}

fn gap_counts(inserts: &[Insert], open: &[usize]) -> BTreeMap<(usize, u8), usize> {
    let mut counts: BTreeMap<(usize, u8), usize> = BTreeMap::new();
    for insert in inserts {
        *counts.entry((gap_of(insert, open), insert.slot)).or_default() += usize::from(insert.copies);
    }
    counts
}

proptest! {
    #![proptest_config(config())]
    #[test]
    fn each_sides_inserts_survive_and_duplicates_merge_as_a_multiset(
        seed in 0u32..1_000_000,
        atoms in 2u32..7,
        ours_inserts in prop::collection::vec(insert_strategy(), 0..5),
        theirs_inserts in prop::collection::vec(insert_strategy(), 0..5),
    ) {
        let base_source = synthetic(seed, atoms);
        let open = open_gaps(&base_source);
        let (ours_source, theirs_source) = (with_inserts(&base_source, &ours_inserts), with_inserts(&base_source, &theirs_inserts));
        let (base, ours, theirs) = (single(&base_source), single(&ours_source), single(&theirs_source));
        let forward = merge_modules(&base, &ours, &theirs);
        let mirrored = merge_modules(&base, &theirs, &ours);
        prop_assert_eq!(&forward, &mirrored.swapped(), "symmetric");
        prop_assert!(matches!(forward, Outcome::Merged(_)), "inserts alone never conflict");
        let merged = atom_counts(&merged_source(&forward).unwrap_or_default());
        let (base_counts, ours_counts, theirs_counts) = (atom_counts(&base_source), atom_counts(&ours_source), atom_counts(&theirs_source));
        for (text, count) in ours_counts.iter().chain(theirs_counts.iter()) {
            prop_assert!(merged.get(text).copied().unwrap_or(0) >= *count, "survives: {:?}", text);
        }
        for (text, count) in &base_counts {
            prop_assert_eq!(merged.get(text), Some(count), "base atom kept: {:?}", text);
        }
        let (ours_gaps, theirs_gaps) = (gap_counts(&ours_inserts, &open), gap_counts(&theirs_inserts, &open));
        for slot in 0..3u8 {
            let expected: usize = open
                .iter()
                .map(|gap| {
                    let key = (*gap, slot);
                    ours_gaps.get(&key).copied().unwrap_or(0).max(theirs_gaps.get(&key).copied().unwrap_or(0))
                })
                .sum();
            prop_assert_eq!(merged.get(&pool_paragraph(slot)).copied().unwrap_or(0), expected, "multiset union of slot {}", slot);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rewrite {
    Keep,
    First,
    Second,
}

fn rewrite_strategy() -> impl Strategy<Value = Rewrite> {
    prop_oneof![Just(Rewrite::Keep), Just(Rewrite::First), Just(Rewrite::Second)]
}

fn claim_source(rewrites: &[Rewrite]) -> String {
    let mut out = String::from("---\nmodule: m\ndeps: []\n---\n# Claims\n\n");
    for (index, rewrite) in rewrites.iter().enumerate() {
        match rewrite {
            Rewrite::Keep => out.push_str(&format!("Claim {index} holds as the base states it.\n\n")),
            Rewrite::First => out.push_str(&format!("Claim {index} holds as the first rewrite states it.\n\n")),
            Rewrite::Second => out.push_str(&format!("Claim {index} holds as the second rewrite states it.\n\n")),
        }
    }
    out
}

fn conflict_atom(conflict: &Conflict) -> Option<usize> {
    match conflict {
        Conflict::Sentence { atom_index, .. } | Conflict::Atom { atom_index, .. } => Some(*atom_index),
        _ => None,
    }
}

proptest! {
    #![proptest_config(config())]
    #[test]
    fn a_site_conflicts_exactly_when_both_sides_changed_it_differently(
        pairs in prop::collection::vec((rewrite_strategy(), rewrite_strategy()), 1..8),
    ) {
        let keep = vec![Rewrite::Keep; pairs.len()];
        let ours_rewrites: Vec<Rewrite> = pairs.iter().map(|pair| pair.0).collect();
        let theirs_rewrites: Vec<Rewrite> = pairs.iter().map(|pair| pair.1).collect();
        let base_source = claim_source(&keep);
        let front = atoms_of(&base_source).iter().filter(|atom| atom.region == Region::Frontmatter).count();
        let (base, ours, theirs) = (single(&base_source), single(&claim_source(&ours_rewrites)), single(&claim_source(&theirs_rewrites)));
        let forward = merge_modules(&base, &ours, &theirs);
        prop_assert_eq!(&forward, &merge_modules(&base, &theirs, &ours).swapped(), "symmetric");
        let expected_sites: BTreeSet<usize> = pairs
            .iter()
            .enumerate()
            .filter(|(_, (o, t))| o != t && *o != Rewrite::Keep && *t != Rewrite::Keep)
            .map(|(index, _)| front + 1 + index)
            .collect();
        let found: BTreeSet<usize> = forward.conflicts().iter().filter_map(conflict_atom).collect();
        prop_assert_eq!(&found, &expected_sites, "conflicts are exactly the sites both sides changed differently");
        if expected_sites.is_empty() {
            let resolved: Vec<Rewrite> = pairs.iter().map(|(o, t)| if *o == Rewrite::Keep { *t } else { *o }).collect();
            prop_assert_eq!(merged_source(&forward), Some(claim_source(&resolved)), "every one-sided change lands");
        }
    }
}

#[test]
fn a_duplicate_insert_is_kept_in_both_orientations() {
    let base = "---\nmodule: m\ndeps: []\n---\n# Doc\n\nAlpha one.\n\n";
    let with = |inserted: &str| format!("---\nmodule: m\ndeps: []\n---\n# Doc\n\nAlpha one.\n\n{inserted}");
    let (twice, once, other) = (with("Same para.\n\nSame para.\n\n"), with("Same para.\n\n"), with("Other para.\n\n"));
    for (ours, theirs, copies) in [(&twice, &other, 2), (&other, &twice, 2), (&twice, &once, 2), (&once, &twice, 2), (&once, &other, 1)] {
        let (b, o, t) = (single(base), single(ours), single(theirs));
        let forward = merge_modules(&b, &o, &t);
        assert_eq!(forward, merge_modules(&b, &t, &o).swapped(), "symmetric");
        let counts = atom_counts(&merged_source(&forward).unwrap_or_default());
        assert_eq!(counts.get("Same para.\n\n").copied().unwrap_or(0), copies, "{ours:?} against {theirs:?}");
    }
}

#[test]
fn a_one_sided_duplicate_insert_is_kept_whichever_side_made_it() {
    let head = "---\nmodule: m\ndeps: []\n---\n# Doc\n\nAlpha one.\n\n";
    let base = format!("{head}Beta two.\n\n");
    let edited = format!("{head}Beta TWO.\n\n");
    let inserted = format!("{head}Same para.\n\nSame para.\n\nBeta two.\n\n");
    let (b, e, i) = (single(&base), single(&edited), single(&inserted));
    let forward = merge_modules(&b, &e, &i);
    assert_eq!(forward, merge_modules(&b, &i, &e).swapped(), "symmetric");
    let counts = atom_counts(&merged_source(&forward).unwrap_or_default());
    assert_eq!(counts.get("Same para.\n\n"), Some(&2));
    assert_eq!(counts.get("Beta TWO.\n\n"), Some(&1));
}
