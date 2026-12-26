use crate::error::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleKind {
    Generated,
    Anchored,
    Spec,
}

pub fn kind_of(_prompt_text: &str) -> Result<ModuleKind> {
    Ok(ModuleKind::Generated)
}

pub fn covers_of(_prompt_text: &str) -> Result<Vec<String>> {
    Ok(Vec::new())
}
