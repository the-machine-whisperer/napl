//! Lint diagnosis: proposals with cascade previews, never edits.
//!
//! Two of the three analyses are diagnosis only. The third — an unreferenced
//! declared dependency — is the one class of finding whose repair is complete,
//! deterministic, and mapping-safe, so it is the only one `--fix` may apply, and
//! even then only through the guarded commit path.
//!
//! The unreachable-module analysis refuses to run without an explicit `roots`
//! declaration. Guessing the roots would make "this module is dead" a statement
//! about the guess rather than about the workspace.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::graph::{dependents_of, reachable_from, Graph};

/// Whether the unreachable-module analysis ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Analysis {
    Performed,
    /// No `roots:` declaration exists, so the analysis is refused.
    Refused,
}

/// One lint finding. Every finding is a proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// A module no declared root reaches.
    UnreachableModule {
        module: String,
        /// What else would fall out of the graph if this module were removed.
        cascade: Vec<String>,
    },
    /// A recorded surface entry no dependent names.
    UnconsumedSurfaceEntry { module: String, path: String },
    /// A module whose current `inputKey` differs from its committed one.
    StaleModule { module: String },
    /// A declared dependency whose surface the module never names.
    UnusedDependency { module: String, dep: String },
    /// A covers glob of an anchored module that matches no file.
    CoversNothing { module: String, glob: String },
    /// Two anchored modules whose covers match the same files.
    OverlappingCovers {
        module: String,
        with: String,
        paths: Vec<String>,
    },
}

/// The result of a lint pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintReport {
    pub unreachable_analysis: Analysis,
    pub findings: Vec<Finding>,
}

/// Everything the lint pass reads, all of it supplied by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintInput {
    /// The declared reachability roots, `None` when no source declares any.
    pub roots: Option<Vec<String>>,
    /// Each module's committed `inputKey`, absent when it has never committed.
    pub committed_input_keys: BTreeMap<String, Option<String>>,
    /// Each module's `inputKey` as recomputed now.
    pub current_input_keys: BTreeMap<String, String>,
    /// The identifiers each module's committed output names.
    pub referenced_names: BTreeMap<String, BTreeSet<String>>,
    /// The leaf names each module's recorded surface exposes.
    pub surface_names: BTreeMap<String, BTreeSet<String>>,
}

/// Run every analysis over a graph.
pub fn lint(graph: &Graph, input: &LintInput) -> LintReport {
    let mut findings: Vec<Finding> = Vec::new();

    let analysis = match &input.roots {
        None => Analysis::Refused,
        Some(roots) => {
            let live = reachable_from(graph, roots);
            for module in graph.keys() {
                if !live.contains(module) {
                    findings.push(Finding::UnreachableModule {
                        module: module.clone(),
                        cascade: cascade_preview(graph, module, &live),
                    });
                }
            }
            Analysis::Performed
        }
    };

    for (module, current) in &input.current_input_keys {
        let committed = input
            .committed_input_keys
            .get(module)
            .and_then(Option::as_deref);
        if committed != Some(current.as_str()) {
            findings.push(Finding::StaleModule {
                module: module.clone(),
            });
        }
    }

    for (module, declared) in graph {
        let names = input
            .referenced_names
            .get(module)
            .cloned()
            .unwrap_or_default();
        for dep in &declared.deps {
            let exposed = input.surface_names.get(dep).cloned().unwrap_or_default();
            if !exposed.is_empty() && exposed.is_disjoint(&names) {
                findings.push(Finding::UnusedDependency {
                    module: module.clone(),
                    dep: dep.clone(),
                });
            }
        }
    }

    for (module, exposed) in &input.surface_names {
        let consumers = dependents_of(graph, module);
        for name in exposed {
            let consumed = consumers.iter().any(|consumer| {
                input
                    .referenced_names
                    .get(consumer)
                    .is_some_and(|names| names.contains(name))
            });
            if !consumed {
                findings.push(Finding::UnconsumedSurfaceEntry {
                    module: module.clone(),
                    path: name.clone(),
                });
            }
        }
    }

    findings.sort_by_key(finding_sort_key);
    LintReport {
        unreachable_analysis: analysis,
        findings,
    }
}

/// Add the covers warnings to a report, keeping its one order.
///
/// They come from the working tree rather than the graph, because an anchored
/// module is in no graph.
pub fn with_covers(mut report: LintReport, findings: Vec<Finding>) -> LintReport {
    report.findings.extend(findings);
    report.findings.sort_by_key(finding_sort_key);
    report
}

/// The modules that would also leave the graph if `module` were removed.
fn cascade_preview(graph: &Graph, module: &str, live: &BTreeSet<String>) -> Vec<String> {
    let mut out: Vec<String> = dependents_of(graph, module)
        .into_iter()
        .filter(|name| !live.contains(name))
        .collect();
    out.sort();
    out
}

fn finding_sort_key(finding: &Finding) -> (u8, String, String) {
    match finding {
        Finding::UnreachableModule { module, .. } => (0, module.clone(), String::new()),
        Finding::StaleModule { module } => (1, module.clone(), String::new()),
        Finding::UnusedDependency { module, dep } => (2, module.clone(), dep.clone()),
        Finding::UnconsumedSurfaceEntry { module, path } => (3, module.clone(), path.clone()),
        Finding::CoversNothing { module, glob } => (4, module.clone(), glob.clone()),
        Finding::OverlappingCovers { module, with, .. } => (5, module.clone(), with.clone()),
    }
}

/// True when a finding's repair is complete, deterministic, and mapping-safe.
///
/// Only these reach `napl lint --fix`, and the fix rewrites the `deps:` value in
/// place: it edits one line and removes none.
pub fn is_auto_fixable(finding: &Finding) -> bool {
    matches!(finding, Finding::UnusedDependency { .. })
}

/// True for the warnings an anchored module's covers earn.
pub fn is_covers_warning(finding: &Finding) -> bool {
    matches!(
        finding,
        Finding::CoversNothing { .. } | Finding::OverlappingCovers { .. }
    )
}

/// The scope word the graph analyses answer under.
///
/// Every lint payload names the scope it judged, because `napl lint` asks two
/// different questions of one workspace: reachability and staleness over the
/// module graph, and syntax over the target's source files. An empty findings
/// list under one scope says nothing at all about the other, and a payload that
/// did not name its scope would invite exactly that misreading.
pub const GRAPH_SCOPE: &str = "graph";

/// The canonical JSON body of a lint report.
pub fn lint_json(report: &LintReport) -> Value {
    let findings: Vec<Value> = report.findings.iter().map(finding_json).collect();
    json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "findings": findings,
        "scope": GRAPH_SCOPE,
        "unreachableAnalysis": match report.unreachable_analysis {
            Analysis::Performed => "performed",
            Analysis::Refused => "refused",
        },
    })
}

/// The declaration that would satisfy the missing prerequisite, stated exactly.
pub const ROOTS_DECLARATION: &str =
    "roots: [<module-name>, ...] in the frontmatter of a prompt in this workspace";

/// The canonical JSON body of a lint refusal.
///
/// With no declared roots the unreachable-module analysis cannot run, and
/// running the rest under exit 0 would report an empty findings list that reads
/// as "nothing is wrong" when the truth is "nothing was checked". The refusal is
/// loud instead: it names the missing prerequisite and the exact declaration
/// that would satisfy it, carries no `findings` field at all, and exits with the
/// pinned usage code.
pub fn refusal_json(source_scan: Value) -> Value {
    json!({
        "contractVersion": crate::version::CONTRACT_VERSION,
        "declaration": ROOTS_DECLARATION,
        "detail": "napl lint cannot judge reachability without declared roots: \
                   \"unreachable\" would describe the guess, not the workspace",
        "exitCode": 2,
        "missing": "roots",
        "outcome": "usage",
        "scope": GRAPH_SCOPE,
        "sourceSyntax": source_scan,
        "unreachableAnalysis": "refused",
    })
}

/// The canonical JSON body of one finding, including its cascade preview.
pub fn finding_json(finding: &Finding) -> Value {
    match finding {
        Finding::UnreachableModule { module, cascade } => json!({
            "autoFixable": false,
            "cascade": cascade,
            "kind": "unreachable-module",
            "module": module,
            "proposal": format!("remove the unreachable module {module:?}"),
        }),
        Finding::UnconsumedSurfaceEntry { module, path } => json!({
            "autoFixable": false,
            "cascade": Vec::<String>::new(),
            "kind": "unconsumed-surface-entry",
            "module": module,
            "path": path,
            "proposal": format!("no dependent names {path:?}; diagnosis only"),
        }),
        Finding::StaleModule { module } => json!({
            "autoFixable": false,
            "cascade": Vec::<String>::new(),
            "kind": "stale-module",
            "module": module,
            "proposal": format!("regenerate {module:?}: its inputKey has moved"),
        }),
        Finding::UnusedDependency { module, dep } => json!({
            "autoFixable": true,
            "cascade": Vec::<String>::new(),
            "dep": dep,
            "kind": "unused-dependency",
            "module": module,
            "proposal": format!("drop the unreferenced dependency {dep:?} from {module:?}"),
        }),
        Finding::CoversNothing { module, glob } => json!({
            "autoFixable": false,
            "cascade": Vec::<String>::new(),
            "glob": glob,
            "kind": "covers-match-nothing",
            "module": module,
            "proposal": format!("fix or drop the covers glob {glob:?} of {module:?}: it matches no file"),
            "severity": "warning",
        }),
        Finding::OverlappingCovers {
            module,
            with,
            paths,
        } => json!({
            "autoFixable": false,
            "cascade": Vec::<String>::new(),
            "kind": "overlapping-covers",
            "module": module,
            "paths": paths,
            "proposal": format!("{module:?} and {with:?} cover the same files; narrow one so each file has one describing module"),
            "severity": "warning",
            "with": with,
        }),
    }
}
