use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use napl::event_store::layout;

use crate::outcome::{prerequisite, usage, Result};

pub fn config_dir(vars: &BTreeMap<String, String>) -> Result<PathBuf> {
    let set = |name: &str| {
        vars.get(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(base) = set("XDG_CONFIG_HOME").filter(|path| path.is_absolute()) {
        return Ok(base.join("napl"));
    }
    let fallback = if cfg!(target_os = "windows") {
        set("APPDATA")
    } else if cfg!(target_os = "macos") {
        set("HOME").map(|home| home.join("Library").join("Application Support"))
    } else {
        set("HOME").map(|home| home.join(".config"))
    };
    fallback.map(|base| base.join("napl")).ok_or_else(|| {
        prerequisite(
            "config-home",
            "no config directory: set XDG_CONFIG_HOME or HOME",
        )
    })
}

pub fn data_dir(vars: &BTreeMap<String, String>, root: &Path) -> Option<PathBuf> {
    let set = |name: &str| vars.get(name).map(OsString::from);
    let home = layout::data_home(set("XDG_DATA_HOME"), set(layout::BASE_VARIABLE))?;
    let root = std::fs::canonicalize(root).ok()?;
    Some(layout::workspace_dir(&home, &layout::workspace_id(&root)))
}

fn loopback(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

pub fn normalize_server(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let uri: hyper::Uri = trimmed
        .parse()
        .map_err(|_| usage(format!("`{raw}` is not a server URL")))?;
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return Err(usage(format!("`{raw}` needs a scheme and a host")));
    };
    if authority.as_str().contains('@') || uri.query().is_some() || trimmed.contains('#') {
        return Err(usage("a server URL carries no user, query or fragment"));
    }
    match scheme {
        "https" => Ok(trimmed.to_string()),
        "http" if loopback(authority.host()) => Ok(trimmed.to_string()),
        "http" => Err(usage("plain http is allowed for loopback only; use https")),
        _ => Err(usage("the server URL is http or https")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_refused_off_loopback() {
        for good in [
            "https://sync.example.org/",
            "http://127.0.0.1:8787",
            "http://[::1]:1",
            "http://localhost",
        ] {
            assert!(normalize_server(good).is_ok(), "{good}");
        }
        for bad in [
            "http://sync.example.org",
            "http://10.0.0.1",
            "ftp://x",
            "https://u:p@h",
            "https://h?a=1",
            "h",
        ] {
            assert!(normalize_server(bad).is_err(), "{bad}");
        }
    }
}
