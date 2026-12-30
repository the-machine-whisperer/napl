use std::collections::{BTreeMap, BTreeSet};

use hyper::Method;
use serde_json::{json, Value};

use crate::auth::Session;
use crate::http::{json_payload, Answer, Payload, Tried, TRIES};
use crate::objects::{parse, sha256_hex, Object};
use crate::outcome::{unavailable, Failure, Result, EXIT_REFUSED, EXIT_RESOURCE_LIMIT};
use crate::records::Records;

pub const MAX_NAMES: usize = 10_000;

pub struct Remote<'a> {
    pub session: &'a Session<'a>,
    pub project: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Moved,
    Conflict { current: Option<String> },
}

pub fn missing_body(names: &[String]) -> Payload {
    json_payload(json!({"v": 1, "names": names}).to_string().into_bytes())
}

pub fn cas_body(
    expected: Option<&str>,
    next: Option<&str>,
    closure: &[String],
    promised: &[String],
    decisions: &[String],
    reason: &str,
    records: Option<&Records>,
) -> Payload {
    let mut body = json!({
        "v": 1,
        "expected": expected,
        "next": next,
        "closure": closure,
        "reason": reason,
    });
    if !promised.is_empty() {
        body["promised"] = json!(promised);
    }
    if !decisions.is_empty() {
        body["decisions"] = json!(decisions);
    }
    if let Some(records) = records {
        body["records"] = json!(records);
    }
    json_payload(body.to_string().into_bytes())
}

fn json_of(answer: &Answer) -> Result<Value> {
    serde_json::from_slice(&answer.body)
        .map_err(|_| unavailable("the server answered something that is not JSON"))
}

pub fn refused_by_server(answer: &Answer) -> Failure {
    let body = json_of(answer).unwrap_or(Value::Null);
    let server_outcome = body["outcome"].as_str().unwrap_or("unknown");
    let detail = body["message"]
        .as_str()
        .or_else(|| body["detail"].as_str())
        .unwrap_or("the server refused the request");
    let (outcome, exit_code) = if answer.status == 413 && server_outcome != "quota-exceeded" {
        ("resource-limit", EXIT_RESOURCE_LIMIT)
    } else {
        ("refused", EXIT_REFUSED)
    };
    let mut failure = Failure::new(outcome, exit_code, detail)
        .with("serverOutcome", json!(server_outcome))
        .with("status", json!(answer.status));
    for key in ["names", "missing", "policy", "message"] {
        if let Some(value) = body.get(key) {
            failure = failure.with(key, value.clone());
        }
    }
    failure
}

fn text_of(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(str::to_string)
}

impl Remote<'_> {
    fn path(&self, rest: &str) -> String {
        format!("/v1/p/{}/{rest}", self.project)
    }

    fn get(&self, rest: &str) -> Result<Value> {
        let answer = self.session.send(Method::GET, &self.path(rest), None)?;
        if answer.status != 200 {
            return Err(refused_by_server(&answer));
        }
        json_of(&answer)
    }

    pub fn refs(&self) -> Result<BTreeMap<String, String>> {
        let body = self.get("refs")?;
        let entries = body["refs"]
            .as_array()
            .ok_or_else(|| unavailable("the ref list has no `refs`"))?;
        Ok(entries
            .iter()
            .filter_map(|entry| Some((text_of(entry, "ref")?, text_of(entry, "value")?)))
            .collect())
    }

    pub fn ref_state(&self, name: &str) -> Result<(Option<String>, Records)> {
        let body = self.get(&format!("refs/{name}"))?;
        let records = match body.get("records") {
            None | Some(Value::Null) => Records::new(),
            Some(records) => serde_json::from_value(records.clone())
                .map_err(|_| unavailable("the ref's records are not readable"))?,
        };
        Ok((text_of(&body, "value"), records))
    }

    pub fn predicted_conflicts(&self, branch: &str, hosted: &str) -> Option<Value> {
        let source = format!("branches/{branch}");
        let name = format!("conflicts/{}", &sha256_hex(source.as_bytes())[..32]);
        let value = self.ref_state(&name).ok()?.0?;
        let report = parse(&value, self.fetch(&value).ok()??)
            .ok()?
            .value()
            .ok()?;
        if report["source"] != source.as_str() || report["sourceValue"] != hosted {
            return None;
        }
        let conflicts: Vec<Value> = report["conflicts"]
            .as_array()?
            .iter()
            .filter_map(Value::as_object)
            .map(|entry| {
                let mut entry = entry.clone();
                for side in ["base", "ours", "theirs"] {
                    entry.remove(side);
                }
                Value::Object(entry)
            })
            .collect();
        (!conflicts.is_empty())
            .then(|| json!([{"ref": name, "target": report["target"], "conflicts": conflicts}]))
    }

    pub fn missing(&self, names: &[String]) -> Result<BTreeSet<String>> {
        let mut missing = BTreeSet::new();
        for chunk in names.chunks(MAX_NAMES) {
            let payload = missing_body(chunk);
            let answer =
                self.session
                    .send(Method::POST, &self.path("objects:missing"), Some(&payload))?;
            if answer.status != 200 {
                return Err(refused_by_server(&answer));
            }
            let body = json_of(&answer)?;
            let listed = body["missing"]
                .as_array()
                .ok_or_else(|| unavailable("the answer has no `missing`"))?;
            missing.extend(
                listed
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_string)),
            );
        }
        Ok(missing)
    }

    pub fn put(&self, object: &Object) -> Result<()> {
        self.put_as(object, "")
    }

    pub fn relay(&self, object: &Object) -> Result<()> {
        self.put_as(object, "?relayed=true")
    }

    fn put_as(&self, object: &Object, query: &str) -> Result<()> {
        let payload = Payload {
            content_type: "application/octet-stream",
            bytes: object.envelope.clone(),
        };
        let path = self.path(&format!("objects/{}{query}", object.name));
        let answer = self.session.send(Method::PUT, &path, Some(&payload))?;
        match answer.status {
            200 | 201 => Ok(()),
            _ => Err(refused_by_server(&answer)
                .with("object", json!(object.name))
                .with("kind", json!(object.kind.as_wire()))),
        }
    }

    pub fn fetch(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let answer =
            self.session
                .send(Method::GET, &self.path(&format!("objects/{name}")), None)?;
        match answer.status {
            200 => Ok(Some(answer.body)),
            404 if json_of(&answer).is_ok_and(|body| body["outcome"] == "object-absent") => {
                Ok(None)
            }
            _ => Err(refused_by_server(&answer)),
        }
    }

    fn settled(&self, name: &str, payload: &Payload) -> Result<Option<CasOutcome>> {
        let asked: Value = serde_json::from_slice(&payload.bytes)
            .map_err(|_| unavailable("the compare-and-swap cannot be read back"))?;
        let (current, listed) = self.ref_state(name)?;
        let recorded = asked
            .get("records")
            .is_none_or(|records| *records == json!(listed));
        if current.as_deref() == asked["next"].as_str() && recorded {
            return Ok(Some(CasOutcome::Moved));
        }
        if current.as_deref() == asked["expected"].as_str() {
            return Ok(None);
        }
        Ok(Some(CasOutcome::Conflict { current }))
    }

    pub fn cas(&self, name: &str, payload: &Payload) -> Result<CasOutcome> {
        let path = self.path(&format!("refs/{name}:cas"));
        self.session.http.retrying(|tries| {
            if tries > 1 {
                if let Some(outcome) = self.settled(name, payload)? {
                    return Ok(Tried::Done(outcome));
                }
            }
            Ok(
                match self.session.send_once(Method::POST, &path, Some(payload))? {
                    Tried::Done(answer) => Tried::Done(swapped(&answer)?),
                    Tried::Busy(named) if tries < TRIES => Tried::Busy(named),
                    Tried::Busy(named) => self
                        .settled(name, payload)?
                        .map_or(Tried::Busy(named), Tried::Done),
                },
            )
        })
    }
}

fn swapped(answer: &Answer) -> Result<CasOutcome> {
    match answer.status {
        200 => Ok(CasOutcome::Moved),
        409 => {
            let body = json_of(answer)?;
            if body["outcome"] != "cas-conflict" {
                return Err(refused_by_server(answer));
            }
            Ok(CasOutcome::Conflict {
                current: text_of(&body, "current"),
            })
        }
        _ => Err(refused_by_server(answer)),
    }
}
