use std::path::Path;

use crate::error::Result;
use crate::kinds::ModuleKind;
use crate::source::SourceModule;
use crate::workspace::covers_path;

const NOT_CODE: [&str; 11] = [
    "md", "mdx", "txt", "rst", "json", "yaml", "yml", "toml", "lock", "csv", "svg",
];

fn code_name(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_none_or(|extension| {
            !NOT_CODE
                .iter()
                .any(|other| other.eq_ignore_ascii_case(extension))
        })
}

fn in_a_module(workspace: &Path, sources: &[SourceModule], path: &str) -> bool {
    sources.iter().any(|source| match source.kind {
        ModuleKind::Anchored => covers_path(workspace, &source.covers, path),
        ModuleKind::Generated => Path::new(&source.path)
            .parent()
            .is_some_and(|cover| Path::new(path).starts_with(cover)),
        ModuleKind::Spec => false,
    })
}

pub fn outside_covers<'a>(
    workspace: &Path,
    sources: &[SourceModule],
    changed: impl IntoIterator<Item = &'a String>,
    held: impl Fn(&str) -> Result<Option<Vec<u8>>>,
) -> Result<Vec<String>> {
    if !sources
        .iter()
        .any(|source| source.kind == ModuleKind::Anchored)
    {
        return Ok(Vec::new());
    }
    let anything = ["**".to_string()];
    let mut found = Vec::new();
    for path in changed {
        if code_name(path)
            && covers_path(workspace, &anything, path)
            && !in_a_module(workspace, sources, path)
            && held(path)?.is_some_and(|bytes| !bytes.contains(&0))
        {
            found.push(path.clone());
        }
    }
    Ok(found)
}
