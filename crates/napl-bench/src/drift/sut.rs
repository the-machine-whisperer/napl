use crate::drift::anchor::{anchor_of, range_of, text, Anchor, Range};
use crate::drift::corpus::{Case, Kind};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reanchorer {
    Oracle,
    Null,
    External(String),
}

#[derive(Debug, Default)]
pub struct Answer {
    pub anchors: HashMap<String, Anchor>,
    pub uncovered: Vec<Range>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Absent(String),
    Broken(String),
}

pub fn choose(spec: &str) -> Reanchorer {
    match spec {
        "oracle" => Reanchorer::Oracle,
        "null" => Reanchorer::Null,
        other => Reanchorer::External(other.to_string()),
    }
}

impl Reanchorer {
    pub fn program(&self) -> Option<String> {
        match self {
            Reanchorer::External(command) => command.split_whitespace().next().map(str::to_string),
            _ => None,
        }
    }
}

pub fn request(case: &Case, before: &Path, after: &Path) -> Value {
    let claims: Vec<Value> = case
        .claims
        .iter()
        .map(|claim| json!({"id": claim.id, "file": claim.file, "start": claim.start, "end": claim.end}))
        .collect();
    json!({
        "v": 1,
        "op": "reanchor",
        "case": case.id,
        "kind": if case.kind == Kind::Chain { "chain" } else { "commit" },
        "repo": case.repo,
        "base": case.base,
        "head": case.head,
        "via": case.via,
        "before": before.display().to_string(),
        "after": after.display().to_string(),
        "claims": claims,
    })
}

pub fn parse_answer(case: &Case, output: &str) -> Result<Answer, String> {
    let line = output
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or("the command printed nothing")?;
    let reply: Value = serde_json::from_str(line)
        .map_err(|error| format!("the last line is not JSON: {error}"))?;
    let rows = reply
        .get("claims")
        .and_then(Value::as_array)
        .ok_or("the reply has no `claims` array")?;
    let mut anchors = HashMap::new();
    for row in rows {
        let id = text(row, "id")?;
        if !case.claims.iter().any(|claim| claim.id == id) {
            return Err(format!(
                "the reply names the claim {id}, which is not in the case"
            ));
        }
        if anchors.insert(id.clone(), anchor_of(row)?).is_some() {
            return Err(format!("the reply answers the claim {id} twice"));
        }
    }
    let uncovered = match reply.get("uncovered") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(rows)) => rows
            .iter()
            .map(range_of)
            .collect::<Result<Vec<Range>, String>>()?,
        Some(_) => return Err("`uncovered` is not an array".to_string()),
    };
    Ok(Answer { anchors, uncovered })
}

pub fn ask(command: &str, case: &Case, request: &Value) -> Result<Answer, Failure> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| Failure::Absent(format!("cannot start `{command}`: {error}")))?;
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(format!("{request}\n").as_bytes()),
        None => Ok(()),
    };
    let output = child
        .wait_with_output()
        .map_err(|error| Failure::Broken(format!("cannot read the reply: {error}")))?;
    match output.status.code() {
        Some(126) | Some(127) => Err(Failure::Absent(format!("`{command}` cannot be run"))),
        Some(0) => {
            written
                .map_err(|error| Failure::Broken(format!("cannot write the request: {error}")))?;
            parse_answer(case, &String::from_utf8_lossy(&output.stdout)).map_err(Failure::Broken)
        }
        other => Err(Failure::Broken(format!(
            "`{command}` exited with {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::corpus::Claim;
    use std::path::PathBuf;

    fn case_with(ids: &[&str]) -> Case {
        Case {
            id: "commit-abc".to_string(),
            kind: Kind::Commit,
            repo: "r".to_string(),
            base: "p".to_string(),
            head: "c".to_string(),
            via: vec!["c".to_string()],
            claims: ids
                .iter()
                .map(|id| Claim {
                    id: (*id).to_string(),
                    repo: "r".to_string(),
                    commit: "c".to_string(),
                    file: "x.rs".to_string(),
                    start: 1,
                    end: 2,
                    chain: None,
                })
                .collect(),
            format_only: false,
        }
    }

    #[test]
    fn the_reserved_names_are_the_built_ins() {
        assert_eq!(choose("oracle"), Reanchorer::Oracle);
        assert_eq!(choose("null"), Reanchorer::Null);
        assert_eq!(
            choose("node tool.ts --fast"),
            Reanchorer::External("node tool.ts --fast".to_string())
        );
        assert_eq!(
            choose("node tool.ts --fast").program(),
            Some("node".to_string())
        );
        assert_eq!(Reanchorer::Oracle.program(), None);
    }

    #[test]
    fn the_request_carries_the_claims_and_both_trees() {
        let value = request(
            &case_with(&["a", "b"]),
            &PathBuf::from("/w/before"),
            &PathBuf::from("/w/after"),
        );
        assert_eq!(value["op"], "reanchor");
        assert_eq!(value["before"], "/w/before");
        assert_eq!(value["claims"].as_array().unwrap().len(), 2);
        assert_eq!(value["claims"][1]["id"], "b");
        assert_eq!(value["kind"], "commit");
    }

    #[test]
    fn a_reply_parses_from_its_last_line() {
        let case = case_with(&["a", "b"]);
        let output = "progress noise\n{\"claims\":[{\"id\":\"a\",\"file\":\"y.rs\",\"start\":3,\"end\":4},{\"id\":\"b\",\"deleted\":true}],\"uncovered\":[{\"file\":\"y.rs\",\"start\":7,\"end\":8}]}\n";
        let answer = parse_answer(&case, output).unwrap();
        assert_eq!(answer.anchors.len(), 2);
        assert_eq!(answer.anchors["b"], Anchor::Lost);
        assert_eq!(answer.uncovered.len(), 1);
        assert_eq!(answer.uncovered[0].start, 7);
    }

    #[test]
    fn a_reply_without_uncovered_reports_none() {
        let case = case_with(&["a"]);
        let answer = parse_answer(&case, "{\"claims\":[]}\n").unwrap();
        assert!(answer.anchors.is_empty());
        assert!(answer.uncovered.is_empty());
    }

    #[test]
    fn a_bad_reply_is_named() {
        let case = case_with(&["a"]);
        assert!(parse_answer(&case, "").is_err());
        assert!(parse_answer(&case, "not json\n").is_err());
        assert!(parse_answer(&case, "{\"nope\":1}\n").is_err());
        assert!(parse_answer(&case, "{\"claims\":[{\"id\":\"zz\",\"deleted\":true}]}\n").is_err());
        let twice =
            "{\"claims\":[{\"id\":\"a\",\"deleted\":true},{\"id\":\"a\",\"deleted\":true}]}\n";
        assert!(parse_answer(&case, twice).is_err());
        assert!(parse_answer(&case, "{\"claims\":[],\"uncovered\":3}\n").is_err());
    }

    #[test]
    fn a_command_that_replies_is_asked_through_sh() {
        let case = case_with(&["a"]);
        let command =
            "cat >/dev/null; printf '%s\\n' '{\"claims\":[{\"id\":\"a\",\"deleted\":true}]}'";
        let answer = ask(command, &case, &json!({"v": 1})).unwrap();
        assert_eq!(answer.anchors["a"], Anchor::Lost);
    }

    #[test]
    fn a_missing_program_is_absent_and_a_crash_is_broken() {
        let case = case_with(&["a"]);
        let absent = ask("/nonexistent/napl-reanchor-tool", &case, &json!({})).unwrap_err();
        assert!(matches!(absent, Failure::Absent(_)), "{absent:?}");
        let broken = ask("cat >/dev/null; exit 4", &case, &json!({})).unwrap_err();
        assert!(matches!(broken, Failure::Broken(_)), "{broken:?}");
        let garbled = ask("cat >/dev/null; echo hello", &case, &json!({})).unwrap_err();
        assert!(matches!(garbled, Failure::Broken(_)), "{garbled:?}");
    }
}
