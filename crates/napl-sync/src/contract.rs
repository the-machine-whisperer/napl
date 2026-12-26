use serde_json::json;

use crate::closure::Load;
use crate::objects::parse;
use crate::outcome::{Failure, Result, EXIT_CONTRACT};

pub const CONTRACT: u32 = napl::version::CONTRACT_VERSION;

pub fn require_current(head: &str, load: &mut Load<'_>) -> Result<()> {
    let Some(bytes) = load(head)? else {
        return Ok(());
    };
    let held = parse(head, bytes)?.value()?["contractVersion"]
        .as_u64()
        .filter(|held| *held < u64::from(CONTRACT));
    match held {
        None => Ok(()),
        Some(held) => Err(Failure::new(
            "unsupported-version",
            EXIT_CONTRACT,
            format!(
                "the store is written at contract {held} and only contract {CONTRACT} syncs; run `napl migrate`, commit .napl/store and try again"
            ),
        )
        .with("storeContract", json!(held))
        .with("requiredContract", json!(CONTRACT))
        .with("hint", json!("napl migrate"))),
    }
}
