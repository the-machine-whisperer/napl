//! The one page that acts: it signs a terminal in and, from an invitation,
//! makes a member. It never changes a spec.

use super::html::{self, code, escape, link, project_path, Chrome};
use super::{parameter, parameters, same_origin, signed_in, token_shaped, Served, FORM_LIMIT};
use crate::auth::Session;
use crate::invitation::{self, Accepted, Proof, Shown};
use crate::server::{percent_decode, read_body, App};
use crate::wire::SyncError;
use axum::body::Body;
use axum::http::request::Parts;

const FOOTER: &str = "<p>Change the spec with napl in your checkout.</p>";
const NO_CODE: &str = "Enter the code your terminal printed.";
const WRONG_CODE: &str =
    "That code is wrong or has expired. Check the code in your terminal and enter it again.";
const TOO_MANY: &str = "Too many wrong codes. Wait ten minutes and try again.";

fn framed(status: u16, title: &str, body: &str, principal: Option<&str>) -> Served {
    let chrome = Chrome {
        title,
        principal,
        project: None,
    };
    Served::new(status, html::framed(&chrome, body, FOOTER))
}

fn answered(mut served: Served, outcome: &'static str) -> Served {
    served.outcome = outcome;
    served
}

fn alert(error: Option<&str>) -> String {
    error.map_or_else(String::new, |said| {
        format!("<p class=\"error\" role=\"alert\">{}</p>", escape(said))
    })
}

fn code_form(action: &str, hidden: &str, required: bool, button: &str) -> String {
    let required = if required { " required" } else { "" };
    format!(
        "<form class=\"picker\" method=\"post\" action=\"{action}\">{hidden}\
         <label for=\"code\">Code from your terminal</label>\
         <input id=\"code\" name=\"code\" type=\"text\" autocomplete=\"off\" autocapitalize=\"characters\" spellcheck=\"false\"{required}>\
         <button type=\"submit\">{button}</button></form>"
    )
}

fn facts(shown: &Shown) -> String {
    let inviter = shown
        .invited_by
        .as_deref()
        .unwrap_or("the operator of this server");
    let role = if shown.member {
        format!("{}, which you hold already", shown.role.as_str())
    } else {
        shown.role.as_str().to_string()
    };
    format!(
        "<dl><dt>You will be signed in as</dt><dd><strong>{}</strong></dd>\
         <dt>Project</dt><dd>{}</dd><dt>Your role</dt><dd>{}</dd>\
         <dt>Invited by</dt><dd>{}</dd></dl>",
        escape(&shown.principal),
        escape(&shown.project),
        escape(&role),
        escape(inviter),
    )
}

/// What a sign-in opens, said before the button.
fn reach(limited_to: Option<&str>) -> String {
    limited_to.map_or_else(
        || "every project you belong to on this server".to_string(),
        |org| format!("only the projects of <strong>{}</strong>", escape(org)),
    )
}

fn sign_in_first(shown: &Shown) -> String {
    let principal = escape(&shown.principal);
    let known = match &shown.limited_to {
        Some(org) => format!(
            "<strong>{principal}</strong> is known in <strong>{}</strong> already, and an owner's link signs in new people only.",
            escape(org)
        ),
        None => format!("Someone is signed in to this server as <strong>{principal}</strong> already, so the link alone does not sign you in under that name."),
    };
    format!(
        "<p>{known} First sign this browser in as {principal}: run {} in a checkout where you are signed in and open the link it prints. \
         Then open this invitation again.</p><p>If you cannot sign in, ask the operator of this server.</p>",
        code("napl-sync web")
    )
}

fn offer(shown: &Shown, token: &str, server: &str) -> String {
    let principal = escape(&shown.principal);
    if shown.frozen {
        return "<p role=\"alert\">This project takes no changes for now, so it cannot be joined yet. Try this link again later.</p>".to_string();
    }
    if shown.proof == Proof::SignInFirst {
        return sign_in_first(shown);
    }
    let hidden = format!(
        "<input type=\"hidden\" name=\"invitation\" value=\"{}\">",
        escape(token)
    );
    let command = code(&format!("napl-sync login --server {server}"));
    let asked = format!(
        "<p>In your terminal run {command}. It prints a code. Enter only a code that your own terminal printed, \
         never one that someone sent you: the terminal that printed the code will be signed in as {principal}, and that sign-in opens {}.</p>",
        reach(shown.limited_to.as_deref())
    );
    if shown.proof == Proof::SignedIn {
        format!(
            "<p>This browser is signed in as {principal}. Leave the code empty to join without signing a terminal in.</p>{asked}{}",
            code_form("/app/join", &hidden, false, "Join")
        )
    } else {
        format!(
            "{asked}{}<p class=\"note\">This link works once.</p>",
            code_form("/app/join", &hidden, true, "Sign in and join")
        )
    }
}

fn gone() -> Served {
    let body = "<p>It has been used, has expired or was withdrawn. Ask the person who invited you for a new one.</p>";
    answered(
        framed(400, "This link does not work", body, None),
        "expired-token",
    )
}

fn refused_elsewhere() -> Served {
    let body = "<p>A request from another site cannot sign anyone in.</p>";
    answered(framed(403, "Refused", body, None), "forbidden")
}

async fn invited(
    app: &App,
    token: &str,
    session: Option<&Session>,
    status: u16,
    error: Option<&str>,
) -> Result<Served, SyncError> {
    let principal = session.map(|session| session.principal.as_str());
    Ok(match invitation::preview(&app.db, token, session).await? {
        Some(shown) => {
            let body = format!(
                "{}{}{}",
                alert(error),
                facts(&shown),
                offer(&shown, token, &app.settings.public_url)
            );
            framed(status, "Join a project", &body, principal)
        }
        None => gone(),
    })
}

fn own(session: &Session, status: u16, error: Option<&str>) -> Served {
    let principal = session.principal.as_str();
    let body = format!(
        "{}<p>This signs a terminal in as <strong>{}</strong>. Like your own sign-in, that opens {}.</p>\
         <p>Enter only a code that your own terminal printed, never one that someone sent you.</p>{}",
        alert(error),
        escape(principal),
        reach(session.limited_to.as_deref()),
        code_form("/app/approve", "", true, "Sign the terminal in")
    );
    framed(status, "Approve a sign-in", &body, Some(principal))
}

fn how(status: u16) -> Served {
    let body = format!(
        "<p>To sign a terminal in, open the invitation link you were sent.</p>\
         <p>If this server already knows you, sign this browser in first: run {} in a checkout where you are signed in \
         and open the link it prints. Then open this page again.</p>",
        code("napl-sync web")
    );
    framed(status, "Approve a sign-in", &body, None)
}

fn terminal_signed_in(principal: &str) -> String {
    format!(
        "<p>The terminal that printed the code is now signed in as <strong>{}</strong>. Go back to it; you can close this page.</p>",
        escape(principal)
    )
}

pub async fn show(app: &App, parts: &Parts) -> Result<Served, SyncError> {
    let session = signed_in(app, parts).await?;
    let params = parameters(&parts.uri);
    match parameter(&params, "invitation") {
        Some(token) if token_shaped(token) => {
            invited(app, token, session.as_ref(), 200, None).await
        }
        Some(_) => Ok(gone()),
        None => Ok(session.map_or_else(|| how(200), |session| own(&session, 200, None))),
    }
}

async fn form(body: Body) -> String {
    read_body(body, FORM_LIMIT)
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn field(form: &str, name: &str) -> String {
    form.split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| percent_decode(&value.replace('+', " ")))
        .unwrap_or_default()
}

fn said(refused: &SyncError) -> &'static str {
    if refused.outcome == "slow-down" {
        TOO_MANY
    } else {
        WRONG_CODE
    }
}

pub async fn approve(app: &App, parts: &Parts, body: Body) -> Result<Served, SyncError> {
    if !same_origin(parts, &app.settings.public_url) {
        return Ok(refused_elsewhere());
    }
    let sent = form(body).await;
    let Some(session) = signed_in(app, parts).await? else {
        return Ok(answered(how(401), "unauthenticated"));
    };
    let principal = session.principal.as_str();
    let typed = field(&sent, "code");
    if typed.trim().is_empty() {
        return Ok(answered(own(&session, 400, Some(NO_CODE)), "usage"));
    }
    match crate::device::approve(&app.db, &session, &typed).await {
        Ok(()) => Ok(framed(
            200,
            "Signed in",
            &terminal_signed_in(principal),
            Some(principal),
        )),
        Err(refused) if matches!(refused.outcome, "expired-token" | "slow-down") => Ok(answered(
            own(&session, refused.status, Some(said(&refused))),
            refused.outcome,
        )),
        Err(refused) if refused.outcome == "unauthenticated" => {
            Ok(answered(how(401), "unauthenticated"))
        }
        Err(error) => Err(error),
    }
}

pub async fn join(
    app: &App,
    parts: &Parts,
    body: Body,
    request_id: &str,
) -> Result<Served, SyncError> {
    if !same_origin(parts, &app.settings.public_url) {
        return Ok(refused_elsewhere());
    }
    let sent = form(body).await;
    let session = signed_in(app, parts).await?;
    let principal = session.as_ref().map(|session| session.principal.as_str());
    let token = field(&sent, "invitation");
    if !token_shaped(&token) {
        return Ok(gone());
    }
    let typed = field(&sent, "code");
    let accepted =
        invitation::accept(&app.db, &token, &typed, session.as_ref(), request_id).await?;
    match accepted {
        Accepted::Gone => Ok(gone()),
        Accepted::NoCode => {
            let served = invited(app, &token, session.as_ref(), 400, Some(NO_CODE)).await?;
            Ok(answered(served, "usage"))
        }
        Accepted::SignInFirst => {
            let served = invited(app, &token, session.as_ref(), 403, None).await?;
            Ok(answered(served, "forbidden"))
        }
        Accepted::Code(refused) => {
            let served = invited(
                app,
                &token,
                session.as_ref(),
                refused.status,
                Some(said(&refused)),
            );
            Ok(answered(served.await?, refused.outcome))
        }
        Accepted::Joined {
            project,
            principal: joined,
            role,
            terminal,
        } => {
            let member = format!(
                "<p>You are now {} of {}.</p>",
                escape(role.as_str()),
                escape(&project)
            );
            let (title, body) = if terminal {
                (
                    "Signed in",
                    format!("{}{member}", terminal_signed_in(&joined)),
                )
            } else {
                let open = link(&project_path(&project, ""), &format!("Open {project}"));
                ("Joined", format!("{member}<p>{open}</p>"))
            };
            Ok(framed(200, title, &body, principal))
        }
    }
}
