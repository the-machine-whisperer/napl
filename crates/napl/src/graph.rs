//! Discovery's product: the target-restricted dependency graph and its waves.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::{error, OutcomeCode, Result};
use crate::kinds::ModuleKind;
use crate::source::SourceModule;
use crate::target::TargetDef;

/// The modules that declare a target, keyed by module name.
pub type Graph = BTreeMap<String, SourceModule>;

/// Reject a source set whose modules collide, returning them keyed by name.
///
/// Filesystem enumeration order never reaches this function's output: the map is
/// keyed and therefore sorted, and a duplicate is a loud failure rather than a
/// last-writer-wins.
pub fn index_sources(sources: &[SourceModule]) -> Result<BTreeMap<String, SourceModule>> {
    let mut out: BTreeMap<String, SourceModule> = BTreeMap::new();
    for source in sources {
        if let Some(prior) = out.insert(source.module.clone(), source.clone()) {
            return Err(error(
                OutcomeCode::MappingIntegrity,
                format!(
                    "module {:?} is declared by both {} and {}",
                    source.module, prior.path, source.path
                ),
            ));
        }
    }
    Ok(out)
}

/// Build the target-restricted dependency graph.
///
/// An anchored or a spec module declares no target, so it is in no graph, and a
/// generated module that depends on one is told why.
pub fn build_graph(sources: &[SourceModule], target: &TargetDef) -> Result<Graph> {
    let indexed = index_sources(sources)?;
    let described: BTreeMap<String, ModuleKind> = indexed
        .iter()
        .filter(|(_, source)| source.kind != ModuleKind::Generated)
        .map(|(module, source)| (module.clone(), source.kind))
        .collect();
    let graph: Graph = indexed
        .into_iter()
        .filter(|(_, source)| source.targets.iter().any(|t| t == &target.name))
        .collect();
    for source in graph.values() {
        for dep in &source.deps {
            if let Some(kind) = described.get(dep) {
                return Err(error(
                    OutcomeCode::MappingIntegrity,
                    format!(
                        "module {:?} depends on {dep:?}, which is a module of `kind: {}` and has no generated surface to depend on",
                        source.module,
                        kind.as_str()
                    ),
                ));
            }
            if !graph.contains_key(dep) {
                return Err(error(
                    OutcomeCode::MappingIntegrity,
                    format!(
                        "module {:?} depends on {dep:?}, which does not declare target {:?}",
                        source.module, target.name
                    ),
                ));
            }
        }
    }
    Ok(graph)
}

/// Assign each module a dependency level; error on a cycle.
pub fn topological_levels(graph: &Graph) -> Result<BTreeMap<String, usize>> {
    let mut levels: BTreeMap<String, usize> = BTreeMap::new();
    let mut remaining: BTreeSet<String> = graph.keys().cloned().collect();
    while !remaining.is_empty() {
        let ready: Vec<String> = remaining
            .iter()
            .filter(|module| {
                graph[*module]
                    .deps
                    .iter()
                    .all(|dep| levels.contains_key(dep))
            })
            .cloned()
            .collect();
        if ready.is_empty() {
            let cycle: Vec<String> = remaining.iter().cloned().collect();
            return Err(error(
                OutcomeCode::MappingIntegrity,
                format!("dependency cycle among {cycle:?}"),
            ));
        }
        for module in ready {
            let level = graph[&module]
                .deps
                .iter()
                .map(|dep| levels[dep] + 1)
                .max()
                .unwrap_or(0);
            levels.insert(module.clone(), level);
            remaining.remove(&module);
        }
    }
    Ok(levels)
}

/// The modules that depend on `module`, directly or transitively.
pub fn dependents_of(graph: &Graph, module: &str) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    loop {
        let grown: BTreeSet<String> = graph
            .iter()
            .filter(|(name, source)| {
                !out.contains(*name)
                    && source
                        .deps
                        .iter()
                        .any(|dep| dep == module || out.contains(dep))
            })
            .map(|(name, _)| name.clone())
            .collect();
        if grown.is_empty() {
            return out;
        }
        out.extend(grown);
    }
}

/// The modules reachable from a declared root set, roots included.
pub fn reachable_from(graph: &Graph, roots: &[String]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = roots.to_vec();
    while let Some(module) = queue.pop() {
        if !graph.contains_key(&module) || !out.insert(module.clone()) {
            continue;
        }
        queue.extend(graph[&module].deps.iter().cloned());
    }
    out
}

/// The changed frontier: modules whose `inputKey` moved, plus their dependents.
pub fn changed_frontier(
    graph: &Graph,
    committed_input_keys: &BTreeMap<String, Option<String>>,
    input_keys: &BTreeMap<String, String>,
    only_module: Option<&str>,
) -> Result<Vec<String>> {
    if let Some(module) = only_module {
        if !graph.contains_key(module) {
            return Err(error(
                OutcomeCode::MappingIntegrity,
                format!("module {module:?} is not in the graph for this target"),
            ));
        }
        return Ok(vec![module.to_string()]);
    }
    let mut frontier: BTreeSet<String> = graph
        .keys()
        .filter(|module| {
            committed_input_keys.get(*module).and_then(Option::as_deref)
                != Some(input_keys[*module].as_str())
        })
        .cloned()
        .collect();
    loop {
        let grown: BTreeSet<String> = graph
            .iter()
            .filter(|(module, source)| {
                !frontier.contains(*module) && source.deps.iter().any(|dep| frontier.contains(dep))
            })
            .map(|(module, _)| module.clone())
            .collect();
        if grown.is_empty() {
            break;
        }
        frontier.extend(grown);
    }
    Ok(frontier.into_iter().collect())
}
