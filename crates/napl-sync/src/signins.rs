use hyper::Method;
use serde_json::{json, Value};

use crate::auth::{not_logged_in, open_session, Session};
use crate::credentials::{CredentialStore, SignIn};
use crate::http::Http;
use crate::outcome::{unauthenticated, unavailable, Failure, Result, EXIT_REFUSED};

const PROJECT_ABSENT: &str = "project-absent";

pub enum Asked {
    Answered(Value),
    Gone(Failure),
    Unknown(Failure),
}

pub fn me(session: &Session<'_>) -> Result<Value> {
    let answer = session.send(Method::GET, "/v1/auth/me", None)?;
    if answer.status != 200 {
        return Err(Failure::new(
            "refused",
            EXIT_REFUSED,
            format!("the server answered {} to whoami", answer.status),
        ));
    }
    serde_json::from_slice(&answer.body)
        .map_err(|_| unavailable("the server answered something that is not JSON"))
}

fn reached(me: &Value) -> Vec<String> {
    me["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|held| held["project"].as_str().map(str::to_string))
        .collect()
}

fn remember(
    store: &dyn CredentialStore,
    server: &str,
    id: &str,
    principal: &Value,
    projects: &[String],
) {
    let _ = store
        .lock()
        .and_then(|_guard| store.remember(server, id, principal, projects));
}

pub fn ask(http: &Http, store: &dyn CredentialStore, server: &str, id: &str) -> Asked {
    let session = match open_session(http, store, server, id) {
        Ok(session) => session,
        Err(failure) if failure.extra.contains_key("keychainItem") => return Asked::Gone(failure),
        Err(failure) => return Asked::Unknown(failure),
    };
    match me(&session) {
        Ok(answer) => {
            remember(store, server, id, &answer["principal"], &reached(&answer));
            Asked::Answered(answer)
        }
        Err(failure) if session.ended() || failure.extra.contains_key("keychainItem") => {
            remember(store, server, id, &Value::Null, &[]);
            Asked::Gone(failure)
        }
        Err(failure) => Asked::Unknown(failure),
    }
}

fn covers(new: &Value, old: &Value) -> bool {
    let projects = reached(new);
    new["principal"] == old["principal"]
        && reached(old)
            .iter()
            .all(|project| projects.contains(project))
}

pub fn drop_replaced(
    http: &Http,
    store: &dyn CredentialStore,
    server: &str,
    new: &str,
    older: &[String],
) {
    let new = match ask(http, store, server, new) {
        Asked::Answered(answer) => Some(answer),
        Asked::Gone(_) | Asked::Unknown(_) => None,
    };
    for id in older {
        let replaced = match ask(http, store, server, id) {
            Asked::Gone(_) => true,
            Asked::Answered(old) => new.as_ref().is_some_and(|new| covers(new, &old)),
            Asked::Unknown(_) => false,
        };
        if replaced {
            let _ = store.lock().and_then(|_guard| store.remove(server, id));
        }
    }
}

fn server_has_no_such_project(failure: &Failure) -> bool {
    failure
        .extra
        .get("serverOutcome")
        .is_some_and(|outcome| outcome == PROJECT_ABSENT)
}

fn lacks(failure: &Failure) -> bool {
    failure.outcome == "unauthenticated" || server_has_no_such_project(failure)
}

fn unreadable(failure: &Failure) -> bool {
    failure.extra.contains_key("keychain")
}

fn hint(server: &str, project: &str) -> String {
    format!(
        "no sign-in of {server} reaches the project {project}; run napl-sync login --server {server}"
    )
}

fn named(mut failure: Failure, server: &str, project: Option<&str>) -> Failure {
    let Some(project) = project else {
        return failure;
    };
    if !lacks(&failure) || unreadable(&failure) {
        return failure;
    }
    failure.detail = hint(server, project);
    failure.with("project", json!(project))
}

fn out_of_reach(server: &str, project: &str) -> Failure {
    Failure::new("refused", EXIT_REFUSED, hint(server, project))
        .with("serverOutcome", json!(PROJECT_ABSENT))
        .with("status", json!(404))
        .with("project", json!(project))
}

struct Search<'a> {
    http: &'a Http,
    store: &'a dyn CredentialStore,
    server: &'a str,
    project: Option<&'a str>,
    held: Vec<SignIn>,
    tried: Vec<String>,
    alive: bool,
    unanswered: Option<Failure>,
    last: Option<Failure>,
}

impl Search<'_> {
    fn next(&mut self) -> Option<String> {
        let tried = &self.tried;
        let mut left = self
            .held
            .iter()
            .rev()
            .filter(|sign_in| !tried.contains(&sign_in.id));
        let Some(project) = self.project else {
            return left.next().map(|sign_in| sign_in.id.clone());
        };
        if let Some(sign_in) = left.clone().find(|sign_in| sign_in.reaches(project)) {
            return Some(sign_in.id.clone());
        }
        for sign_in in left {
            match ask(self.http, self.store, self.server, &sign_in.id) {
                Asked::Answered(answer) if reached(&answer).iter().any(|one| one == project) => {
                    return Some(sign_in.id.clone())
                }
                Asked::Answered(_) => self.alive = true,
                Asked::Gone(_) => {}
                Asked::Unknown(failure) => {
                    self.unanswered.get_or_insert(failure);
                }
            }
        }
        None
    }

    fn failed(&mut self, id: String, failure: Failure) {
        if server_has_no_such_project(&failure) {
            ask(self.http, self.store, self.server, &id);
            self.alive = true;
        }
        if unreadable(&failure) {
            self.unanswered.get_or_insert(failure.clone());
        }
        self.tried.push(id);
        self.last = Some(failure);
    }

    fn give_up(self) -> Failure {
        if let Some(failure) = self.unanswered {
            return failure;
        }
        match (self.project, self.last) {
            (Some(project), _) if self.alive => out_of_reach(self.server, project),
            (Some(project), _) => {
                unauthenticated(hint(self.server, project)).with("project", json!(project))
            }
            (None, Some(failure)) => failure,
            (None, None) => not_logged_in(self.server),
        }
    }
}

pub fn signed_in<T>(
    http: &Http,
    store: &dyn CredentialStore,
    server: &str,
    project: Option<&str>,
    act: &mut dyn FnMut(&Session<'_>) -> Result<T>,
) -> Result<T> {
    let held = store.sign_ins(server)?;
    let mut run =
        |id: &str| open_session(http, store, server, id).and_then(|session| act(&session));
    match held.as_slice() {
        [] => Err(match project {
            Some(project) => unauthenticated(format!(
                "not logged in to {server}, which the project {project} needs; run napl-sync login --server {server}"
            ))
            .with("project", json!(project)),
            None => not_logged_in(server),
        }),
        [only] => run(&only.id).map_err(|failure| named(failure, server, project)),
        _ => {
            let mut search = Search {
                http,
                store,
                server,
                project,
                held,
                tried: Vec::new(),
                alive: false,
                unanswered: None,
                last: None,
            };
            while let Some(id) = search.next() {
                match run(&id) {
                    Err(failure) if lacks(&failure) => search.failed(id, failure),
                    other => return other,
                }
            }
            Err(search.give_up())
        }
    }
}
