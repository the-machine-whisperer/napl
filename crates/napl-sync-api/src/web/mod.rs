pub mod approve;
pub mod blocks;
pub mod html;
pub mod pages;
pub mod session;
pub mod style;
pub mod view;

use crate::auth::{counted_for, member_caller, project_name_ok, token_hash, Session};
use crate::endings::Came;
use crate::hold::{self, Access};
use crate::server::{peer, read_body, App};
use crate::wire::{unavailable, SyncError};
use crate::{device, locks};
use axum::body::Body;
use axum::extract::Query;
use axum::http::request::Parts;
use axum::http::{HeaderName, HeaderValue, Method, Response, StatusCode, Uri};
use html::{page, Chrome, TABS};
use serde_json::Value;
use style::STYLE;
use view::{not_waiting, publish, Reader, Refs, MAX_LISTED};

const FORM_LIMIT: usize = 4 * 1024;
const PROPOSALS_SHOWN: usize = 25;
const HTML: &str = "text/html; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const POLICY: &str =
    "default-src 'none'; style-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";
const HEADERS: [(&str, &str); 7] = [
    ("content-security-policy", POLICY),
    ("referrer-policy", "strict-origin"),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    ("cache-control", "no-store"),
];

/// Every page there is, by method and template, and what it does to a project.
/// A page that is not listed here is not served.
pub const PAGES: [(&str, &str, Access); 15] = [
    ("GET", "/app", Access::Open),
    ("GET", "/app/style.css", Access::Open),
    ("GET", "/app/sign-in", Access::Open),
    ("POST", "/app/sign-in", Access::Open),
    ("POST", "/app/sign-out", Access::Open),
    ("GET", "/app/approve", Access::Read),
    ("POST", "/app/approve", Access::Open),
    ("POST", "/app/join", Access::Write),
    ("GET", "/app/p/{project}", Access::Read),
    ("GET", "/app/p/{project}/spec", Access::Read),
    ("GET", "/app/p/{project}/diff", Access::Read),
    ("GET", "/app/p/{project}/drift", Access::Read),
    ("GET", "/app/p/{project}/decisions", Access::Read),
    ("GET", "/app/p/{project}/proposals", Access::Read),
    ("GET", "/app/p/{project}/conflicts", Access::Read),
];

pub struct Served {
    pub status: u16,
    pub content: &'static str,
    pub body: String,
    pub location: Option<String>,
    pub cookie: Option<String>,
    pub retry_after: Option<u64>,
    pub outcome: &'static str,
    pub route: &'static str,
    pub project: Option<String>,
}

impl Served {
    fn new(status: u16, body: String) -> Served {
        Served {
            status,
            content: HTML,
            body,
            location: None,
            cookie: None,
            retry_after: None,
            outcome: "ok",
            route: "/app",
            project: None,
        }
    }

    pub fn into_response(self, request_id: &str) -> Response<Body> {
        let mut response = Response::new(Body::from(self.body));
        *response.status_mut() =
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let headers = response.headers_mut();
        headers.insert("content-type", HeaderValue::from_static(self.content));
        for (name, value) in HEADERS {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let mut set = |name: HeaderName, value: &str| {
            if let Ok(value) = HeaderValue::from_str(value) {
                headers.insert(name, value);
            }
        };
        set(HeaderName::from_static("x-request-id"), request_id);
        if let Some(location) = &self.location {
            set(HeaderName::from_static("location"), location);
        }
        if let Some(cookie) = &self.cookie {
            set(HeaderName::from_static("set-cookie"), cookie);
        }
        if let Some(seconds) = self.retry_after {
            set(HeaderName::from_static("retry-after"), &seconds.to_string());
        }
        response
    }
}

pub fn owns(path: &str) -> bool {
    path == "/app" || path.starts_with("/app/")
}

fn plain(status: u16, title: &str, body: &str, principal: Option<&str>) -> Served {
    let chrome = Chrome {
        title,
        principal,
        project: None,
    };
    Served::new(status, page(&chrome, body))
}

fn failure(error: &SyncError, principal: Option<&str>) -> Served {
    let (title, said) = match error.outcome {
        "project-absent" => (
            "No such project",
            "There is no such project, or you are not a member of it.",
        ),
        "ref-absent" => ("No such branch", "This project has no branch of that name."),
        "ref-name-invalid" => ("No such branch", "That is not a branch name."),
        "suspended" => (
            "Project suspended",
            "The operator of this server has suspended this project. Nothing in it can be read or changed until they resume it.",
        ),
        "frozen" => (
            "Project frozen",
            "This project takes no changes for now, so it cannot be joined yet. Try this link again later.",
        ),
        "resource-limit" => (
            "Too large to show",
            "This branch is too large to show here. Use napl q in a checkout.",
        ),
        "usage" => (
            "Bad request",
            "The request is not one this page understands.",
        ),
        "unavailable" => (
            "Try again",
            "The service is busy or a store it depends on is down. Reload in a moment.",
        ),
        _ => (
            "The page could not be built",
            "The hosted copy of this branch could not be read.",
        ),
    };
    let mut served = plain(error.status, title, &pages::message(said), principal);
    served.outcome = error.outcome;
    served.retry_after = error.extra.get("retryAfterSeconds").and_then(Value::as_u64);
    served
}

fn not_found() -> Served {
    plain(
        404,
        "No such page",
        &pages::message("There is no page here."),
        None,
    )
}

fn not_allowed() -> Served {
    plain(
        405,
        "Not allowed",
        &pages::message("This page does not take that kind of request."),
        None,
    )
}

fn sign_in_needed() -> Served {
    let mut served = plain(401, "Sign in needed", &pages::sign_in_needed(), None);
    served.outcome = "unauthenticated";
    served
}

fn spent() -> Served {
    let mut served = plain(
        400,
        "This link does not work",
        &format!(
            "{}{}",
            pages::message("It has been used already, has expired or was never valid."),
            pages::sign_in_needed()
        ),
        None,
    );
    served.outcome = "expired-token";
    served
}

fn cross_site() -> Served {
    let mut served = plain(
        403,
        "Refused",
        &pages::message("A request from another site cannot sign you in or out."),
        None,
    );
    served.outcome = "forbidden";
    served
}

/// As a browser writes it: lower case, and without the port the scheme implies.
fn origin_of(url: &str) -> Option<String> {
    let uri: Uri = url.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let authority = uri.authority()?.as_str().to_ascii_lowercase();
    let implied = if scheme == "https" { ":443" } else { ":80" };
    let host = authority.strip_suffix(implied).unwrap_or(&authority);
    Some(format!("{scheme}://{host}"))
}

/// Whether one of the site's own pages made the request. A browser that sends no
/// `Sec-Fetch-Site` is judged by its `Origin`. The pages are served with a
/// referrer policy that gives their own forms a real one, so `null` is never
/// theirs.
fn same_origin(parts: &Parts, public_url: &str) -> bool {
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    match header("sec-fetch-site") {
        Some(site) => matches!(site, "same-origin" | "none"),
        None => match header("origin") {
            None => true,
            Some(origin) => origin_of(public_url).is_some_and(|expected| expected == origin),
        },
    }
}

fn parameters(uri: &Uri) -> Vec<(String, String)> {
    Query::<Vec<(String, String)>>::try_from_uri(uri)
        .map(|Query(params)| params)
        .unwrap_or_default()
}

fn parameter<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn token_shaped(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn confirm(app: &App, parts: &Parts) -> Result<Served, SyncError> {
    let params = parameters(&parts.uri);
    let Some(token) = parameter(&params, "token").filter(|token| token_shaped(token)) else {
        return Ok(spent());
    };
    Ok(match session::invitation(&app.db, token).await? {
        Some(found) => plain(
            200,
            "Sign in",
            &pages::invitation(token, &found.principal),
            None,
        ),
        None => spent(),
    })
}

async fn redeem(app: &App, parts: &Parts, body: Body) -> Result<Served, SyncError> {
    if !same_origin(parts, &app.settings.public_url) {
        return Ok(cross_site());
    }
    let Ok(bytes) = read_body(body, FORM_LIMIT).await else {
        return Ok(spent());
    };
    let form = String::from_utf8_lossy(&bytes).into_owned();
    let token = form
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        .filter(|token| token_shaped(token));
    let Some(token) = token else {
        return Ok(spent());
    };
    let Some(redeemed) = session::redeem(&app.db, token).await? else {
        return Ok(spent());
    };
    let secure = session::secure(&app.settings.public_url);
    let mut served = Served::new(303, String::new());
    served.location = Some(redeemed.project.map_or_else(
        || "/app".to_string(),
        |project| html::project_path(&project, ""),
    ));
    served.cookie = Some(session::set_cookie(secure, &redeemed.token));
    Ok(served)
}

async fn sign_out(app: &App, parts: &Parts) -> Result<Served, SyncError> {
    if !same_origin(parts, &app.settings.public_url) {
        return Ok(cross_site());
    }
    let secure = session::secure(&app.settings.public_url);
    if let Some(token) = session::cookie(&parts.headers, secure) {
        let hash = token_hash(token);
        if let Some(asker) = app.endings.who(hash.clone(), "", "").await? {
            if asker.came == Came::Browser {
                let db = app.endings.db.clone();
                let ending = async move { locks::ending(|| session::end(&db, &hash)).await };
                app.endings.leave(&asker, peer(parts), ending).await?;
            }
        }
    }
    let mut served = plain(200, "Signed out", &pages::sign_in_needed(), None);
    served.cookie = Some(session::clear_cookie(secure));
    Ok(served)
}

async fn signed_in(app: &App, parts: &Parts) -> Result<Option<Session>, SyncError> {
    let secure = session::secure(&app.settings.public_url);
    let Some(token) = session::cookie(&parts.headers, secure) else {
        return Ok(None);
    };
    let session = session::current(&app.db, token).await?;
    if let Some((peer, session)) = peer(parts).zip(session.as_ref()) {
        let whose = counted_for(&session.principal, session.limited_to.as_deref());
        peer.waits(&whose, app.settings.query.timeout);
    }
    Ok(session)
}

fn chosen(
    params: &[(String, String)],
    name: &str,
    refs: &Refs,
    fallback: &str,
) -> Result<String, SyncError> {
    match parameter(params, name) {
        None => Ok(fallback.to_string()),
        Some(branch) if refs.has_branch(branch) => Ok(branch.to_string()),
        Some(_) => Err(SyncError::new(404, "ref-absent", "no such branch")),
    }
}

async fn on_branch(
    reader: &Reader<'_>,
    refs: &Refs,
    params: &[(String, String)],
    tab: &str,
) -> Result<String, SyncError> {
    let Some(fallback) = refs.default_branch() else {
        return Ok(pages::no_branch());
    };
    let branch = chosen(params, "ref", refs, fallback)?;
    let mut shown = reader.branch(&branch, None).await?;
    publish(&mut shown);
    Ok(match tab {
        "spec" => spec_apart(reader.project, branch, refs, shown).await?,
        "drift" => pages::drift(reader.project, &branch, refs, &shown),
        _ => pages::decisions(reader.project, &branch, refs, &shown),
    })
}

/// Reading the outline of a large prompt keeps a processor long, so the spec
/// page is built away from the threads that serve requests.
async fn spec_apart(
    project: &str,
    branch: String,
    refs: &Refs,
    shown: Value,
) -> Result<String, SyncError> {
    let (project, refs) = (project.to_string(), refs.clone());
    tokio::task::spawn_blocking(move || pages::spec(&project, &branch, &refs, &shown))
        .await
        .map_err(|error| unavailable(format!("spec page: {error}")))
}

async fn compared(
    reader: &Reader<'_>,
    refs: &Refs,
    params: &[(String, String)],
) -> Result<String, SyncError> {
    let Some(fallback) = refs.default_branch() else {
        return Ok(pages::no_branch());
    };
    let from = chosen(params, "from", refs, fallback)?;
    let other = refs
        .branches
        .iter()
        .find(|branch| branch.name != from)
        .map_or(from.clone(), |branch| branch.name.clone());
    let to = chosen(params, "to", refs, &other)?;
    let shown = if from == to {
        None
    } else {
        let mut shown = reader.branch(&to, Some(&from)).await?;
        publish(&mut shown);
        Some(shown)
    };
    Ok(pages::diff(
        reader.project,
        &from,
        &to,
        refs,
        shown.as_ref(),
    ))
}

async fn waiting(reader: &Reader<'_>, refs: &Refs) -> Result<String, SyncError> {
    let shown = match refs.default_branch() {
        Some(branch) => reader.branch(branch, None).await?,
        None => Value::Null,
    };
    let hidden = not_waiting(&shown);
    let listed: Vec<&view::Ref> = refs
        .proposals
        .iter()
        .filter(|proposal| !hidden.contains(&proposal.value))
        .collect();
    let mut cards = Vec::new();
    for proposal in listed.iter().take(PROPOSALS_SHOWN) {
        cards.push(card(reader, proposal, &shown).await?);
    }
    Ok(pages::proposals(&cards, listed.len()))
}

async fn card(
    reader: &Reader<'_>,
    proposal: &view::Ref,
    shown: &Value,
) -> Result<pages::ProposalCard, SyncError> {
    let payload = reader.json(&proposal.value).await?;
    let mut texts = Vec::new();
    for key in ["basePrompt", "resultPrompt"] {
        if let Some(name) = payload[key].as_str() {
            texts.extend(reader.prompt(name).await?);
        }
    }
    let change = match texts.as_slice() {
        [base, result] => Some(pages::changes(base, result)),
        _ => None,
    };
    let decisions = shown["document"]["state"]["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|decision| decision["subject"]["id"].as_str() == Some(&proposal.value))
        .cloned()
        .collect();
    Ok(pages::ProposalCard {
        id: proposal
            .name
            .strip_prefix("proposals/")
            .unwrap_or(&proposal.name)
            .to_string(),
        object: proposal.value.clone(),
        module: payload["module"].as_str().unwrap_or_default().to_string(),
        rationale: payload["rationale"].as_str().map(str::to_string),
        change,
        decisions,
    })
}

async fn predicted(reader: &Reader<'_>, refs: &Refs) -> Result<String, SyncError> {
    let mut reports = Vec::new();
    for conflict in refs.conflicts.iter().take(MAX_LISTED) {
        reports.push((conflict.name.clone(), reader.json(&conflict.value).await?));
    }
    Ok(pages::conflicts(
        reader.project,
        &reports,
        refs.conflicts.len(),
    ))
}

async fn project_body(
    app: &App,
    session: &Session,
    project: &str,
    tab: &str,
    params: &[(String, String)],
) -> Result<String, SyncError> {
    let who = member_caller(&app.db, session, project).await?;
    hold::gate(&app.db, &who.org, project, Access::Read).await?;
    let reader = Reader { app, who, project };
    let refs = reader.refs().await?;
    match tab {
        "" => Ok(pages::overview(project, &refs)),
        "diff" => compared(&reader, &refs, params).await,
        "proposals" => waiting(&reader, &refs).await,
        "conflicts" => predicted(&reader, &refs).await,
        tab => on_branch(&reader, &refs, params, tab).await,
    }
}

fn template(tab: &str) -> &'static str {
    match tab {
        "spec" => "/app/p/{project}/spec",
        "diff" => "/app/p/{project}/diff",
        "drift" => "/app/p/{project}/drift",
        "decisions" => "/app/p/{project}/decisions",
        "proposals" => "/app/p/{project}/proposals",
        "conflicts" => "/app/p/{project}/conflicts",
        _ => "/app/p/{project}",
    }
}

async fn member_page(
    app: &App,
    parts: &Parts,
    project: &str,
    tab: &str,
) -> Result<Served, SyncError> {
    let Some(session) = signed_in(app, parts).await? else {
        return Ok(sign_in_needed());
    };
    let principal = session.principal.as_str();
    let title = TABS
        .iter()
        .find(|(page, _)| *page == tab)
        .map_or("Overview", |(_, title)| title);
    let params = parameters(&parts.uri);
    Ok(
        match project_body(app, &session, project, tab, &params).await {
            Ok(body) => {
                let chrome = Chrome {
                    title: if tab == "spec" {
                        "Consolidated spec"
                    } else {
                        title
                    },
                    principal: Some(principal),
                    project: Some((project, tab)),
                };
                Served::new(200, page(&chrome, &body))
            }
            Err(error) if error.outcome == "unauthenticated" => sign_in_needed(),
            Err(error) => failure(&error, Some(principal)),
        },
    )
}

async fn home(app: &App, parts: &Parts) -> Result<Served, SyncError> {
    let Some(session) = signed_in(app, parts).await? else {
        return Ok(sign_in_needed());
    };
    Ok(match device::me(&app.db, &session).await {
        Ok(me) => plain(
            200,
            "Projects",
            &pages::projects(&me),
            Some(&session.principal),
        ),
        Err(error) if error.outcome == "unauthenticated" => sign_in_needed(),
        Err(error) => return Err(error),
    })
}

#[derive(Clone, Copy)]
enum Place<'a> {
    Home,
    Style,
    SignIn,
    SignOut,
    Approve,
    Join,
    Project(&'a str, &'a str),
}

fn placed(path: &str) -> Option<(&'static str, Place<'_>)> {
    let rest = path.strip_prefix("/app").unwrap_or_default();
    let segments: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
    Some(match segments.as_slice() {
        [] => ("/app", Place::Home),
        ["style.css"] => ("/app/style.css", Place::Style),
        ["sign-in"] => ("/app/sign-in", Place::SignIn),
        ["sign-out"] => ("/app/sign-out", Place::SignOut),
        ["approve"] => ("/app/approve", Place::Approve),
        ["join"] => ("/app/join", Place::Join),
        ["p", project] => (template(""), Place::Project(project, "")),
        ["p", project, tab] => {
            let known = TABS
                .iter()
                .map(|(page, _)| *page)
                .find(|page| page == tab && !page.is_empty())?;
            (template(known), Place::Project(project, known))
        }
        _ => return None,
    })
}

async fn served(
    app: &App,
    parts: &Parts,
    body: Body,
    place: Place<'_>,
    request_id: &str,
) -> Result<Served, SyncError> {
    let get = parts.method == Method::GET;
    match place {
        Place::Home => home(app, parts).await,
        Place::Style => {
            let mut served = Served::new(200, STYLE.to_string());
            served.content = CSS;
            Ok(served)
        }
        Place::SignIn if get => confirm(app, parts).await,
        Place::SignIn => redeem(app, parts, body).await,
        Place::SignOut => sign_out(app, parts).await,
        Place::Approve if get => approve::show(app, parts).await,
        Place::Approve => approve::approve(app, parts, body).await,
        Place::Join => approve::join(app, parts, body, request_id).await,
        Place::Project(project, tab) => member_page(app, parts, project, tab).await,
    }
}

pub async fn handle(app: &App, parts: &Parts, body: Body, request_id: &str) -> Served {
    let Some((route, place)) = placed(parts.uri.path()) else {
        let mut missing = not_found();
        missing.route = "unmatched";
        return missing;
    };
    let project = match place {
        Place::Project(project, _) => {
            Some(project.to_string()).filter(|name| project_name_ok(name))
        }
        _ => None,
    };
    let offered = PAGES
        .iter()
        .any(|(method, template, _)| *method == parts.method.as_str() && *template == route);
    let answered = if offered {
        served(app, parts, body, place, request_id).await
    } else {
        Ok(not_allowed())
    };
    let mut page = answered.unwrap_or_else(|error| failure(&error, None));
    page.route = route;
    page.project = project;
    page
}

#[cfg(test)]
mod tests {
    use super::origin_of;

    #[test]
    fn an_origin_reads_as_a_browser_writes_it() {
        for (url, origin) in [
            ("https://Sync.Example.org:443/", "https://sync.example.org"),
            ("http://127.0.0.1:8787", "http://127.0.0.1:8787"),
            ("http://host:80", "http://host"),
            ("https://host:80", "https://host:80"),
        ] {
            assert_eq!(origin_of(url).as_deref(), Some(origin), "{url}");
        }
        assert_eq!(origin_of("null"), None);
    }
}
