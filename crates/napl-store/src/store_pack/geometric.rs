use crate::store_io::{self, RepackOutcome, StoreIoError};
use std::collections::BTreeSet;
use std::path::Path;

/// The environment variable that overrides the shipped geometric base.
pub const BASE_ENV: &str = "NAPL_PROTO_PACK_BASE";

/// The geometric base a scheduled `gc` merges by when no override is set.
pub const SHIPPED_BASE: u64 = 2;

/// How many commits the shipped schedule lets pass between two `gc` runs.
pub const SHIPPED_GC_EVERY: u64 = 100;

/// Where the base in force came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseSource {
    /// The compiled-in shipped base.
    Shipped,
    /// The override named by [`BASE_ENV`].
    Environment,
}

impl BaseSource {
    /// The wire token of the source.
    pub fn as_wire(self) -> &'static str {
        match self {
            BaseSource::Shipped => "shipped",
            BaseSource::Environment => "env",
        }
    }
}

/// The `gc` schedule and the geometric base in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    /// Commits between two scheduled `gc` runs.
    pub gc_every: u64,
    /// The geometric base a `gc` merges by.
    pub base: u64,
    /// Where the base came from.
    pub base_source: BaseSource,
}

/// The schedule for an override value, the shipped base when there is none.
///
/// An override is a whole number of at least 2; anything else is refused
/// rather than silently replaced by the shipped base.
pub fn schedule_from(value: Option<&str>) -> Result<Schedule, String> {
    let (base, base_source) = match value {
        None => (SHIPPED_BASE, BaseSource::Shipped),
        Some(text) => match text.trim().parse::<u64>() {
            Ok(base) if base >= 2 => (base, BaseSource::Environment),
            _ => {
                return Err(format!(
                    "{BASE_ENV} must be a whole number of at least 2, got `{text}`"
                ))
            }
        },
    };
    Ok(Schedule {
        gc_every: SHIPPED_GC_EVERY,
        base,
        base_source,
    })
}

/// The schedule in force for this process.
pub fn schedule() -> Result<Schedule, String> {
    schedule_from(std::env::var(BASE_ENV).ok().as_deref())
}

/// A pack and the number of objects it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackWeight {
    /// The pack's name.
    pub pack: String,
    /// The number of objects its index names.
    pub objects: u64,
}

/// The packs a geometric merge rolls into one, smallest first.
///
/// Packs are ordered by object count. The largest suffix that already forms a
/// geometric progression by `base` is kept; every pack below it is rolled up,
/// and the roll keeps absorbing the next pack while that pack is smaller than
/// `base` times the roll. Fewer than two packs to roll means nothing to merge.
pub fn plan_geometric(packs: &[PackWeight], base: u64) -> Vec<String> {
    let mut sorted: Vec<&PackWeight> = packs.iter().collect();
    sorted.sort_by(|a, b| a.objects.cmp(&b.objects).then_with(|| a.pack.cmp(&b.pack)));
    let split = (1..sorted.len())
        .rev()
        .find(|index| sorted[*index].objects < base.saturating_mul(sorted[index - 1].objects))
        .unwrap_or(0);
    if split == 0 {
        return Vec::new();
    }
    let mut end = split;
    let mut rolled: u64 = sorted[..end].iter().map(|weight| weight.objects).sum();
    while end < sorted.len() && sorted[end].objects < base.saturating_mul(rolled) {
        rolled += sorted[end].objects;
        end += 1;
    }
    if end < 2 {
        return Vec::new();
    }
    sorted[..end]
        .iter()
        .map(|weight| weight.pack.clone())
        .collect()
}

/// What a scheduled `gc` did to the packs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackGc {
    /// The incremental pack of the loose objects, written first.
    pub loose: RepackOutcome,
    /// The packs the geometric merge rolled into one.
    pub rolled: Vec<String>,
    /// The merged pack.
    pub merged: RepackOutcome,
    /// How many packs the store holds afterwards.
    pub packs_after: usize,
}

fn nothing() -> RepackOutcome {
    RepackOutcome {
        pack: None,
        objects_packed: 0,
        files_removed: 0,
    }
}

fn weights(root: &Path) -> Result<Vec<PackWeight>, StoreIoError> {
    Ok(store_io::pack_object_counts(root)?
        .into_iter()
        .map(|(pack, objects)| PackWeight {
            pack,
            objects: objects as u64,
        })
        .collect())
}

/// Pack the loose objects, then merge the packs the geometric plan rolls up.
pub fn gc(
    root: &Path,
    reachable: &BTreeSet<String>,
    base: u64,
    owner_token: &str,
) -> Result<PackGc, StoreIoError> {
    let loose = store_io::pack_loose(root, reachable, owner_token)?;
    let rolled = plan_geometric(&weights(root)?, base);
    let merged = if rolled.is_empty() {
        nothing()
    } else {
        store_io::rewrite_packs(root, &rolled, reachable, owner_token)?
    };
    Ok(PackGc {
        loose,
        rolled,
        merged,
        packs_after: store_io::pack_names(root)?.len(),
    })
}

/// What [`gc`] would do, without touching the store. The merged pack is not
/// named because its members are not read.
pub fn plan_gc(
    root: &Path,
    reachable: &BTreeSet<String>,
    base: u64,
) -> Result<PackGc, StoreIoError> {
    let loose = store_io::plan_pack_loose(root, reachable)?;
    let mut packs = weights(root)?;
    if let Some(pack) = &loose.pack {
        packs.push(PackWeight {
            pack: pack.clone(),
            objects: loose.objects_packed as u64,
        });
    }
    let rolled = plan_geometric(&packs, base);
    let packs_after = packs.len() - rolled.len() + usize::from(!rolled.is_empty());
    Ok(PackGc {
        loose,
        rolled,
        merged: nothing(),
        packs_after,
    })
}
