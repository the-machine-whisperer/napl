use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use napl_store::store_hash::ObjectKind;
use napl_store::store_io::{load_pack_index, pack_names, read_object, PackIndex};

use crate::objects::{self, edges, syncable, Need, Object};
use crate::outcome::{integrity, Result};

#[derive(Debug, Default)]
pub struct Closure {
    pub objects: Vec<Object>,
    pub promised: BTreeMap<String, Vec<String>>,
    pub names: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gaps {
    Fail,
    Skip,
}

pub type Load<'a> = dyn FnMut(&str) -> Result<Option<Vec<u8>>> + 'a;

struct Pack {
    bytes: Vec<u8>,
    index: PackIndex,
}

fn store_error(error: napl_store::store_io::StoreIoError) -> crate::outcome::Failure {
    integrity(error.to_string())
}

fn optional(path: &PathBuf) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(crate::outcome::io_error(path, &error)),
    }
}

fn open_packs(store: &Path) -> Result<Vec<Pack>> {
    let mut packs = Vec::new();
    for name in pack_names(store).map_err(store_error)? {
        let index = load_pack_index(store, &name).map_err(store_error)?;
        let path = store
            .join("objects")
            .join("pack")
            .join(format!("pack-{name}.naplpack"));
        if let Some(bytes) = optional(&path)? {
            packs.push(Pack { bytes, index });
        }
    }
    Ok(packs)
}

fn packed(packs: &[Pack], name: &str) -> Option<Vec<u8>> {
    packs.iter().find_map(|pack| {
        let slice = pack.index.get(name)?;
        let start = usize::try_from(slice.offset).ok()?;
        let end = start.checked_add(usize::try_from(slice.length).ok()?)?;
        pack.bytes.get(start..end).map(<[u8]>::to_vec)
    })
}

pub fn local_loader(store: &Path) -> impl FnMut(&str) -> Result<Option<Vec<u8>>> + '_ {
    let mut packs: Option<Vec<Pack>> = None;
    move |name| {
        if !objects::is_hash(name) {
            return Ok(None);
        }
        let loose = store.join("objects").join(&name[..2]).join(&name[2..]);
        if let Some(bytes) = optional(&loose)? {
            return Ok(Some(bytes));
        }
        let loaded = match packs.take() {
            Some(loaded) => loaded,
            None => open_packs(store)?,
        };
        let found = packed(&loaded, name);
        packs = Some(loaded);
        match found {
            Some(bytes) => Ok(Some(bytes)),
            None => read_object(store, name).map_err(store_error),
        }
    }
}

pub fn head_of(store: &Path) -> Result<Option<String>> {
    match fs::read_to_string(store.join("HEAD")) {
        Ok(text) if text.trim().is_empty() => Ok(None),
        Ok(text) if objects::is_hash(text.trim()) => Ok(Some(text.trim().to_string())),
        Ok(_) => Err(integrity(format!(
            "{} does not name one snapshot; resolve it before syncing",
            store.join("HEAD").display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(crate::outcome::io_error(&store.join("HEAD"), &error)),
    }
}

enum Frame {
    Visit(String),
    Emit(Object, Vec<String>, Vec<String>),
}

pub fn walk(roots: &[String], load: &mut Load<'_>, gaps: Gaps) -> Result<Closure> {
    let mut closure = Closure::default();
    let mut stack: Vec<Frame> = roots.iter().rev().cloned().map(Frame::Visit).collect();
    let mut attributions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut emitted: Vec<(Object, Vec<String>)> = Vec::new();
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Emit(object, promised, attributed) => {
                for name in attributed {
                    attributions
                        .entry(name)
                        .or_default()
                        .push(object.name.clone());
                }
                emitted.push((object, promised));
            }
            Frame::Visit(name) => {
                if !closure.names.insert(name.clone()) {
                    continue;
                }
                let Some(bytes) = load(&name)? else {
                    closure.names.remove(&name);
                    match gaps {
                        Gaps::Skip => continue,
                        Gaps::Fail => {
                            return Err(integrity(format!(
                                "object {name} is referenced but not stored"
                            )));
                        }
                    }
                };
                let object = objects::parse(&name, bytes)?;
                let found = edges(&object)?;
                let pick = |need: Need| {
                    found
                        .iter()
                        .filter(move |edge| edge.need == need)
                        .map(|edge| edge.name.clone())
                        .collect::<Vec<String>>()
                };
                let (children, promised, attributed) = (
                    pick(Need::Required),
                    pick(Need::Promised),
                    pick(Need::Attribution),
                );
                stack.push(Frame::Emit(object, promised, attributed));
                stack.extend(children.into_iter().rev().map(Frame::Visit));
            }
        }
    }
    let mut leaves = Vec::new();
    for (name, holders) in attributions {
        if closure.names.contains(&name) {
            continue;
        }
        let object = match load(&name)? {
            Some(bytes) => Some(objects::parse(&name, bytes)?),
            None => None,
        };
        match object.filter(|object| syncable(object.kind)) {
            Some(object) => {
                closure.names.insert(name);
                leaves.push((object, Vec::new()));
            }
            None => {
                for holder in holders {
                    if let Some((_, promised)) =
                        emitted.iter_mut().find(|(object, _)| object.name == holder)
                    {
                        promised.push(name.clone());
                    }
                }
            }
        }
    }
    for (object, promised) in leaves.into_iter().chain(emitted) {
        let outside: Vec<String> = promised
            .into_iter()
            .filter(|name| !closure.names.contains(name))
            .collect();
        if !outside.is_empty() {
            closure.promised.insert(object.name.clone(), outside);
        }
        closure.objects.push(object);
    }
    Ok(closure)
}

fn event_of(name: &str, load: &mut Load<'_>) -> Result<Option<String>> {
    let Some(bytes) = load(name)? else {
        return Ok(None);
    };
    let object = objects::parse(name, bytes)?;
    Ok(if object.kind == ObjectKind::Snapshot {
        object.value()?["event"].as_str().map(str::to_string)
    } else {
        None
    })
}

pub fn is_ancestor(ancestor: &str, descendant: &str, load: &mut Load<'_>) -> Result<bool> {
    if ancestor == descendant {
        return Ok(false);
    }
    let wanted_event = event_of(ancestor, load)?;
    let own_event = event_of(descendant, load)?;
    let wanted_event = wanted_event.filter(|event| Some(event) != own_event.as_ref());
    let mut queue: VecDeque<String> = VecDeque::from([descendant.to_string()]);
    let mut seen = BTreeSet::new();
    while let Some(name) = queue.pop_front() {
        if name == ancestor || Some(&name) == wanted_event.as_ref() {
            return Ok(true);
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(bytes) = load(&name)? else { continue };
        let object = objects::parse(&name, bytes)?;
        let value = if matches!(object.kind, ObjectKind::Snapshot | ObjectKind::Event) {
            object.value()?
        } else {
            continue;
        };
        let parents = value["parents"].as_array().into_iter().flatten();
        queue.extend(parents.filter_map(|parent| parent.as_str().map(str::to_string)));
        if object.kind == ObjectKind::Snapshot {
            queue.extend(value["event"].as_str().map(str::to_string));
        }
    }
    Ok(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    Same,
    Ahead,
    Behind,
    Diverged,
}

impl Relation {
    pub fn as_str(self) -> &'static str {
        match self {
            Relation::Same => "same",
            Relation::Ahead => "ahead",
            Relation::Behind => "behind",
            Relation::Diverged => "diverged",
        }
    }
}

pub fn relate(local: Option<&str>, remote: Option<&str>, load: &mut Load<'_>) -> Result<Relation> {
    Ok(match (local, remote) {
        (None, None) => Relation::Same,
        (Some(_), None) => Relation::Ahead,
        (None, Some(_)) => Relation::Behind,
        (Some(local), Some(remote)) if local == remote => Relation::Same,
        (Some(local), Some(remote)) => {
            if is_ancestor(remote, local, load)? {
                Relation::Ahead
            } else if is_ancestor(local, remote, load)? {
                Relation::Behind
            } else {
                Relation::Diverged
            }
        }
    })
}
