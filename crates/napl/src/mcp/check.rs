use std::path::Path;

use serde_json::{json, Value};

use super::common::{
    answered_or_refused, covers, delimit, failed, members, root, scope, scope_schema, strings,
    usage, Scope,
};
use super::state::discover;
use crate::amend::Refusal;
use crate::drift;
use crate::source::SourceModule;
use crate::verdicts::{self, Standing, CONSISTENT};

const LEVELS: [&str; 2] = ["d0", "d1"];

fn levels(value: Option<&Value>) -> Result<Vec<String>, Refusal> {
    let Some(levels) = strings(value, "levels")? else {
        return Ok(LEVELS.iter().map(|level| level.to_string()).collect());
    };
    if levels.is_empty() || levels.iter().any(|level| !LEVELS.contains(&level.as_str())) {
        return Err(usage("levels", "levels lists d0, d1 or both"));
    }
    Ok(levels)
}

fn in_scope(workspace: &Path, finding: &Value, scope: &Scope, sources: &[SourceModule]) -> bool {
    let module = finding["module"].as_str().unwrap_or_default();
    if !scope.module(module) {
        return false;
    }
    match (finding["path"].as_str(), &scope.paths) {
        (_, None) => true,
        (Some(path), Some(_)) => scope.path(path),
        (None, Some(paths)) => sources
            .iter()
            .find(|source| source.module == module)
            .is_some_and(|source| paths.iter().any(|path| covers(workspace, source, path))),
    }
}

fn named(judge: &Value) -> Value {
    let mut judge = judge.clone();
    for value in judge
        .as_object_mut()
        .into_iter()
        .flat_map(|members| members.values_mut())
    {
        delimit(value);
    }
    judge
}

pub fn disagreement(one: &Standing) -> Value {
    json!({
        "sentence": one.judged.sentence,
        "module": one.judged.module,
        "verdict": one.verdict,
        "judge": named(&one.judge),
        "direction": one.direction,
    })
}

pub fn disagreements(workspace: &Path, scope: &Scope) -> Result<Vec<Value>, Refusal> {
    Ok(verdicts::standing(workspace)
        .map_err(|err| failed("workspace", err))?
        .iter()
        .filter(|one| one.verdict != CONSISTENT)
        .filter(|one| scope.module(&one.judged.module))
        .filter(|one| {
            scope.paths.is_none() || one.judged.code.iter().any(|range| scope.path(&range.path))
        })
        .map(disagreement)
        .collect())
}

pub fn napl_check(workspace: Option<&Path>, arguments: &Value) -> Result<Value, Refusal> {
    let map = members(arguments, "napl_check", &["scope", "levels"])?;
    let levels = levels(map.get("levels"))?;
    let workspace = root(workspace)?;
    let sources = discover(workspace)?;
    let scope = scope(map.get("scope"), &sources)?;
    let report = drift::report(workspace).map_err(|err| failed("workspace", err))?;
    let findings: Vec<Value> = report["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|finding| {
            levels
                .iter()
                .any(|level| finding["level"] == level.as_str())
        })
        .filter(|finding| in_scope(workspace, finding, &scope, &sources))
        .cloned()
        .collect();
    Ok(json!({
        "head": report["head"],
        "findings": findings,
        "verdicts": disagreements(workspace, &scope)?,
    }))
}

pub fn verdict_schema() -> Value {
    json!({
        "type": "object",
        "required": ["sentence", "module", "verdict", "judge", "direction"],
        "properties": {
            "sentence": {"type": "string"},
            "module": {"type": "string"},
            "verdict": {"enum": verdicts::VERDICTS},
            "judge": {"type": "object"},
            "direction": {"type": ["string", "null"]},
        },
    })
}

pub fn definition() -> Value {
    json!({
        "name": "napl_check",
        "title": "Check drift between requirements and code",
        "description": "Report the deterministic drift findings (d0 bytes, d1 references), and the standing semantic verdicts that disagree with the code. A finding never says which side is wrong: a person decides that.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {"scope": scope_schema(), "levels": {"type": "array", "items": {"enum": LEVELS}, "minItems": 1}},
        },
        "outputSchema": answered_or_refused(json!({
            "type": "object",
            "required": ["head", "findings", "verdicts"],
            "properties": {
                "head": {"type": ["string", "null"]},
                "findings": {"type": "array", "items": {
                    "type": "object",
                    "required": ["id", "level", "type", "module"],
                    "properties": {
                        "id": {"type": "string"},
                        "level": {"enum": LEVELS},
                        "type": {"enum": ["byte", "stale-ref", "orphan-sentence", "uncovered-change", "satisfies-stale"]},
                        "module": {"type": "string"},
                        "sentence": {"type": "string"},
                        "path": {"type": "string"},
                        "lines": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
                        "deleted": {"type": "integer", "minimum": 1},
                    },
                }},
                "verdicts": {"type": "array", "items": verdict_schema()},
            },
        })),
    })
}
