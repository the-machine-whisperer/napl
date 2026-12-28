use std::collections::BTreeSet;
use std::path::Path;

use napl_store::store_hash::ObjectKind;
use serde_json::{json, Value};

use super::diff::touched;
use crate::disk;
use crate::drift::{cut_to_diff, repository_prefix};
use crate::error::Result;
use crate::kinds::{self, ModuleKind};
use crate::source::SourceModule;
use crate::store_view::get_json;
use crate::verdicts::{self, Judged};
use crate::workspace::{discover_sources, read_listed};

const UNCOVERED: &str = "uncovered-change";
const STALE: &str = "stale-ref";

struct Span {
    sentence: String,
    path: String,
    first: u32,
    last: u32,
}

impl Span {
    fn probe(&self, at: usize) -> Value {
        json!({"type": UNCOVERED, "path": self.path, "lines": [self.first, self.last], "span": at})
    }

    fn gaps(&self, at: usize) -> impl Iterator<Item = Value> + '_ {
        (self.first..self.last).map(move |line| {
            json!({"type": UNCOVERED, "path": self.path, "lines": [line, line], "deleted": 1, "span": at})
        })
    }

    fn borders(&self, finding: &Value) -> bool {
        let line = |at: usize| finding["lines"][at].as_u64();
        finding["type"] == UNCOVERED
            && finding["path"] == self.path.as_str()
            && line(0).is_some_and(|first| first <= u64::from(self.last) + 1)
            && line(1).is_some_and(|last| last + 1 >= u64::from(self.first))
    }
}

fn recorded(workspace: &Path) -> BTreeSet<String> {
    let store = disk::open(workspace);
    verdicts::roots(&store)
        .iter()
        .filter_map(|name| get_json(&store, name, ObjectKind::Verdict).ok())
        .filter_map(|verdict| verdict["sentence"].as_str().map(str::to_string))
        .collect()
}

fn prompt_spans(workspace: &Path, sources: &[SourceModule]) -> Result<Vec<Span>> {
    let mut spans = Vec::new();
    for source in sources {
        let Some(text) = read_listed(&workspace.join(&source.path))? else {
            continue;
        };
        spans.extend(
            kinds::statements(&source.path, &text)?
                .into_iter()
                .map(|statement| Span {
                    sentence: format!("{}#{}", source.module, statement.reference),
                    path: source.path.clone(),
                    first: statement.lines.0,
                    last: statement.lines.1,
                }),
        );
    }
    Ok(spans)
}

fn code_spans(judged: &[Judged]) -> Vec<Span> {
    judged
        .iter()
        .flat_map(|one| {
            one.code.iter().map(|range| Span {
                sentence: one.sentence.clone(),
                path: range.path.clone(),
                first: range.first,
                last: range.last,
            })
        })
        .collect()
}

fn reached(
    workspace: &Path,
    diff: &str,
    findings: &[Value],
    prompts: &[Span],
    code: &[Span],
) -> BTreeSet<String> {
    let spans: Vec<&Span> = prompts.iter().chain(code).collect();
    let probes: Vec<Value> = spans
        .iter()
        .enumerate()
        .map(|(at, span)| span.probe(at))
        .chain(
            prompts
                .iter()
                .enumerate()
                .flat_map(|(at, span)| span.gaps(at)),
        )
        .collect();
    let changed = touched(diff, &repository_prefix(workspace)).paths;
    let current: BTreeSet<&str> = prompts.iter().map(|span| span.sentence.as_str()).collect();
    let cut = cut_to_diff(workspace, probes, diff)
        .into_iter()
        .filter_map(|probe| {
            Some(
                spans
                    .get(probe["span"].as_u64()? as usize)?
                    .sentence
                    .clone(),
            )
        });
    let beside = code
        .iter()
        .filter(|span| findings.iter().any(|finding| span.borders(finding)))
        .map(|span| span.sentence.clone());
    let lost = findings
        .iter()
        .filter(|finding| {
            finding["type"] == STALE
                && finding["path"]
                    .as_str()
                    .is_some_and(|path| changed.contains(path))
        })
        .filter_map(|finding| finding["sentence"].as_str())
        .filter(|sentence| current.contains(sentence))
        .map(str::to_string);
    cut.chain(beside).chain(lost).collect()
}

fn in_question(
    workspace: &Path,
    findings: &[Value],
    diff: Option<&str>,
) -> Result<BTreeSet<String>> {
    let sources: Vec<SourceModule> = discover_sources(workspace)?
        .into_iter()
        .filter(|source| source.kind != ModuleKind::Spec)
        .collect();
    let prompts = prompt_spans(workspace, &sources)?;
    let Some(diff) = diff else {
        return Ok(prompts.into_iter().map(|span| span.sentence).collect());
    };
    let modules = sources.into_iter().map(|source| source.module).collect();
    let code = code_spans(&verdicts::sentences(workspace, Some(&modules))?);
    Ok(reached(workspace, diff, findings, &prompts, &code))
}

pub fn judge(workspace: &Path, findings: &[Value], diff: Option<&str>) -> Result<Value> {
    let off = json!("off");
    let recorded = recorded(workspace);
    if recorded.is_empty() {
        return Ok(off);
    }
    let asked = in_question(workspace, findings, diff)?;
    if asked.is_disjoint(&recorded) {
        return Ok(off);
    }
    let standing = verdicts::standing(workspace)?;
    let held: Vec<_> = standing
        .iter()
        .filter(|one| asked.contains(&one.judged.sentence))
        .collect();
    Ok(json!({
        "stand": held.len(),
        "wait": held.iter().filter(|one| one.is_awaiting()).count(),
        "missing": asked.len() - held.len(),
    }))
}
