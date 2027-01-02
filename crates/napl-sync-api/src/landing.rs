use crate::auth::Role;
use crate::cas::{by_name, current_ref, stored_policy, CasContext, CasRequest};
use crate::db::{db_err, scoped, Db};
use crate::policy::{self, Candidate, Policy};
use crate::refname::RefKind;
use crate::s3::ObjectStore;
use crate::wire::{policy_unsatisfied, SyncError};
use napl::amend::{holds, rebase, Rebase};
use napl_store::store_hash::{verify_object, ObjectKind};
use napl_store::store_merge::{merge_modules, relate, ModuleInput, Modules, Outcome, Relation};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tokio_postgres::Transaction;

const DEFAULT_ANCHORS: [&str; 2] = ["branches/main", "branches/master"];
const MAX_LANDINGS: usize = 2_000;
const MAX_REPORTED: usize = 20;
const ERASED: &str = "erased:";

const NO_PROPOSAL: &str = "no-proposal";
const NOT_APPROVED_TEXT: &str = "not-the-approved-change";
const APPROVALS_MISSING: &str = "approvals-missing";
const MODULE_REMOVED: &str = "module-removed";
const MERGE_DIFFERS: &str = "merge-differs";
const UNREADABLE: &str = "history-unreadable";

const SPEND_HISTORY_SQL: &str = "
with recursive history (hash) as (
    select unnest($3::text[])
    union
    select e.dst from history h
    cross join lateral (
        select x.dst from edges x
        where x.project = (select $2::text) and x.src = h.hash and x.role in ('parent', 'event', 'event-parent', 'content')
        offset 0
    ) e
)
insert into spent_approvals (org, project, decision, landing)
select distinct on (d.hash) $1::text, $2::text, d.hash, coalesce(s.src, 'history') from history h
cross join lateral (
    select x.src, x.dst from edges x where x.project = (select $2::text) and x.dst = h.hash and x.role = 'landing' offset 0
) l
cross join lateral (
    select x.dst from edges x where x.project = (select $2::text) and x.src = l.src and x.role = 'proposal' offset 0
) p
cross join lateral (
    select y.hash from decisions y
    where y.project = (select $2::text) and y.subject_kind = 'proposal' and y.subject_id = p.dst and y.outcome = 'approved'
    offset 0
) d
left join lateral (
    select x.src from edges x
    where x.project = (select $2::text) and x.dst = l.dst and x.role = 'content' and x.src in (select hash from history)
    offset 0
) c on true
left join lateral (
    select x.src from edges x where x.project = (select $2::text) and x.dst = c.src and x.role = 'event' offset 0
) s on true
order by d.hash, s.src nulls last
on conflict do nothing";

type Key = (String, String);
type Prompts = BTreeMap<Key, Option<String>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    module: String,
    before: Option<String>,
    after: String,
    options: Vec<BTreeSet<String>>,
    named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Landing {
    snapshot: String,
    names: Vec<String>,
    changes: Vec<Change>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Unmet {
    snapshot: String,
    module: Option<String>,
    reason: &'static str,
    proposals: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Audited {
    version: i64,
    landings: Vec<Landing>,
    unmet: Vec<Unmet>,
}

#[derive(Default)]
struct History {
    parents: HashMap<String, Vec<String>>,
    event_of: HashMap<String, String>,
    snapshots_of: HashMap<String, Vec<String>>,
    event_parents: HashMap<String, Vec<String>>,
    settled: HashSet<String>,
}

impl History {
    fn snapshot_at(&self, event: &str) -> Option<String> {
        let held = self.snapshots_of.get(event)?;
        held.iter()
            .find(|snapshot| self.settled.contains(*snapshot))
            .or_else(|| held.first())
            .cloned()
    }

    fn parents_of(&self, snapshot: &str) -> Option<Vec<String>> {
        if let Some(parents) = self.parents.get(snapshot) {
            return Some(parents.clone());
        }
        let Some(event) = self.event_of.get(snapshot) else {
            return Some(Vec::new());
        };
        self.event_parents
            .get(event)
            .into_iter()
            .flatten()
            .map(|parent| self.snapshot_at(parent))
            .collect()
    }

    fn ancestors(&self, starts: &[String]) -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut queue = starts.to_vec();
        while let Some(name) = queue.pop() {
            if seen.insert(name.clone()) {
                queue.extend(self.parents_of(&name).unwrap_or_default());
            }
        }
        seen
    }

    fn unsettled(&self, next: &str) -> Vec<String> {
        let mut order = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![(next.to_string(), false)];
        while let Some((name, done)) = stack.pop() {
            if done {
                order.push(name);
                continue;
            }
            if self.settled.contains(&name) || !seen.insert(name.clone()) {
                continue;
            }
            let parents = self.parents_of(&name).unwrap_or_default();
            stack.push((name, true));
            stack.extend(parents.into_iter().map(|parent| (parent, false)));
        }
        order
    }
}

struct Reader<'a> {
    store: &'a ObjectStore,
    project: &'a str,
    objects: HashMap<String, Option<(ObjectKind, Vec<u8>)>>,
    prompts: HashMap<String, Option<String>>,
}

fn text_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn names_at(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect()
}

impl Reader<'_> {
    async fn payload(
        &mut self,
        name: &str,
        kind: ObjectKind,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        if !self.objects.contains_key(name) {
            let read = self.store.get(self.project, name).await?;
            let verified = read
                .and_then(|bytes| verify_object(name, &bytes).ok())
                .map(|verified| (verified.kind, verified.payload));
            self.objects.insert(name.to_string(), verified);
        }
        Ok(self
            .objects
            .get(name)
            .and_then(Option::as_ref)
            .filter(|(found, _)| *found == kind)
            .map(|(_, payload)| payload.clone()))
    }

    async fn json(&mut self, name: &str, kind: ObjectKind) -> Result<Option<Value>, SyncError> {
        Ok(self
            .payload(name, kind)
            .await?
            .and_then(|payload| serde_json::from_slice(&payload).ok()))
    }

    async fn text(&mut self, name: &str) -> Result<Option<String>, SyncError> {
        Ok(self
            .payload(name, ObjectKind::Blob)
            .await?
            .and_then(|payload| String::from_utf8(payload).ok()))
    }

    async fn table(&mut self, snapshot: &str) -> Result<Option<Prompts>, SyncError> {
        let Some(value) = self.json(snapshot, ObjectKind::Snapshot).await? else {
            return Ok(None);
        };
        let mut states: Vec<(Key, String)> = Vec::new();
        for entry in value
            .get("states")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(target), Some(module), Some(state)) = (
                text_at(entry, "target"),
                text_at(entry, "module"),
                text_at(entry, "state"),
            ) else {
                return Ok(None);
            };
            states.push(((target.to_string(), module.to_string()), state.to_string()));
        }
        for (module, entry) in value
            .get("root")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let Some(state) = text_at(entry, "moduleState") else {
                return Ok(None);
            };
            states.push(((String::new(), module.clone()), state.to_string()));
        }
        let mut table = Prompts::new();
        for (key, state) in states {
            if !self.prompts.contains_key(&state) {
                let Some(body) = self.json(&state, ObjectKind::ModuleState).await? else {
                    return Ok(None);
                };
                let prompt = text_at(&body, "prompt")
                    .or_else(|| text_at(&body, "promptBlob"))
                    .map(str::to_string);
                self.prompts.insert(state.clone(), prompt);
            }
            let prompt = self.prompts.get(&state).cloned().flatten();
            if table.insert(key, prompt).is_some() {
                return Ok(None);
            }
        }
        Ok(Some(table))
    }

    async fn landing_names(&mut self, snapshot: &str) -> Result<Vec<String>, SyncError> {
        let Some(value) = self.json(snapshot, ObjectKind::Snapshot).await? else {
            return Ok(Vec::new());
        };
        let mut names: Vec<String> = value
            .get("root")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(_, entry)| text_at(entry, "eventHead").map(str::to_string))
            .collect();
        if let Some(event) = text_at(&value, "event") {
            let content = self.json(event, ObjectKind::Event).await?;
            names.extend(
                content
                    .as_ref()
                    .and_then(|event| text_at(event, "content"))
                    .map(str::to_string),
            );
            names.push(event.to_string());
        }
        Ok(names)
    }

    async fn leads(
        &mut self,
        history: &History,
        from: &str,
        lead: &Key,
        behind: &Key,
    ) -> Result<bool, SyncError> {
        let Some(now) = self.table(from).await? else {
            return Ok(false);
        };
        let mut at = from.to_string();
        while let Some(parent) = history
            .parents_of(&at)
            .and_then(|parents| parents.into_iter().next())
        {
            let Some(then) = self.table(&parent).await? else {
                return Ok(false);
            };
            if then.get(behind) != now.get(behind) {
                return Ok(false);
            }
            if then.get(lead) != now.get(lead) {
                return Ok(true);
            }
            at = parent;
        }
        Ok(false)
    }

    async fn sources(
        &mut self,
        table: &Prompts,
        keys: &BTreeSet<Key>,
    ) -> Result<Option<Modules>, SyncError> {
        let mut out = Modules::new();
        for key in keys {
            let Some(prompt) = table.get(key) else {
                continue;
            };
            let source = match prompt {
                Some(prompt) => match self.text(prompt).await? {
                    Some(text) => text,
                    None => return Ok(None),
                },
                None => String::new(),
            };
            out.insert(
                format!("{}:{}", key.0, key.1),
                ModuleInput {
                    source,
                    generated: None,
                },
            );
        }
        Ok(Some(out))
    }

    async fn is_plain_merge(
        &mut self,
        history: &History,
        merged: &Prompts,
        ours: &str,
        theirs: &str,
    ) -> Result<bool, SyncError> {
        let mut parents = |name: &str| history.parents_of(name).unwrap_or_default();
        let bases = match relate(ours, theirs, &mut parents) {
            Relation::Same | Relation::UpToDate => {
                return Ok(self.table(ours).await?.as_ref() == Some(merged))
            }
            Relation::FastForward => return Ok(self.table(theirs).await?.as_ref() == Some(merged)),
            Relation::Diverged { bases } => bases,
        };
        let base = match bases.as_slice() {
            [] => Some(Prompts::new()),
            [only] => self.table(only).await?,
            _ => None,
        };
        let (Some(base), Some(left), Some(right)) =
            (base, self.table(ours).await?, self.table(theirs).await?)
        else {
            return Ok(false);
        };
        let keys: BTreeSet<Key> = [&base, &left, &right, merged]
            .into_iter()
            .flat_map(|table| table.keys().cloned())
            .filter(|key| {
                let found = merged.get(key);
                [&base, &left, &right]
                    .iter()
                    .any(|table| table.get(key) != found)
            })
            .collect();
        let (Some(base), Some(left), Some(right), Some(wanted)) = (
            self.sources(&base, &keys).await?,
            self.sources(&left, &keys).await?,
            self.sources(&right, &keys).await?,
            self.sources(merged, &keys).await?,
        ) else {
            return Ok(false);
        };
        Ok([(&left, &right), (&right, &left)].iter().any(|(one, two)| {
            matches!(merge_modules(&base, one, two), Outcome::Merged(modules) if modules == wanted)
        }))
    }

    async fn proposal(&mut self, name: &str) -> Result<Option<Draft>, SyncError> {
        let Some(body) = self.json(name, ObjectKind::Proposal).await? else {
            return Ok(None);
        };
        let (Some(module), Some(base), Some(result)) = (
            text_at(&body, "module"),
            text_at(&body, "basePrompt"),
            text_at(&body, "resultPrompt"),
        ) else {
            return Ok(None);
        };
        let (Some(base), Some(result)) = (self.text(base).await?, self.text(result).await?) else {
            return Ok(None);
        };
        Ok(Some(Draft {
            name: name.to_string(),
            module: module.to_string(),
            path: text_at(&body, "modulePath").unwrap_or(module).to_string(),
            base,
            result,
        }))
    }

    async fn option(
        &mut self,
        provenance: &str,
        change: &Change,
    ) -> Result<(bool, Option<BTreeSet<String>>), SyncError> {
        let Some(body) = self.json(provenance, ObjectKind::Provenance).await? else {
            return Ok((false, None));
        };
        let mut drafts = Vec::new();
        for name in names_at(&body, "proposals") {
            match self.proposal(&name).await? {
                Some(draft) if draft.module == change.module => drafts.push(draft),
                Some(_) => {}
                None => return Ok((false, None)),
            }
        }
        if drafts.is_empty() {
            return Ok((false, None));
        }
        let before = match &change.before {
            Some(before) => match self.text(before).await? {
                Some(text) => Some(text),
                None => return Ok((true, None)),
            },
            None => None,
        };
        let Some(after) = self.text(&change.after).await? else {
            return Ok((true, None));
        };
        let realized = realizes(&drafts, before.as_deref(), &after);
        Ok((
            true,
            realized.then(|| drafts.into_iter().map(|draft| draft.name).collect()),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Draft {
    name: String,
    module: String,
    path: String,
    base: String,
    result: String,
}

fn in_order(drafts: &[Draft]) -> Vec<&Draft> {
    let mut keyed: Vec<(usize, &Draft)> = drafts
        .iter()
        .map(|one| {
            let below = drafts
                .iter()
                .filter(|other| {
                    other.name != one.name && holds(&other.base, &other.result, &one.base)
                })
                .count();
            (below, one)
        })
        .collect();
    keyed.sort_by(|left, right| (left.0, &left.1.name).cmp(&(right.0, &right.1.name)));
    keyed.into_iter().map(|(_, draft)| draft).collect()
}

fn realizes(drafts: &[Draft], before: Option<&str>, after: &str) -> bool {
    let ordered = in_order(drafts);
    let Some(first) = ordered.first() else {
        return false;
    };
    let mut text = before.unwrap_or(&first.base).to_string();
    for draft in &ordered {
        match rebase(&draft.path, &draft.base, &text, &draft.result) {
            Rebase::Clean {
                text: next,
                altered: false,
            } => text = next,
            _ => return false,
        }
    }
    text == after
        && drafts
            .iter()
            .all(|draft| holds(&draft.base, &draft.result, after))
}

struct Delta {
    module: String,
    key: Key,
    before: Option<String>,
    after: Option<String>,
    sibling: Option<Key>,
}

fn deltas(before: &Prompts, after: &Prompts) -> (Vec<Delta>, Vec<String>) {
    let mut found = Vec::new();
    for (key, new) in after {
        let siblings: Vec<(&Key, &Option<String>)> = before
            .iter()
            .filter(|(other, _)| other.1 == key.1 && *other != key)
            .collect();
        let old = match before.get(key) {
            Some(old) if old == new => continue,
            Some(old) => old.clone(),
            None if siblings.iter().any(|(_, prompt)| *prompt == new) => continue,
            None => siblings
                .iter()
                .find(|(other, _)| !after.contains_key(*other))
                .or(siblings.first())
                .and_then(|(_, prompt)| (*prompt).clone()),
        };
        let sibling = siblings
            .iter()
            .find(|(other, prompt)| *prompt == new && after.get(*other) == Some(new))
            .map(|(other, _)| (*other).clone());
        found.push(Delta {
            module: key.1.clone(),
            key: key.clone(),
            before: old,
            after: new.clone(),
            sibling,
        });
    }
    let kept: BTreeSet<&String> = after.keys().map(|key| &key.1).collect();
    let removed: BTreeSet<String> = before
        .keys()
        .filter(|key| !kept.contains(&key.1))
        .map(|key| key.1.clone())
        .collect();
    (found, removed.into_iter().collect())
}

async fn read_history(tx: &Transaction<'_>, project: &str) -> Result<History, SyncError> {
    let mut history = History::default();
    for row in tx
        .query(
            "select src, dst, role from edges where project = $1 and role in ('parent', 'event', 'event-parent') \
             order by src, dst",
            &[&project],
        )
        .await
        .map_err(db_err)?
    {
        let (src, dst, role): (String, String, String) = (row.get(0), row.get(1), row.get(2));
        match role.as_str() {
            "parent" => history.parents.entry(src).or_default().push(dst),
            "event" => {
                history
                    .snapshots_of
                    .entry(dst.clone())
                    .or_default()
                    .push(src.clone());
                history.event_of.insert(src, dst);
            }
            _ => history.event_parents.entry(src).or_default().push(dst),
        }
    }
    history.settled = tx
        .query(
            "select snapshot from verified_landings where project = $1",
            &[&project],
        )
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    Ok(history)
}

fn is_anchor(name: &str, protected: &[String]) -> bool {
    DEFAULT_ANCHORS.contains(&name) || protected.iter().any(|pattern| pattern == name)
}

async fn anchor_values(
    tx: &Transaction<'_>,
    project: &str,
    protected: &[String],
) -> Result<Vec<String>, SyncError> {
    Ok(tx
        .query(
            "select name, value from refs where project = $1 and value is not null and name like 'branches/%'",
            &[&project],
        )
        .await
        .map_err(db_err)?
        .iter()
        .filter(|row| is_anchor(row.get(0), protected))
        .map(|row| row.get(1))
        .collect())
}

pub fn enforced(ref_name: &str, rules: &(Policy, Vec<String>)) -> bool {
    rules.0.requires_independent_approval()
        && rules
            .1
            .iter()
            .any(|pattern| policy::ref_matches(pattern, ref_name))
}

struct Scope {
    history: History,
    version: i64,
}

async fn scope(
    db: &Db,
    ctx: &CasContext,
    ref_name: &str,
    request: &CasRequest,
) -> Result<Option<Scope>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, &ctx.org).await?;
    let rules = stored_policy(&tx, &ctx.project).await?;
    let current = current_ref(&tx, &ctx.project, ref_name).await?;
    if !enforced(ref_name, &rules) || current.value != request.expected {
        return Ok(None);
    }
    let mut history = read_history(&tx, &ctx.project).await?;
    let mut known: Vec<String> = request.expected.iter().cloned().collect();
    if current.version == 0 || !is_anchor(ref_name, &rules.1) {
        known.extend(anchor_values(&tx, &ctx.project, &rules.1).await?);
    }
    tx.commit().await.map_err(db_err)?;
    history.settled.extend(known.iter().cloned());
    let settled = history.ancestors(&known);
    history.settled.extend(settled);
    Ok(Some(Scope {
        history,
        version: current.version,
    }))
}

async fn provenances(
    db: &Db,
    ctx: &CasContext,
    names: &[String],
) -> Result<HashMap<String, Vec<String>>, SyncError> {
    let mut conn = db.conn().await?;
    let tx = scoped(&mut conn, &ctx.org).await?;
    let rows = tx
        .query(
            "select dst, src from edges where project = $1 and role = 'landing' and dst = any($2) order by src",
            &[&ctx.project, &names],
        )
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    let mut found: HashMap<String, Vec<String>> = HashMap::new();
    for row in &rows {
        found.entry(row.get(0)).or_default().push(row.get(1));
    }
    Ok(found)
}

fn unmet(snapshot: &str, module: Option<&str>, reason: &'static str) -> Unmet {
    Unmet {
        snapshot: snapshot.to_string(),
        module: module.map(str::to_string),
        reason,
        proposals: BTreeSet::new(),
    }
}

async fn read_landing(
    reader: &mut Reader<'_>,
    history: &History,
    snapshot: &str,
) -> Result<(Landing, Vec<Unmet>), SyncError> {
    let mut landing = Landing {
        snapshot: snapshot.to_string(),
        names: reader.landing_names(snapshot).await?,
        changes: Vec::new(),
    };
    let unreadable = |landing: Landing| (landing, vec![unmet(snapshot, None, UNREADABLE)]);
    let (Some(after), Some(parents)) =
        (reader.table(snapshot).await?, history.parents_of(snapshot))
    else {
        return Ok(unreadable(landing));
    };
    let before = match parents.as_slice() {
        [] => Prompts::new(),
        [only] => {
            let inherited = reader.landing_names(only).await?;
            landing.names.retain(|name| !inherited.contains(name));
            match reader.table(only).await? {
                Some(table) => table,
                None => return Ok(unreadable(landing)),
            }
        }
        [ours, theirs] => {
            let plain = reader.is_plain_merge(history, &after, ours, theirs).await?;
            let problems = if plain {
                Vec::new()
            } else {
                vec![unmet(snapshot, None, MERGE_DIFFERS)]
            };
            return Ok((landing, problems));
        }
        _ => return Ok(unreadable(landing)),
    };
    let (found, removed) = deltas(&before, &after);
    let mut problems: Vec<Unmet> = removed
        .iter()
        .map(|module| unmet(snapshot, Some(module), MODULE_REMOVED))
        .collect();
    for delta in found {
        if let (Some(lead), Some(parent)) = (&delta.sibling, parents.first()) {
            if reader.leads(history, parent, lead, &delta.key).await? {
                continue;
            }
        }
        let Some(after) = delta.after else {
            problems.push(unmet(snapshot, Some(&delta.module), UNREADABLE));
            continue;
        };
        landing.changes.push(Change {
            module: delta.module,
            before: delta.before,
            after,
            options: Vec::new(),
            named: false,
        });
    }
    Ok((landing, problems))
}

pub async fn audit(
    db: &Db,
    store: &ObjectStore,
    ctx: &CasContext,
    ref_name: &str,
    kind: RefKind,
    request: &CasRequest,
) -> Result<Option<Audited>, SyncError> {
    let Some(next) = request
        .next
        .as_ref()
        .filter(|_| kind == RefKind::Branch && !request.reset)
    else {
        return Ok(None);
    };
    let Some(Scope { history, version }) = scope(db, ctx, ref_name, request).await? else {
        return Ok(None);
    };
    let mut audited = Audited {
        version,
        ..Audited::default()
    };
    let descends = request.expected.as_ref().is_none_or(|expected| {
        history
            .ancestors(std::slice::from_ref(next))
            .contains(expected)
    });
    let fresh = history.unsettled(next);
    if !descends || fresh.len() > MAX_LANDINGS {
        audited.unmet.push(unmet(next, None, UNREADABLE));
        return Ok(Some(audited));
    }
    let mut reader = Reader {
        store,
        project: &ctx.project,
        objects: HashMap::new(),
        prompts: HashMap::new(),
    };
    for snapshot in &fresh {
        let (landing, problems) = read_landing(&mut reader, &history, snapshot).await?;
        audited.landings.push(landing);
        audited.unmet.extend(problems);
    }
    let names: Vec<String> = audited
        .landings
        .iter()
        .filter(|landing| !landing.changes.is_empty())
        .flat_map(|landing| landing.names.clone())
        .collect();
    let recorded = provenances(db, ctx, &names).await?;
    for landing in &mut audited.landings {
        let candidates: BTreeSet<&String> = landing
            .names
            .iter()
            .filter_map(|name| recorded.get(name))
            .flatten()
            .collect();
        for change in &mut landing.changes {
            for provenance in &candidates {
                let (named, option) = reader.option(provenance, change).await?;
                change.named |= named;
                change.options.extend(option);
            }
        }
    }
    Ok(Some(audited))
}

struct Approval {
    principal: String,
    role: Option<Role>,
    spent_on: Option<String>,
}

async fn approvals(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    proposals: &[String],
) -> Result<HashMap<String, Vec<Approval>>, SyncError> {
    let rows = tx
        .query(
            "select d.subject_id, u.principal, m.role, s.landing from decisions d \
             join decision_uploads u on u.project = d.project and u.hash = d.hash \
             left join members m on m.project = d.project and m.principal = u.principal \
             left join spent_approvals s on s.project = d.project and s.decision = d.hash \
             where d.project = $1 and d.subject_kind = 'proposal' and d.subject_id = any($2) \
             and d.outcome = 'approved' and d.surface <> 'auto-policy'",
            &[&ctx.project, &proposals],
        )
        .await
        .map_err(db_err)?;
    let mut found: HashMap<String, Vec<Approval>> = HashMap::new();
    for row in &rows {
        let principal: String = row.get(1);
        if principal.starts_with(ERASED) {
            continue;
        }
        found.entry(row.get(0)).or_default().push(Approval {
            principal,
            role: row
                .get::<_, Option<String>>(2)
                .as_deref()
                .and_then(Role::parse),
            spent_on: row.get(3),
        });
    }
    Ok(found)
}

async fn uploaders(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    names: &[String],
) -> Result<HashMap<String, String>, SyncError> {
    Ok(tx
        .query(
            "select hash, uploaded_by from objects where project = $1 and hash = any($2)",
            &[&ctx.project, &names],
        )
        .await
        .map_err(db_err)?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

fn refused(rules: &Policy, satisfied: &BTreeSet<String>, unmet: &[Unmet]) -> SyncError {
    let landings: Vec<Value> = unmet
        .iter()
        .take(MAX_REPORTED)
        .map(|entry| {
            json!({
                "snapshot": entry.snapshot,
                "module": entry.module,
                "reason": entry.reason,
                "proposals": entry.proposals,
            })
        })
        .collect();
    policy_unsatisfied(json!({
        "mode": rules.mode,
        "minApprovals": rules.min_approvals,
        "approvers": rules.approver_names,
        "satisfiedBy": satisfied,
        "unapproved": landings,
    }))
}

pub async fn admit(
    tx: &Transaction<'_>,
    ctx: &CasContext,
    rules: &Policy,
    version: i64,
    audited: Option<&Audited>,
) -> Result<(), SyncError> {
    let Some(audited) = audited.filter(|audited| audited.version == version) else {
        return Err(crate::wire::unavailable(
            "the ref or its policy moved while this move was judged",
        ));
    };
    let proposals: BTreeSet<String> = audited
        .landings
        .iter()
        .flat_map(|landing| &landing.changes)
        .flat_map(|change| change.options.iter().flatten().cloned())
        .collect();
    let proposals: Vec<String> = proposals.into_iter().collect();
    let approvals = approvals(tx, ctx, &proposals).await?;
    let sources: Vec<String> = audited
        .landings
        .iter()
        .flat_map(|landing| landing.names.iter().chain([&landing.snapshot]))
        .cloned()
        .collect();
    let uploaders = uploaders(tx, ctx, &sources).await?;
    let mut problems = audited.unmet.clone();
    let mut counted: BTreeSet<String> = BTreeSet::new();
    let mut landed_by: HashMap<String, String> = HashMap::new();
    for landing in &audited.landings {
        let authors: BTreeSet<&String> = landing
            .names
            .iter()
            .chain([&landing.snapshot])
            .filter_map(|name| uploaders.get(name))
            .chain([&ctx.actor])
            .collect();
        let approved_by = |proposal: &String| {
            let candidates: Vec<Candidate> = approvals
                .get(proposal)
                .into_iter()
                .flatten()
                .filter(|approval| {
                    approval
                        .spent_on
                        .as_ref()
                        .is_none_or(|spent| *spent == landing.snapshot)
                })
                .map(|approval| Candidate {
                    is_author: authors.contains(&approval.principal),
                    role: approval.role,
                    principal: approval.principal.clone(),
                })
                .collect();
            let elsewhere = landed_by
                .get(proposal)
                .is_some_and(|other| *other != landing.snapshot);
            if elsewhere {
                Vec::new()
            } else {
                rules.satisfied_by(&candidates)
            }
        };
        let mut used: BTreeSet<String> = BTreeSet::new();
        for change in &landing.changes {
            let satisfied = change.options.iter().find(|option| {
                option
                    .iter()
                    .all(|proposal| approved_by(proposal).len() >= rules.min_approvals)
            });
            match satisfied {
                Some(option) => used.extend(option.iter().cloned()),
                None => {
                    let named: BTreeSet<String> =
                        change.options.iter().flatten().cloned().collect();
                    counted.extend(named.iter().flat_map(&approved_by));
                    problems.push(Unmet {
                        reason: match (named.is_empty(), change.named) {
                            (false, _) => APPROVALS_MISSING,
                            (true, true) => NOT_APPROVED_TEXT,
                            (true, false) => NO_PROPOSAL,
                        },
                        proposals: named,
                        ..unmet(&landing.snapshot, Some(&change.module), NO_PROPOSAL)
                    });
                }
            }
        }
        for proposal in used {
            landed_by.insert(proposal, landing.snapshot.clone());
        }
    }
    if !problems.is_empty() {
        return Err(refused(rules, &counted, &problems));
    }
    let (spent, landings): (Vec<String>, Vec<String>) = landed_by.into_iter().unzip();
    tx.execute(
        "insert into spent_approvals (org, project, decision, landing) \
         select $1::text, $2::text, d.hash, l.landing from unnest($3::text[], $4::text[]) as l (proposal, landing) \
         join decisions d on d.project = $2 and d.subject_kind = 'proposal' and d.subject_id = l.proposal \
         and d.outcome = 'approved' on conflict do nothing",
        &[&ctx.org, &ctx.project, &spent, &landings],
    )
    .await
    .map_err(db_err)?;
    let verified: Vec<String> = audited
        .landings
        .iter()
        .map(|landing| landing.snapshot.clone())
        .collect();
    tx.execute(
        "insert into verified_landings (org, project, snapshot) select $1, $2, unnest($3::text[]) \
         on conflict do nothing",
        &[&ctx.org, &ctx.project, &verified],
    )
    .await
    .map_err(db_err)?;
    Ok(())
}

pub async fn spend_history(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    heads: &[String],
) -> Result<(), SyncError> {
    if heads.is_empty() {
        return Ok(());
    }
    by_name(tx).await?;
    tx.execute(SPEND_HISTORY_SQL, &[&org, &project, &heads])
        .await
        .map_err(db_err)?;
    Ok(())
}

pub async fn spend_protected(
    tx: &Transaction<'_>,
    org: &str,
    project: &str,
    rules: &(Policy, Vec<String>),
) -> Result<(), SyncError> {
    let heads: Vec<String> = tx
        .query(
            "select name, value from refs where project = $1 and value is not null and name like 'branches/%'",
            &[&project],
        )
        .await
        .map_err(db_err)?
        .iter()
        .filter(|row| enforced(row.get(0), rules))
        .map(|row| row.get(1))
        .collect();
    spend_history(tx, org, project, &heads).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(name: &str, base: &str, result: &str) -> Draft {
        Draft {
            name: name.to_string(),
            module: "m".to_string(),
            path: "m.napl".to_string(),
            base: base.to_string(),
            result: result.to_string(),
        }
    }

    const BASE: &str = "---\nmodule: m\ntargets: [rust]\n---\n# M\n\nOne stays.\n\nTwo stays.\n";

    #[test]
    fn a_landing_realizes_exactly_the_approved_change_and_nothing_beside_it() {
        let result = BASE.replace("One stays.", "One moves.");
        let approved = [draft("a", BASE, &result)];
        assert!(realizes(&approved, Some(BASE), &result));
        assert!(!realizes(
            &approved,
            Some(BASE),
            &format!("{result}\nMore.\n")
        ));
        let moved_on = BASE.replace("Two stays.", "Two moves.");
        assert!(!realizes(&approved, Some(&moved_on), &result));
        let both = moved_on.replace("One stays.", "One moves.");
        assert!(realizes(&approved, Some(&moved_on), &both));
        assert!(realizes(&approved, None, &result));
        assert!(!realizes(&approved, None, BASE));
        let pair = [draft("a", BASE, &result), draft("b", BASE, &moved_on)];
        assert!(realizes(&pair, Some(BASE), &both));
        assert!(!realizes(&pair, Some(BASE), &result));
    }

    #[test]
    fn a_second_target_or_a_new_kind_with_the_same_prose_is_no_new_change() {
        let table = |rows: &[(&str, &str, &str)]| -> Prompts {
            rows.iter()
                .map(|(target, module, prompt)| {
                    (
                        (target.to_string(), module.to_string()),
                        Some(prompt.to_string()),
                    )
                })
                .collect()
        };
        let before = table(&[("rust", "m", "p1"), ("rust", "gone", "g")]);
        let (found, removed) = deltas(
            &before,
            &table(&[("rust", "m", "p1"), ("typescript", "m", "p1")]),
        );
        assert!(found.is_empty());
        assert_eq!(removed, vec!["gone".to_string()]);
        let (found, _) = deltas(
            &before,
            &table(&[("spec", "m", "p2"), ("rust", "gone", "g")]),
        );
        assert_eq!(found[0].before.as_deref(), Some("p1"));
        assert_eq!(found[0].after.as_deref(), Some("p2"));
    }
}
