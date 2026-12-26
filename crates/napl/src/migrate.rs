use std::collections::BTreeMap;
use std::path::Path;

use napl_store::store_hash::{envelope_bytes, ObjectKind};
use serde_json::{json, Value};

use crate::canon::{canonical_bytes, hash_json, json_hash};
use crate::cli::{
    has_switch, resolve_workspace, switch, CliResult, CommandSpec, FlagSpec, WORKSPACE_FLAG,
};
use crate::compile::{dep_surfaces, head_states};
use crate::contract::{key_under, snapshot_contract, MIGRATED_FROM};
use crate::disk::{self, Store, POINTER_LOCK, STORE_DIR};
use crate::error::{error, OutcomeCode, Result};
use crate::kinds::ModuleKind;
use crate::maintenance::{fsck, unmerged_snapshots, unmerged_tips, FsckFinding};
use crate::objects::{
    event_json, lineage_over, read_module_state, snapshot_event, snapshot_json, Lineage,
};
use crate::requires::{self, Pin, PIN_FILE};
use crate::slice::closure_manifest;
use crate::source::SourceModule;
use crate::store_view::{get_json, ObjectSource};
use crate::target::builtin_target;
use crate::transaction::PendingObject;
use crate::version::CONTRACT_VERSION;
use crate::workspace::discover_sources;

const OWNER: &str = "migrate";

type States = BTreeMap<(String, String), String>;

const MIGRATE_FLAGS: &[FlagSpec] = &[
    switch(
        "--plan",
        "print the team procedure and what this branch's conversion would write, and write nothing",
    ),
    WORKSPACE_FLAG,
];

pub fn commands() -> &'static [CommandSpec] {
    &[CommandSpec {
        name: "migrate",
        example: "napl migrate",
        summary: "move this branch's store to the contract this napl writes, and pin it",
        usage: "napl migrate [--plan] [--workspace <path>]",
        flags: MIGRATE_FLAGS,
        passthrough: false,
        run: run_migrate,
    }]
}

pub struct Conversion {
    pub base: String,
    pub migration: String,
    pub event: String,
    pub snapshot: String,
    pub states: States,
    pub lineage: Lineage,
    pub equivalences: Vec<Value>,
    pub objects: Vec<PendingObject>,
}

fn pending(kind: ObjectKind, value: &Value) -> PendingObject {
    let (name, payload) = hash_json(kind, value);
    PendingObject {
        name,
        kind,
        payload,
    }
}

/// Every state with the path of its prompt filled in where it lacks one, beside
/// the module-states that filling it writes. A state of a module the workspace no
/// longer has a prompt for stays as it is.
pub(crate) fn placed_states(
    source: &dyn ObjectSource,
    states: &States,
    sources: &[SourceModule],
) -> Result<(States, Vec<PendingObject>)> {
    let mut placed = states.clone();
    let mut objects = Vec::new();
    for (key, name) in states {
        let mut body = get_json(source, name, ObjectKind::ModuleState)?;
        let Some(declared) = sources
            .iter()
            .find(|one| one.module == key.1 && body.get("promptPath").is_none())
        else {
            continue;
        };
        body["contractVersion"] = json!(CONTRACT_VERSION);
        body["promptPath"] = json!(declared.path);
        let state = pending(ObjectKind::ModuleState, &body);
        placed.insert(key.clone(), state.name.clone());
        objects.push(state);
    }
    Ok((placed, objects))
}

/// The name a state had before the migration filled its prompt path, which is
/// the one the transitions that landed it name.
pub(crate) fn unplaced_name(source: &dyn ObjectSource, state: &str) -> Result<Option<String>> {
    let mut body = get_json(source, state, ObjectKind::ModuleState)?;
    let Some(fields) = body.as_object_mut() else {
        return Ok(None);
    };
    if fields.remove("promptPath").is_none() {
        return Ok(None);
    }
    fields.insert("contractVersion".to_string(), json!(MIGRATED_FROM));
    Ok(Some(json_hash(ObjectKind::ModuleState, &body)))
}

fn equivalences(
    source: &dyn ObjectSource,
    head: &str,
    sources: &[SourceModule],
) -> Result<Vec<Value>> {
    let states = head_states(source, Some(head))?;
    let mut out: Vec<Value> = Vec::new();
    for ((target, module), state) in &states {
        let Ok(definition) = builtin_target(target) else {
            continue;
        };
        let declared = sources
            .iter()
            .find(|one| one.module == *module && one.kind == ModuleKind::Generated);
        let (Some(declared), Some(committed)) =
            (declared, read_module_state(source, state)?.input_key)
        else {
            continue;
        };
        let deps = dep_surfaces(source, declared, &definition, &states)?;
        let manifest = closure_manifest(declared, &definition, &deps);
        if key_under(&manifest, MIGRATED_FROM) == committed {
            out.push(json!({
                "module": module,
                "newInputKey": key_under(&manifest, CONTRACT_VERSION),
                "oldInputKey": committed,
                "target": target,
            }));
        }
    }
    Ok(out)
}

pub fn convert(
    source: &dyn ObjectSource,
    head: &str,
    sources: &[SourceModule],
) -> Result<Conversion> {
    let equivalences = equivalences(source, head, sources)?;
    let migration = pending(
        ObjectKind::Migration,
        &json!({
            "base": head,
            "equivalences": equivalences,
            "from": MIGRATED_FROM,
            "to": CONTRACT_VERSION,
        }),
    );
    let event = pending(
        ObjectKind::Event,
        &event_json(&migration.name, &[snapshot_event(source, head)?]),
    );
    let mut lineage = lineage_over(source, &[head])?;
    lineage.migrations.push(migration.name.clone());
    let (states, mut objects) = placed_states(source, &head_states(source, Some(head))?, sources)?;
    let snapshot = pending(
        ObjectKind::Snapshot,
        &snapshot_json(&event.name, &states, &lineage),
    );
    let done = Conversion {
        base: head.to_string(),
        migration: migration.name.clone(),
        event: event.name.clone(),
        snapshot: snapshot.name.clone(),
        states,
        lineage,
        equivalences,
        objects: Vec::new(),
    };
    objects.extend([migration, event, snapshot]);
    Ok(Conversion { objects, ..done })
}

fn refuse_damage(store: &Store) -> Result<()> {
    let damaged = fsck(store)?.into_iter().any(|finding| {
        matches!(
            finding,
            FsckFinding::HashMismatch { .. } | FsckFinding::MissingParent { .. }
        )
    });
    if damaged {
        return Err(error(
            OutcomeCode::StoreIntegrity,
            "the store holds damaged objects or a broken history, so it was not migrated; `napl fsck` names them",
        ));
    }
    Ok(())
}

fn behind(store: &Store) -> Option<String> {
    let head = store.head().ok()??;
    let contract = snapshot_contract(store, &head).ok()?;
    (contract < CONTRACT_VERSION).then_some(head)
}

fn convert_locked(store: &Store) -> Result<Option<Conversion>> {
    crate::commit::recover(store)?;
    let Some(head) = behind(store) else {
        return Ok(None);
    };
    refuse_damage(store)?;
    let converted = convert(store, &head, &discover_sources(&store.workspace)?)?;
    for object in &converted.objects {
        disk::publish(store, object.kind, &object.payload, OWNER)?;
    }
    disk::compare_and_set_head(store, Some(&head), &converted.snapshot)?;
    Ok(Some(converted))
}

fn convert_head(workspace: &Path) -> Result<Option<Conversion>> {
    if behind(&disk::open(workspace)).is_none() {
        return Ok(None);
    }
    let store = disk::skeleton(workspace)?;
    let publication = disk::hold_publication(&store)?;
    let pointer = disk::take_lock(&store, POINTER_LOCK)?;
    let converted = convert_locked(&store);
    disk::release_lock(pointer)?;
    let converted = converted?;
    drop(publication);
    crate::porcelain::repack_if_loose(&store)?;
    Ok(converted)
}

/// Bring a branch to the contract this binary writes before its first write.
///
/// The pin is the team's switch: a branch whose pin does not say contract 5 is
/// refused here with the migrate hint, and one whose pin does is converted.
pub fn before_a_write(workspace: &Path) -> Result<()> {
    let pin = requires::check(workspace);
    if matches!(pin, Pin::Behind { .. }) {
        return Err(requires::refusal(&pin));
    }
    if behind(&disk::open(workspace)).is_none() {
        return Ok(());
    }
    if pin != Pin::Ok {
        return Err(requires::refusal(&pin));
    }
    convert_head(workspace).map(|_| ())
}

fn migrate(workspace: &Path) -> Result<Value> {
    let converted = convert_head(workspace)?;
    let pinned = requires::raise(workspace)?;
    let mut stage: Vec<&str> = Vec::new();
    if converted.is_some() {
        stage.push(STORE_DIR);
    }
    if pinned {
        stage.push(PIN_FILE);
    }
    let mut report = json!({
        "contractVersion": CONTRACT_VERSION,
        "head": disk::open(workspace).head()?,
        "outcome": if stage.is_empty() { "unchanged" } else { "migrated" },
        "pin": {"contract": CONTRACT_VERSION, "path": PIN_FILE, "written": pinned},
        "stage": stage,
    });
    if let Some(converted) = converted {
        report["migration"] = json!({
            "base": converted.base,
            "equivalences": converted.equivalences.len() as u64,
            "from": MIGRATED_FROM,
            "object": converted.migration,
            "to": CONTRACT_VERSION,
        });
    }
    Ok(report)
}

fn procedure() -> Value {
    json!([
        {
            "command": "napl --version",
            "step": format!("every teammate installs a napl that writes contract {CONTRACT_VERSION}; it reads a contract {MIGRATED_FROM} branch as it is and refuses to write one"),
        },
        {
            "command": "napl migrate",
            "step": format!("one pull request converts the main branch and raises the pin; it commits {STORE_DIR} and {PIN_FILE}, and touches no module"),
        },
        {
            "command": "napl merge --repair-head --theirs \"$(git show MERGE_HEAD:.napl/store/HEAD)\"",
            "step": format!("each open branch merges the main branch once that lands: where git stops on {STORE_DIR}/HEAD this converts the older side and joins the two, and otherwise the raised pin lets the branch's next write convert it"),
        },
        {
            "command": "napl fsck",
            "step": format!("the pull request check refuses a contract {MIGRATED_FROM} transition an older napl wrote on a migrated branch"),
        },
    ])
}

fn plan(workspace: &Path) -> Result<Value> {
    let store = disk::open(workspace);
    let head = store.head()?;
    let unmerged = unmerged_snapshots(&store, head.as_deref())?;
    let mut tips: Vec<Value> = Vec::new();
    for tip in unmerged_tips(&store, &unmerged) {
        tips.push(json!({"contract": snapshot_contract(&store, &tip)?, "head": tip}));
    }
    let modules = head_states(&store, head.as_deref())?.len();
    let packs = napl_store::store_io::pack_names(&store.root)
        .map_err(crate::maintenance::pack_store_error)?
        .len();
    let contract = head
        .as_deref()
        .map(|head| snapshot_contract(&store, head))
        .transpose()?;
    let conversion = match behind(&store) {
        Some(head) => {
            let converted = convert(&store, &head, &discover_sources(workspace)?)?;
            let bytes: usize = converted
                .objects
                .iter()
                .map(|object| envelope_bytes(object.kind, &object.payload).len())
                .sum();
            json!({
                "equivalences": converted.equivalences.len() as u64,
                "estimatedBytes": bytes as u64,
                "objects": converted.objects.len() as u64,
            })
        }
        None => Value::Null,
    };
    Ok(json!({
        "branch": {
            "contract": contract,
            "head": head,
            "modules": modules as u64,
            "objects": store.names()?.len() as u64,
            "packs": packs as u64,
        },
        "contractVersion": CONTRACT_VERSION,
        "conversion": conversion,
        "outcome": "plan",
        "pin": {"contract": requires::pinned_contract(workspace), "path": PIN_FILE},
        "procedure": procedure(),
        "unmergedTips": tips,
    }))
}

fn run_migrate(cwd: &Path, args: &[String]) -> Result<CliResult> {
    let workspace = resolve_workspace(cwd, args)?;
    let report = if has_switch(args, "--plan") {
        plan(&workspace)?
    } else {
        migrate(&workspace)?
    };
    Ok(CliResult {
        stdout: canonical_bytes(&report),
        exit_code: 0,
    })
}
