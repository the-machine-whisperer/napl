use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use napl::amend::{amend, AmendInput};
use napl::installers::harness::Harness;
use napl::kinds::statements;
use serde_json::{json, Map, Value};

use crate::rig::{Rig, Tools};
use crate::team::Team;
use crate::{ensure, failed, Check, Stop};

pub const CODE_FIRST: &str = "code-first";
pub const SPEC_AS_SOURCE: &str = "spec-as-source";

#[derive(Debug, Clone, Copy)]
pub struct Cell {
    pub flow: &'static str,
    pub harness: Harness,
    pub mode: &'static str,
    pub policy: &'static str,
}

impl Cell {
    pub fn name(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.flow,
            self.harness.name(),
            self.mode,
            self.policy
        )
    }

    fn auto(&self) -> bool {
        self.policy == "auto"
    }

    fn anchored(&self) -> bool {
        self.flow == CODE_FIRST
    }
}

#[derive(Debug, Clone)]
pub struct Scenario {
    pub id: String,
    body: Value,
}

impl Scenario {
    pub fn covers(&self, cell: &Cell) -> bool {
        let has = |key: &str, value: &str| {
            self.body[key]
                .as_array()
                .is_some_and(|list| list.iter().any(|one| one == value))
        };
        has("flows", cell.flow)
            && has("harnesses", cell.harness.name())
            && has("modes", cell.mode)
            && has("policies", cell.policy)
    }

    pub fn workspace(&self) -> &str {
        self.body["workspace"].as_str().unwrap_or_default()
    }

    pub fn live(&self) -> Option<&Value> {
        self.body.get("live")
    }

    pub fn steps(&self) -> &[Value] {
        self.body["steps"].as_array().map_or(&[], Vec::as_slice)
    }
}

pub fn read_json(path: &Path) -> Check<Value> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| Stop::Undecided("reference-absent", format!("{}: {err}", path.display())))?;
    serde_json::from_str(&text).map_err(|err| failed(format!("{}: {err}", path.display())))
}

pub fn load(repo: &Path) -> Check<Vec<Scenario>> {
    let dir = repo.join("scripts/accept/scenarios");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|err| Stop::Undecided("reference-absent", format!("{}: {err}", dir.display())))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let body = read_json(path)?;
            let id = body["id"].as_str().unwrap_or_default().to_string();
            ensure(
                path.file_stem().is_some_and(|stem| stem == id.as_str()),
                || {
                    format!(
                        "{}: the id is {id:?} and must be the file name",
                        path.display()
                    )
                },
            )?;
            Ok(Scenario { id, body })
        })
        .collect()
}

fn copy_templates(from: &Path, to: &Path) -> Check {
    let entries =
        std::fs::read_dir(from).map_err(|err| failed(format!("{}: {err}", from.display())))?;
    std::fs::create_dir_all(to).map_err(|err| failed(format!("{}: {err}", to.display())))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().replace("dot-", ".");
        let name = name.strip_suffix(".tmpl").unwrap_or(&name).to_string();
        if path.is_dir() {
            copy_templates(&path, &to.join(name))?;
        } else {
            std::fs::copy(&path, to.join(name))
                .map_err(|err| failed(format!("{}: {err}", path.display())))?;
        }
    }
    Ok(())
}

pub fn requirements(rig: &Rig, state: &Value) -> Check<Vec<String>> {
    let mut found = Vec::new();
    for module in list(&state["modules"]) {
        let path = module["path"].as_str().unwrap_or_default();
        let claimable: BTreeSet<String> = statements(path, &rig.read(path))
            .map_err(|err| failed(err.detail))?
            .into_iter()
            .map(|statement| statement.id)
            .collect();
        found.extend(
            list(&module["sections"])
                .iter()
                .flat_map(|section| list(&section["sentences"]))
                .filter(|sentence| {
                    sentence["id"]
                        .as_str()
                        .is_some_and(|id| claimable.contains(id))
                })
                .filter_map(|sentence| sentence["text"].as_str().map(str::to_string)),
        );
    }
    Ok(found)
}

pub struct Run<'a> {
    pub rig: Rig<'a>,
    cell: Cell,
    team: Option<Team>,
    prompts: Vec<String>,
    code: BTreeSet<String>,
    blocked_stops: usize,
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub fn prepare(rig: &mut Rig, workspace: &str, auto: bool) -> Check {
    let spec = read_json(
        &rig.repo()
            .join("scripts/accept/workspaces")
            .join(format!("{workspace}.json")),
    )?;
    std::fs::create_dir_all(&rig.dir)
        .map_err(|err| failed(format!("{}: {err}", rig.dir.display())))?;
    rig.git_ok(&["init", "--quiet", "-b", "main"])?;
    rig.git_ok(&["config", "user.email", "dev@example.org"])?;
    rig.git_ok(&["config", "user.name", "dev"])?;
    for (path, content) in spec["files"].as_object().into_iter().flatten() {
        rig.write(path, content.as_str().unwrap_or_default())?;
    }
    rig.commit_all("seed")?;
    rig.ok(&["init"])?;
    if let Some(templates) = spec["templates"].as_str() {
        copy_templates(&rig.repo().join(templates), &rig.dir.clone())?;
    }
    if let Some(seed) = spec["seed"].as_str() {
        rig.ok(&["init", "--seed", seed])?;
    }
    for module in strings(&spec["modules"]) {
        rig.ok(&["add", "--module", module])?;
    }
    if !strings(&spec["modules"]).is_empty() {
        rig.ok(&["commit"])?;
    }
    let harness = rig.harness.name();
    rig.ok(&["init", "--agent", harness])?;
    if auto {
        rig.write(".napl/policy.json", "{\"v\":1,\"mode\":\"auto\"}\n")?;
        let reviewed = rig.approve()?;
        ensure(
            list(&reviewed["decisions"]).iter().any(|entry| {
                entry["subject"]["kind"] == "policy" && entry["outcome"] == "approved"
            }),
            || format!("the auto policy was not approved: {reviewed}"),
        )?;
    }
    rig.commit_all("napl")
}

impl<'a> Run<'a> {
    pub fn start(tools: &'a Tools, cell: Cell, scenario: &Scenario, dir: PathBuf) -> Check<Self> {
        let rig = Rig::new(tools, dir.join("ws"), cell.harness);
        let mut run = Run {
            rig,
            cell,
            team: None,
            prompts: Vec::new(),
            code: BTreeSet::new(),
            blocked_stops: 0,
        };
        prepare(&mut run.rig, scenario.workspace(), cell.auto())?;
        if cell.mode == "team" {
            run.team = Some(Team::join(&mut run.rig, &dir)?);
        }
        run.rig.session_start("startup")?;
        Ok(run)
    }

    pub fn play(mut self, scenario: &Scenario) -> Check {
        for step in scenario.steps() {
            self.step(step)?;
        }
        if let Some(expected) = scenario.body.get("blocked_stops").and_then(Value::as_u64) {
            ensure(self.blocked_stops as u64 == expected, || {
                format!(
                    "stop blocked {} times, expected {expected}",
                    self.blocked_stops
                )
            })?;
        }
        if let Some(team) = self.team.take() {
            team.verify(&mut self.rig, &self.prompts, &self.code)?;
        }
        Ok(())
    }

    fn step(&mut self, step: &Value) -> Check {
        if let Some(turn) = step.get("turn") {
            self.turn(turn)
        } else if let Some(session) = step["session"].as_str() {
            self.session(session)
        } else if let Some(git) = step["git"].as_str() {
            self.git(git, step["name"].as_str().unwrap_or_default())
        } else if let Some(expect) = step.get("expect") {
            self.expect(expect, None)
        } else {
            Err(failed(format!("unknown step {step}")))
        }
    }

    fn session(&mut self, kind: &str) -> Check {
        ensure(kind == "resume", || format!("unknown session step {kind}"))?;
        self.rig.session_end()?;
        let digest = self.rig.session_start(kind)?;
        ensure(
            digest.contains("undispositioned prompt events in the recent log: 0"),
            || {
                format!(
                    "the resumed session's digest does not say all prompts are answered: {digest}"
                )
            },
        )
    }

    fn git(&mut self, action: &str, name: &str) -> Check {
        match action {
            "commit" => self.rig.commit_all(name),
            "branch" => self.rig.git_ok(&["branch", name]).map(|_| ()),
            "checkout" => self.rig.git_ok(&["checkout", "--quiet", name]).map(|_| ()),
            "merge" => self.merge(name),
            other => Err(failed(format!("unknown git step {other}"))),
        }
    }

    fn merge(&mut self, name: &str) -> Check {
        let (code, out, err) = self.rig.git(&["merge", "--no-edit", name])?;
        ensure(code != 0, || {
            "both branches moved the store, so git must stop at HEAD".to_string()
        })?;
        let unmerged = self
            .rig
            .git_ok(&["diff", "--name-only", "--diff-filter=U"])?;
        ensure(unmerged.trim() == ".napl/store/HEAD", || {
            format!("git left {unmerged:?} unmerged, expected only the store HEAD: {out}{err}")
        })?;
        let theirs = self.rig.git_ok(&["show", "MERGE_HEAD:.napl/store/HEAD"])?;
        let repaired = self
            .rig
            .ok(&["merge", "--repair-head", "--theirs", theirs.trim()])?;
        ensure(repaired["result"] == "merged", || {
            format!("repair-head: {repaired}")
        })?;
        for path in strings(&repaired["stage"]) {
            self.rig.git_ok(&["add", path])?;
        }
        self.rig.git_ok(&["add", "-A"])?;
        self.rig.git_ok(&["commit", "--quiet", "--no-edit"])?;
        Ok(())
    }

    fn turn(&mut self, turn: &Value) -> Check {
        let prompt = turn["prompt"]
            .as_str()
            .ok_or_else(|| failed("a turn has a prompt"))?;
        self.prompts.push(prompt.to_string());
        let before = self.specs();
        let event = self.rig.prompt(prompt)?;
        let mut waiting: Vec<String> = Vec::new();
        for action in list(&turn["actions"]) {
            self.act(action, &event, &mut waiting)?;
        }
        let blocked = self.rig.stop(false)?;
        if turn["forget"] == true {
            let reason = blocked.ok_or_else(|| failed("stop let an unanswered prompt go"))?;
            ensure(reason.contains(&event), || {
                format!("the reminder does not name {event}: {reason}")
            })?;
            self.blocked_stops += 1;
            for action in list(&turn["after_block"]) {
                self.act(action, &event, &mut waiting)?;
            }
            let again = self.rig.stop(true)?;
            ensure(again.is_none(), || "the reminder is sent once".to_string())?;
        } else {
            ensure(blocked.is_none(), || {
                format!("stop blocked an answered prompt: {blocked:?}")
            })?;
        }
        if !waiting.is_empty() {
            self.review(&waiting)?;
        }
        for action in list(&turn["after_approval"]) {
            self.act(action, &event, &mut waiting)?;
        }
        self.answered()?;
        match turn.get("expect") {
            Some(expect) => self.expect(expect, Some(&before)),
            None => Ok(()),
        }
    }

    fn answered(&mut self) -> Check {
        let state = self.rig.state()?;
        ensure(list(&state["undispositioned"]).is_empty(), || {
            format!(
                "undispositioned prompts remain: {}",
                state["undispositioned"]
            )
        })?;
        ensure(list(&state["captureGaps"]).is_empty(), || {
            format!("capture gaps: {}", state["captureGaps"])
        })
    }

    fn specs(&mut self) -> Vec<(String, String)> {
        let mut found = Vec::new();
        let mut pending = vec![self.rig.dir.clone()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() && !name.starts_with('.') {
                    pending.push(path);
                } else if path.is_file() && name.ends_with(".napl") {
                    found.push((
                        path.to_string_lossy().into_owned(),
                        std::fs::read_to_string(&path).unwrap_or_default(),
                    ));
                }
            }
        }
        found.sort();
        found
    }

    fn act(&mut self, action: &Value, event: &str, waiting: &mut Vec<String>) -> Check {
        let (kind, args) = action
            .as_object()
            .and_then(|map| map.iter().next())
            .ok_or_else(|| failed(format!("an action is one member: {action}")))?;
        match kind.as_str() {
            "edit" => self.edit(args),
            "amend" => self.amend(args, event, waiting).map(|_| ()),
            "dispose" => self.dispose(args, event),
            "reverse" => self.reverse(args, event, waiting),
            "land" => self.land(args),
            other => Err(failed(format!("unknown action {other}"))),
        }
    }

    fn edit(&mut self, args: &Value) -> Check {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| failed("edit names a path"))?;
        let content = match args["from"].as_str() {
            Some(source) => std::fs::read_to_string(self.rig.repo().join(source))
                .map_err(|err| Stop::Undecided("reference-absent", format!("{source}: {err}")))?,
            None => args["content"].as_str().unwrap_or_default().to_string(),
        };
        self.code.extend(
            content
                .lines()
                .filter(|line| line.len() > 24)
                .map(str::to_string),
        );
        self.rig.edited(path, &content)
    }

    fn sentences(&mut self, module: &str) -> Check<Vec<(String, String, String)>> {
        let state = self.rig.state()?;
        let found = list(&state["modules"])
            .iter()
            .find(|entry| entry["name"] == module)
            .ok_or_else(|| failed(format!("no module {module}: {state}")))?;
        Ok(list(&found["sections"])
            .iter()
            .flat_map(|section| {
                list(&section["sentences"]).iter().map(move |sentence| {
                    (
                        section["anchor"].as_str().unwrap_or_default().to_string(),
                        sentence["id"].as_str().unwrap_or_default().to_string(),
                        sentence["text"].as_str().unwrap_or_default().to_string(),
                    )
                })
            })
            .collect())
    }

    fn id_of(&mut self, module: &str, text: &str) -> Check<String> {
        let found = self.sentences(module)?;
        found
            .iter()
            .find(|(_, _, held)| held == text)
            .map(|(_, id, _)| id.clone())
            .ok_or_else(|| failed(format!("{module} holds no sentence {text:?}: {found:?}")))
    }

    fn resolve_ops(&mut self, module: &str, ops: &Value) -> Check<Value> {
        let mut resolved = list(ops).to_vec();
        for op in &mut resolved {
            for key in ["sentence", "after"] {
                let named = op[key]
                    .as_str()
                    .and_then(|text| text.strip_prefix('@'))
                    .map(str::to_string);
                if let Some(text) = named {
                    op[key] = json!(self.id_of(module, &text)?);
                }
            }
        }
        Ok(Value::Array(resolved))
    }

    fn resolve_claims(&mut self, module: &str, ops: &Value, claims: &Value) -> Check<Value> {
        let mut resolved = list(claims).to_vec();
        for claim in &mut resolved {
            let named = claim["sentence"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_default();
            if let Some(text) = named.strip_prefix("@old:") {
                claim["sentence"] = json!(self.id_of(module, text)?);
            } else if let Some(text) = named.strip_prefix("@new:") {
                claim["sentence"] = json!({"promptLines": self.amended_line(module, ops, text)?});
            }
        }
        Ok(Value::Array(resolved))
    }

    fn module_path(&mut self, module: &str) -> Check<String> {
        let state = self.rig.state()?;
        list(&state["modules"])
            .iter()
            .find(|entry| entry["name"] == module)
            .and_then(|entry| entry["path"].as_str())
            .map(str::to_string)
            .ok_or_else(|| failed(format!("no module {module}")))
    }

    fn amended_line(&mut self, module: &str, ops: &Value, text: &str) -> Check<[usize; 2]> {
        let path = self.module_path(module)?;
        let base = self.rig.read(&path);
        let amended = amend(&AmendInput {
            workspace: &self.rig.dir,
            module_path: &path,
            base: &base,
            ops,
            attribution: None,
        })
        .map_err(|refusal| failed(format!("the ops do not apply: {}", refusal.to_json())))?;
        amended
            .result
            .lines()
            .position(|line| line.contains(text))
            .map(|at| [at + 1, at + 1])
            .ok_or_else(|| failed(format!("the amended module holds no line with {text:?}")))
    }

    fn propose(&mut self, event: &str, arguments: &Map<String, Value>) -> Check<Value> {
        let mut call = arguments.clone();
        call.insert("promptEventIds".into(), json!([event]));
        call.insert("disposition".into(), json!("amended"));
        let before = self.specs();
        let (response, refused) = self.rig.tool("napl_propose", Value::Object(call))?;
        ensure(!refused, || format!("napl_propose refused: {response}"))?;
        let removes = list(&arguments["ops"]).iter().any(|op| {
            op["op"]
                .as_str()
                .is_some_and(|name| name.starts_with("remove-"))
        });
        let outcome = response["outcome"].as_str().unwrap_or_default();
        let needs = response["policy"]["needsApproval"] == true;
        if !self.cell.auto() || removes {
            ensure(outcome == "proposed" && needs, || {
                format!("this amendment must wait for a person: {response}")
            })?;
            ensure(self.specs() == before, || {
                "the spec changed before anyone approved".to_string()
            })?;
        } else if self.cell.anchored() {
            ensure(outcome == "landed" && !needs, || {
                format!("auto must land it: {response}")
            })?;
        } else {
            ensure(outcome == "proposed" && !needs, || {
                format!("auto must approve it: {response}")
            })?;
        }
        Ok(response)
    }

    fn amend(&mut self, args: &Value, event: &str, waiting: &mut Vec<String>) -> Check<Value> {
        let module = args["module"]
            .as_str()
            .ok_or_else(|| failed("amend names a module"))?;
        let ops = self.resolve_ops(module, &args["ops"])?;
        let mut call = Map::new();
        call.insert("module".into(), json!(module));
        if let Some(rationale) = args["rationale"].as_str() {
            call.insert("rationale".into(), json!(rationale));
        }
        if let Some(claims) = args.get("claims") {
            call.insert(
                "attribution".into(),
                self.resolve_claims(module, &ops, claims)?,
            );
        }
        call.insert("ops".into(), ops);
        let response = self.propose(event, &call)?;
        if response["policy"]["needsApproval"] == true {
            waiting.push(
                response["proposalId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
        Ok(response)
    }

    fn dispose(&mut self, args: &Value, event: &str) -> Check {
        let mut call = args.as_object().cloned().unwrap_or_default();
        call.insert("promptEventIds".into(), json!([event]));
        let (response, refused) = self.rig.tool("napl_propose", Value::Object(call))?;
        ensure(!refused && response["outcome"] == "recorded", || {
            format!("dispose: {response}")
        })
    }

    fn reverse(&mut self, args: &Value, event: &str, waiting: &mut Vec<String>) -> Check {
        let module = args["module"]
            .as_str()
            .ok_or_else(|| failed("reverse names a module"))?;
        let section = args["section"]
            .as_str()
            .ok_or_else(|| failed("reverse names a section"))?;
        let old = args["old"]
            .as_str()
            .ok_or_else(|| failed("reverse names the old sentence"))?;
        let new = args["new"]
            .as_str()
            .ok_or_else(|| failed("reverse names the new sentence"))?;
        let added = json!({"module": module, "ops": [{"op": "add-sentence", "section": section, "text": new}]});
        let first = self.amend(&added, event, waiting)?;
        let beside = list(&first["existing"])
            .iter()
            .flat_map(|entry| list(&entry["sentences"]))
            .find(|sentence| sentence["text"] == old)
            .ok_or_else(|| {
                failed(format!(
                    "napl_propose did not show {old:?} beside the new sentence: {first}"
                ))
            })?;
        ensure(
            first["existingHint"]
                .as_str()
                .is_some_and(|hint| hint.contains("modify-sentence")),
            || format!("no hint says how to fix a contradiction: {first}"),
        )?;
        let old_id = beside["id"].as_str().unwrap_or_default().to_string();
        let proposal = first["proposalId"].as_str().unwrap_or_default().to_string();
        let ops = if first["outcome"] == "landed" || first["policy"]["needsApproval"] == false {
            json!([{"op": "remove-sentence", "sentence": old_id}])
        } else {
            let withdrawn = self.rig.ok(&["proposal", "withdraw", &proposal])?;
            ensure(withdrawn["outcome"] == "withdrawn", || {
                format!("withdraw: {withdrawn}")
            })?;
            waiting.retain(|id| *id != proposal);
            json!([{"op": "modify-sentence", "sentence": old_id, "text": new}])
        };
        let second = json!({"module": module, "ops": ops});
        self.amend(&second, event, waiting)?;
        Ok(())
    }

    fn proposal_state(&mut self, id: &str) -> Check<String> {
        let shown = self.rig.ok(&["proposal", "show", id])?;
        Ok(shown["state"].as_str().unwrap_or_default().to_string())
    }

    fn review(&mut self, waiting: &[String]) -> Check {
        let reviewed = self.rig.approve()?;
        ensure(list(&reviewed["skipped"]).is_empty(), || {
            format!("review skipped items: {reviewed}")
        })?;
        for id in waiting {
            ensure(
                list(&reviewed["decisions"]).iter().any(|entry| {
                    entry["proposal"] == id.as_str() && entry["outcome"] == "approved"
                }),
                || format!("{id} was not approved: {reviewed}"),
            )?;
            let state = self.proposal_state(id)?;
            let wanted = if self.cell.anchored() {
                "landed"
            } else {
                "approved-unrealized"
            };
            ensure(state == wanted, || {
                format!("{id} is {state}, expected {wanted}")
            })?;
        }
        Ok(())
    }

    fn land(&mut self, args: &Value) -> Check {
        let module = args["module"]
            .as_str()
            .ok_or_else(|| failed("land names a module"))?;
        let entries = self.rig.ok(&["log"])?;
        let before = list(&entries["entries"]).len();
        let status = self.rig.ok(&["status"])?;
        let pending = list(&status["modules"])
            .iter()
            .find(|entry| entry["module"] == module)
            .map(|entry| entry["pendingReason"].clone());
        ensure(pending == Some(json!("source-changed")), || {
            format!("an approved amendment leaves {module} source-changed: {status}")
        })?;
        self.rig.ok(&["add", "--module", module])?;
        let committed = self.rig.ok(&["commit"])?;
        let proposals = list(&committed["outcomes"][0]["report"]["proposals"]);
        ensure(
            proposals
                .iter()
                .any(|entry| entry["state"] == "landed" && !list(&entry["decisions"]).is_empty()),
            || format!("the commit names no landed proposal with its decision: {committed}"),
        )?;
        let entries = self.rig.ok(&["log"])?;
        ensure(list(&entries["entries"]).len() == before + 1, || {
            format!("one transition was expected: {entries}")
        })
    }

    fn all_sentences(&mut self) -> Check<Vec<String>> {
        let state = self.rig.state()?;
        requirements(&self.rig, &state)
    }

    fn expect(&mut self, expect: &Value, before: Option<&Vec<(String, String)>>) -> Check {
        let sentences = self.all_sentences()?;
        for text in strings(&expect["spec_has"]) {
            ensure(sentences.iter().any(|held| held == text), || {
                format!("the spec lacks {text:?}: {sentences:?}")
            })?;
        }
        for text in strings(&expect["spec_lacks"]) {
            ensure(!sentences.iter().any(|held| held == text), || {
                format!("the spec still holds {text:?}")
            })?;
        }
        for group in list(&expect["forbid_words"]) {
            let words = strings(group);
            let hit = sentences.iter().find(|held| {
                let lowered = held.to_lowercase();
                words
                    .iter()
                    .all(|word| lowered.contains(&word.to_lowercase()))
            });
            ensure(hit.is_none(), || {
                format!("{hit:?} contradicts: no sentence may hold all of {words:?}")
            })?;
        }
        if let Some(exact) = expect.get("sentences_exactly") {
            let mut wanted: Vec<&str> = strings(exact);
            let mut held: Vec<&str> = sentences.iter().map(String::as_str).collect();
            wanted.sort_unstable();
            held.sort_unstable();
            ensure(wanted == held, || {
                format!("the spec is {held:?}, expected {wanted:?}")
            })?;
        }
        if expect["spec_unchanged"] == true {
            let now = self.specs();
            ensure(before.is_some_and(|before| *before == now), || {
                "the spec changed".to_string()
            })?;
        }
        for claim in list(&expect["claimed"]) {
            let path = claim["path"].as_str().unwrap_or_default();
            let blame = self.rig.ok(&["blame", path])?;
            ensure(
                list(&blame["claims"])
                    .iter()
                    .any(|held| held["text"] == claim["text"]),
                || format!("{path} is not claimed by {}: {blame}", claim["text"]),
            )?;
        }
        if expect["clean"] == true {
            let status = self.rig.ok(&["status"])?;
            ensure(list(&status["pending"]).is_empty(), || {
                format!("status is not clean: {status}")
            })?;
            let listed = self.rig.ok(&["proposal", "list"])?;
            let open: Vec<&Value> = list(&listed["proposals"])
                .iter()
                .filter(|entry| {
                    matches!(
                        entry["state"].as_str(),
                        Some("proposed" | "conflict" | "approved-unrealized")
                    )
                })
                .collect();
            ensure(open.is_empty(), || {
                format!("open proposals remain: {open:?}")
            })?;
            let health = self.rig.ok(&["fsck"])?;
            ensure(health["healthy"] == true, || format!("fsck: {health}"))?;
        }
        Ok(())
    }
}
