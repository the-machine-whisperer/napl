//! The JSON shape of sides and outcomes, as the golden fixtures write them.

use serde_json::{json, Map, Value};

use super::engine::{Conflict, Generated, ModuleInput, Modules, Outcome};

fn generated_json(generated: Option<&Generated>) -> Value {
    generated.map_or(Value::Null, |files| json!(files))
}

fn module_json(module: &ModuleInput) -> Value {
    let mut out = Map::new();
    out.insert("source".into(), json!(module.source));
    if let Some(files) = &module.generated {
        out.insert("generated".into(), json!(files));
    }
    Value::Object(out)
}

/// A side's modules as `{"modules": {path: {source, generated?}}}`.
pub fn modules_json(modules: &Modules) -> Value {
    let entries: Map<String, Value> = modules
        .iter()
        .map(|(path, module)| (path.clone(), module_json(module)))
        .collect();
    json!({ "modules": entries })
}

fn generated_from(value: &Value) -> Option<Generated> {
    let files = value.as_object()?;
    files
        .iter()
        .map(|(path, text)| Some((path.clone(), text.as_str()?.to_string())))
        .collect()
}

/// Read a side back from `{"modules": {...}}`, or `None` when the shape is wrong.
pub fn modules_from_json(side: &Value) -> Option<Modules> {
    let modules = side.get("modules")?.as_object()?;
    let mut out = Modules::new();
    for (path, module) in modules {
        let source = module.get("source")?.as_str()?.to_string();
        let generated = match module.get("generated") {
            Some(files) => Some(generated_from(files)?),
            None => None,
        };
        out.insert(path.clone(), ModuleInput { source, generated });
    }
    Some(out)
}

/// One conflict's JSON entry.
pub fn conflict_json(conflict: &Conflict) -> Value {
    let mut out = Map::new();
    out.insert("module".into(), json!(conflict.module()));
    out.insert("level".into(), json!(conflict.level()));
    match conflict {
        Conflict::Sentence { atom_index, sub_index, base, ours, theirs, .. } => {
            out.insert("atomIndex".into(), json!(atom_index));
            out.insert("subIndex".into(), json!(sub_index));
            out.insert("base".into(), json!(base));
            out.insert("ours".into(), json!(ours));
            out.insert("theirs".into(), json!(theirs));
        }
        Conflict::Atom { atom_index, base, ours, theirs, .. } => {
            out.insert("atomIndex".into(), json!(atom_index));
            out.insert("base".into(), json!(base));
            out.insert("ours".into(), json!(ours));
            out.insert("theirs".into(), json!(theirs));
        }
        Conflict::FrontmatterScalar { atom_index, field, base, ours, theirs, .. } => {
            out.insert("atomIndex".into(), json!(atom_index));
            out.insert("field".into(), json!(field));
            out.insert("base".into(), json!(base));
            out.insert("ours".into(), json!(ours));
            out.insert("theirs".into(), json!(theirs));
        }
        Conflict::Generated { base, ours, theirs, .. } => {
            out.insert("base".into(), generated_json(base.as_ref()));
            out.insert("ours".into(), generated_json(ours.as_ref()));
            out.insert("theirs".into(), generated_json(theirs.as_ref()));
        }
        Conflict::Module { base, ours, theirs, .. } => {
            out.insert("base".into(), json!(base));
            out.insert("ours".into(), json!(ours));
            out.insert("theirs".into(), json!(theirs));
        }
    }
    Value::Object(out)
}

/// An outcome as the golden fixtures' `expected` writes it.
pub fn outcome_json(outcome: &Outcome) -> Value {
    match outcome {
        Outcome::Merged(modules) => {
            let mut out = modules_json(modules);
            out["outcome"] = json!("merged");
            out["parents"] = json!("ours+theirs");
            out
        }
        Outcome::Conflicted { conflicts, merged } => json!({
            "conflicts": conflicts.iter().map(conflict_json).collect::<Vec<Value>>(),
            "merged": modules_json(merged),
            "outcome": "conflict",
        }),
    }
}
