use std::cell::Cell;

use hyper::header::LINK;
use hyper::HeaderMap;
use napl::event_store::clock::rfc3339;
use serde_json::{json, Value};

use crate::workspace::Workspace;

pub const CLIENT_HEADER: &str = "napl-client";
const RELEASED: Option<&str> = option_env!("NAPL_SYNC_RELEASED");
const MAX_LINK: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    ended: String,
    link: Option<String>,
}

#[derive(Default)]
pub struct Notices {
    workspace: Option<Workspace>,
    told: Cell<bool>,
}

fn is_date(text: &str) -> bool {
    text.len() == 10
        && text.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

pub fn client_value() -> String {
    let named = concat!("napl-sync/", env!("CARGO_PKG_VERSION"));
    match RELEASED.filter(|date| is_date(date)) {
        Some(date) => format!("{named}; released={date}"),
        None => named.to_string(),
    }
}

fn linked(value: &str) -> Option<&str> {
    value.split('<').skip(1).find_map(|entry| {
        let (url, parameters) = entry.split_once('>')?;
        parameters
            .split([';', ','])
            .any(|parameter| matches!(parameter.trim(), "rel=\"deprecation\"" | "rel=deprecation"))
            .then_some(url)
    })
}

fn bare(url: &str, bearer: Option<&str>) -> Option<String> {
    let (address, anchor) = url.split_once('#').unwrap_or((url, ""));
    let address = address.split('?').next().unwrap_or_default();
    let rest = address
        .strip_prefix("https://")
        .or_else(|| address.strip_prefix("http://"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    let anchored =
        !anchor.is_empty() && anchor.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
    let link = if anchored {
        format!("{address}#{anchor}")
    } else {
        address.to_string()
    };
    let leaks = bearer.is_some_and(|token| !token.is_empty() && link.contains(token));
    (!authority.is_empty() && !authority.contains('@') && link.len() <= MAX_LINK && !leaks)
        .then_some(link)
}

pub fn notice_in(headers: &HeaderMap, bearer: Option<&str>) -> Option<Notice> {
    let seconds: u64 = headers
        .get("deprecation")?
        .to_str()
        .ok()?
        .trim()
        .strip_prefix('@')?
        .parse()
        .ok()?;
    let ended = rfc3339(seconds.checked_mul(1000)?).get(..10)?.to_string();
    let link = headers
        .get_all(LINK)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(linked)
        .and_then(|url| bare(url, bearer));
    Some(Notice { ended, link })
}

impl Notices {
    pub fn keep_in(&mut self, workspace: Workspace) {
        self.workspace = Some(workspace);
    }

    pub fn take(&self, notice: Option<Notice>, served: bool) {
        let Some(notice) = notice else {
            if let (true, Some(workspace)) = (served, &self.workspace) {
                if let Err(failure) = workspace.drop_notice() {
                    eprintln!("napl-sync: {}", failure.detail);
                }
            }
            return;
        };
        if let Some(workspace) = &self.workspace {
            if let Err(failure) = workspace.keep_notice(&record(&notice)) {
                eprintln!("napl-sync: {}", failure.detail);
            }
        }
        if !self.told.replace(true) {
            let page = notice
                .link
                .map_or_else(String::new, |link| format!("; see {link}"));
            eprintln!(
                "napl-sync: support for this version of napl-sync ended on {}; update it{page}",
                notice.ended
            );
        }
    }
}

fn record(notice: &Notice) -> Value {
    let mut body = json!({"v": 1, "supportEnded": notice.ended});
    if let Some(link) = &notice.link {
        body["link"] = json!(link);
    }
    body
}
