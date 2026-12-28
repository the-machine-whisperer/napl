use std::path::Path;

use serde_json::{json, Value};

use crate::disk;
use crate::drift::{cut_to_diff, report};
use crate::error::Result;
use crate::porcelain::fsck_store;
use crate::review::{Governing, FINDINGS_EXIT};
use crate::store_view::ObjectSource as _;

const INFORMATIONAL: &str = "d0";

pub fn drift(workspace: &Path, governing: &Governing, diff: Option<&str>) -> Result<(Value, i32)> {
    let mut findings = report(workspace)?["findings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(diff) = diff {
        findings = cut_to_diff(workspace, findings, diff);
    }
    let judge = super::judge::judge(workspace, &findings, diff)?;
    let verdicts = crate::verdicts::awaiting_direction(workspace)?;
    let warned = !verdicts.is_empty()
        || findings
            .iter()
            .any(|finding| finding["level"] != INFORMATIONAL);
    let blocks = governing.effective["drift"]["ci"].as_str() == Some("block");
    let conclusion = match (warned, blocks) {
        (false, _) => "success",
        (true, false) => "warning",
        (true, true) => "failure",
    };
    let failing = conclusion == "failure";
    Ok((
        json!({
            "v": 1,
            "outcome": if failing { "findings" } else { "success" },
            "conclusion": conclusion,
            "policy": governing.read(),
            "findings": findings,
            "verdicts": verdicts,
            "judge": judge,
        }),
        if failing { FINDINGS_EXIT } else { 0 },
    ))
}

pub fn land(workspace: &Path) -> Result<(Value, i32)> {
    let head = disk::open(workspace).head()?;
    let (healthy, report) = fsck_store(workspace)?;
    Ok((
        json!({
            "v": 1,
            "outcome": if healthy { "success" } else { "findings" },
            "head": head,
            "findings": report["findings"],
        }),
        if healthy { 0 } else { FINDINGS_EXIT },
    ))
}
