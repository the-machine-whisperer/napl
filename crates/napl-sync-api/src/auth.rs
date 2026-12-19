#![cfg(feature = "proto")]

use crate::db::Db;
use crate::envelope::sha256_hex;
use crate::wire::{project_absent, unauthenticated, SyncError};
use axum::http::HeaderMap;
use std::collections::HashMap;
use std::sync::Mutex;

const OPEN_ORG: &str = "open";
const PROJECT_MAX: usize = 128;
const TOKEN_BYTES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Open,
    Token,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub org: String,
    pub actor: String,
}

pub struct Auth {
    mode: AuthMode,
    known: Mutex<HashMap<String, String>>,
}

pub fn project_name_ok(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= PROJECT_MAX
        && project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub fn token_hash(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

pub fn mint_token() -> Result<String, String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|error| format!("no randomness: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get("authorization")?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty()).then(|| token.trim())
}

impl Auth {
    pub fn new(mode: AuthMode) -> Auth {
        Auth {
            mode,
            known: Mutex::new(HashMap::new()),
        }
    }

    pub async fn principal(&self, db: &Db, headers: &HeaderMap, project: &str) -> Result<Principal, SyncError> {
        match self.mode {
            AuthMode::Open => self.open(db, project).await,
            AuthMode::Token => Self::token(db, headers, project).await,
        }
    }

    async fn open(&self, db: &Db, project: &str) -> Result<Principal, SyncError> {
        if !project_name_ok(project) {
            return Err(project_absent());
        }
        let cached = self.known.lock().ok().and_then(|known| known.get(project).cloned());
        let org = match cached {
            Some(org) => org,
            None => {
                let org = db.ensure_project(project, OPEN_ORG).await?;
                if let Ok(mut known) = self.known.lock() {
                    known.insert(project.to_string(), org.clone());
                }
                org
            }
        };
        Ok(Principal {
            org,
            actor: "anonymous".to_string(),
        })
    }

    async fn token(db: &Db, headers: &HeaderMap, project: &str) -> Result<Principal, SyncError> {
        let token = bearer(headers).ok_or_else(unauthenticated)?;
        let hash = token_hash(token);
        let (owned, org) = db.project_of_token(&hash).await?.ok_or_else(unauthenticated)?;
        if owned != project {
            return Err(project_absent());
        }
        Ok(Principal {
            org,
            actor: format!("token:{}", &hash[..8]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_names_follow_the_id_grammar() {
        assert!(project_name_ok("rig-p1"));
        assert!(!project_name_ok(""));
        assert!(!project_name_ok("a/b"));
        assert!(!project_name_ok(&"a".repeat(129)));
    }

    #[test]
    fn a_minted_token_is_64_hex_and_hashes_deterministically() {
        let token = mint_token().expect("randomness");
        assert_eq!(token.len(), 64);
        assert_eq!(token_hash(&token), token_hash(&token));
        assert_ne!(token_hash(&token), token);
    }

    #[test]
    fn the_bearer_header_is_parsed_case_insensitively() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "bearer abc".parse().expect("header"));
        assert_eq!(bearer(&headers), Some("abc"));
        headers.insert("authorization", "Basic abc".parse().expect("header"));
        assert_eq!(bearer(&headers), None);
    }
}
