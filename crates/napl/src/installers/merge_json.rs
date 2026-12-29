use serde_json::Value;

use super::harness::{HookEntry, Setting};
use super::json_doc::{
    append_element, append_member, inner, is_empty, lookup, member, member_index, parse,
    remove_entry, replace_inner, replace_string, value_of, Body, Node, Tree,
};
use super::record::Record;

const HOOKS_KEY: &str = "hooks";

type Edit<T> = std::result::Result<T, String>;

fn keys(path: &[&str]) -> Vec<String> {
    path.iter().map(|key| key.to_string()).collect()
}

fn parent_of(path: &[String]) -> (&[String], &str) {
    let split = path.len().saturating_sub(1);
    (&path[..split], path.get(split).map_or("", String::as_str))
}

fn found(document: &str, path: &[String]) -> Edit<Option<Tree>> {
    let tree = parse(document)?;
    Ok(lookup(&tree, path).cloned())
}

pub fn runs(text: &str, command: &str) -> bool {
    let boundary = |c: Option<char>| {
        c.is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '{' | '}' | '"' | '\'' | '/'))
    };
    text.match_indices(command).any(|(at, _)| {
        boundary(text[..at].chars().next_back())
            && boundary(text[at + command.len()..].chars().next())
    })
}

pub fn mentions(value: &Value, command: &str) -> bool {
    match value {
        Value::String(text) => runs(text, command),
        Value::Array(items) => items.iter().any(|item| mentions(item, command)),
        Value::Object(members) => members.values().any(|item| mentions(item, command)),
        _ => false,
    }
}

pub fn carries(value: &Value, command: &str) -> bool {
    match value {
        Value::String(text) => text == command,
        Value::Array(items) => items.iter().any(|item| carries(item, command)),
        Value::Object(members) => members.values().any(|item| carries(item, command)),
        _ => false,
    }
}

fn outdated<'a>(
    document: &str,
    tree: &Tree,
    upgrades: &'a [(String, String)],
) -> Option<(Tree, &'a str)> {
    match &tree.body {
        Body::Array(items) => items
            .iter()
            .find_map(|item| outdated(document, item, upgrades)),
        Body::Object(members) => members
            .iter()
            .find_map(|member| outdated(document, &member.value, upgrades)),
        Body::Scalar => {
            let held = value_of(document, tree);
            upgrades
                .iter()
                .find(|(old, _)| held.as_str() == Some(old.as_str()))
                .map(|(_, new)| (tree.clone(), new.as_str()))
        }
    }
}

fn upgrade(mut document: String, at: &[String], upgrades: &[(String, String)]) -> Edit<String> {
    while let Some(tree) = found(&document, at)? {
        let Some((stale, new)) = outdated(&document, &tree, upgrades) else {
            break;
        };
        document = replace_string(&document, &stale, new);
    }
    Ok(document)
}

fn renew(document: String, at: &[String], hook: &HookEntry) -> Edit<String> {
    let Some(Tree {
        body: Body::Array(groups),
        ..
    }) = found(&document, at)?
    else {
        return Ok(document);
    };
    let Some(group) = groups
        .iter()
        .rfind(|group| mentions(&value_of(&document, group), &hook.command))
    else {
        return Ok(document);
    };
    let held = value_of(&document, group);
    let only_napl = held[HOOKS_KEY].as_array().is_some_and(|handlers| {
        handlers.iter().all(|handler| {
            hook.upgrades
                .iter()
                .any(|(_, line)| handler["command"].as_str() == Some(line.as_str()))
        })
    });
    let renewed = hook.renews.iter().find(|(old, _)| held["matcher"] == *old);
    match (member(group, "matcher"), renewed) {
        (Some(tree), Some((_, new))) if only_napl => Ok(replace_string(&document, tree, new)),
        _ => Ok(document),
    }
}

fn shaped(document: &str, path: &[String], last_is_array: bool) -> Edit<()> {
    let tree = parse(document)?;
    let mut node = &tree;
    for (index, key) in path.iter().enumerate() {
        if !matches!(node.body, Body::Object(_)) {
            return Err(format!("{} is not an object", path[..index].join(".")));
        }
        match member(node, key) {
            Some(next) => node = next,
            None => return Ok(()),
        }
    }
    let fits = if last_is_array {
        matches!(node.body, Body::Array(_))
    } else {
        matches!(node.body, Body::Object(_))
    };
    let name = if path.is_empty() {
        "the document".to_string()
    } else {
        path.join(".")
    };
    let wanted = if last_is_array {
        "an array"
    } else {
        "an object"
    };
    fits.then_some(()).ok_or(format!("{name} is not {wanted}"))
}

fn note_emptied(document: &str, path: &[String], record: &mut Record) -> Edit<()> {
    let known = record.containers.iter().any(|made| made == path)
        || record.emptied.iter().any(|(held, _)| held == path);
    if known {
        return Ok(());
    }
    if let Some(tree) = found(document, path)? {
        if is_empty(&tree) {
            record.emptied.push((path.to_vec(), inner(document, &tree)));
        }
    }
    Ok(())
}

fn ensure(
    mut document: String,
    path: &[String],
    last_is_array: bool,
    record: &mut Record,
) -> Edit<String> {
    for length in 1..=path.len() {
        let prefix = &path[..length];
        if found(&document, prefix)?.is_some() {
            continue;
        }
        let (parent, key) = parent_of(prefix);
        note_emptied(&document, parent, record)?;
        let empty = if length == path.len() && last_is_array {
            Node::Arr(Vec::new())
        } else {
            Node::Obj(Vec::new())
        };
        document = append_member(&document, parent, key, &empty)?;
        if !record.containers.iter().any(|made| made == prefix) {
            record.containers.push(prefix.to_vec());
        }
    }
    Ok(document)
}

fn remember<T: PartialEq>(list: &mut Vec<T>, entry: T) {
    if !list.contains(&entry) {
        list.push(entry);
    }
}

pub fn add(
    original: &str,
    settings: &[Setting],
    hooks: &[HookEntry],
    record: &mut Record,
) -> Edit<(String, Vec<String>)> {
    let mut document = original.to_string();
    let mut differs = Vec::new();
    shaped(&document, &[], false)?;
    for setting in settings {
        let parent = keys(&setting.parent);
        shaped(&document, &parent, false)?;
    }
    for hook in hooks {
        shaped(&document, &keys(&[HOOKS_KEY, hook.native]), true)?;
    }
    for setting in settings {
        let parent = keys(&setting.parent);
        let mut at = parent.clone();
        at.push(setting.key.to_string());
        if let Some(tree) = found(&document, &at)? {
            if value_of(&document, &tree) != setting.value.to_value() {
                differs.push(at.join("."));
            }
            continue;
        }
        document = ensure(document, &parent, false, record)?;
        note_emptied(&document, &parent, record)?;
        document = append_member(&document, &parent, setting.key, &setting.value)?;
        remember(
            &mut record.members,
            (parent, setting.key.to_string(), setting.value.to_value()),
        );
    }
    for hook in hooks {
        let at = keys(&[HOOKS_KEY, hook.native]);
        document = upgrade(document, &at, &hook.upgrades)?;
        let added_by_napl = record
            .hooks
            .iter()
            .any(|(held, command)| *held == at && *command == hook.command);
        if added_by_napl {
            document = renew(document, &at, hook)?;
        }
        if let Some(tree) = found(&document, &at)? {
            if mentions(&value_of(&document, &tree), &hook.command) {
                continue;
            }
        }
        document = ensure(document, &at, true, record)?;
        note_emptied(&document, &at, record)?;
        document = append_element(&document, &at, &hook.node)?;
        remember(&mut record.hooks, (at, hook.command.clone()));
    }
    Ok((document, differs))
}

fn emptied_inner<'a>(record: &'a Record, path: &[String]) -> &'a str {
    record
        .emptied
        .iter()
        .find(|(held, _)| held == path)
        .map_or("", |(_, inner)| inner.as_str())
}

fn handler_index(document: &str, group: &[String], command: &str) -> Edit<Option<(usize, usize)>> {
    let mut at = group.to_vec();
    at.push(HOOKS_KEY.to_string());
    let Some(Tree {
        body: Body::Array(handlers),
        ..
    }) = found(document, &at)?
    else {
        return Ok(None);
    };
    Ok(handlers
        .iter()
        .position(|handler| mentions(&value_of(document, handler), command))
        .map(|index| (index, handlers.len())))
}

fn remove_hook(document: String, record: &Record, at: &[String], command: &str) -> Edit<String> {
    let Some(Tree {
        body: Body::Array(entries),
        ..
    }) = found(&document, at)?
    else {
        return Ok(document);
    };
    let Some(index) = entries
        .iter()
        .rposition(|entry| mentions(&value_of(&document, entry), command))
    else {
        return Ok(document);
    };
    let mut group = at.to_vec();
    group.push(index.to_string());
    match handler_index(&document, &group, command)? {
        Some((handler, count)) if count > 1 => {
            group.push(HOOKS_KEY.to_string());
            remove_entry(&document, &group, handler, "")
        }
        _ => remove_entry(&document, at, index, emptied_inner(record, at)),
    }
}

fn remove_member(document: String, record: &Record, parent: &[String], key: &str) -> Edit<String> {
    match member_index(&document, parent, key) {
        Some(index) => remove_entry(&document, parent, index, emptied_inner(record, parent)),
        None => Ok(document),
    }
}

fn untouched(document: &str, parent: &[String], key: &str, written: &Value) -> Edit<bool> {
    let mut at = parent.to_vec();
    at.push(key.to_string());
    Ok(found(document, &at)?.is_some_and(|tree| value_of(document, &tree) == *written))
}

pub fn take_back(original: &str, record: &Record) -> Edit<(String, Vec<String>)> {
    let mut document = original.to_string();
    let mut changed = Vec::new();
    parse(&document)?;
    for (at, command) in record.hooks.iter().rev() {
        document = remove_hook(document, record, at, command)?;
    }
    for (parent, key, value) in record.members.iter().rev() {
        if parent.is_empty() {
            continue;
        }
        if untouched(&document, parent, key, value)? {
            document = remove_member(document, record, parent, key)?;
        } else if member_index(&document, parent, key).is_some() {
            changed.push(format!("{}.{key}", parent.join(".")));
        }
    }
    let mut containers = record.containers.clone();
    containers.sort_by_key(|path| std::cmp::Reverse(path.len()));
    for path in containers {
        if found(&document, &path)?.is_some_and(|tree| is_empty(&tree)) {
            let (parent, key) = parent_of(&path);
            document = remove_member(document, record, parent, key)?;
        }
    }
    let hooks_left = found(&document, &[HOOKS_KEY.to_string()])?.is_some();
    for (parent, key, value) in record.members.iter().rev() {
        if parent.is_empty() && !hooks_left && untouched(&document, parent, key, value)? {
            document = remove_member(document, record, parent, key)?;
        }
    }
    for (path, held) in &record.emptied {
        if found(&document, path)?.is_some_and(|tree| is_empty(&tree)) {
            document = replace_inner(&document, path, held)?;
        }
    }
    Ok((document, changed))
}

pub fn is_bare(document: &str) -> bool {
    parse(document).is_ok_and(|tree| is_empty(&tree))
}
