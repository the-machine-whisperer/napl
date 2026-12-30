//! P1, executed: neither shipped binary calls a model provider, `napl` spawns no
//! process and holds no client, and `napl-sync` spawns its keychain tools only.
//!
//! Stage 1 of V-09 states four clauses, each its own test below so a failure
//! names the clause: (i) the shipped source holds no provider endpoint and no
//! provider credential variable, (ii) the normal dependency tree, for the host
//! and for every target, holds no outbound HTTP client or TLS crate, (iii)
//! every spawn site is in a `cfg(feature = "agent")` item of `agent.rs` and
//! nothing else spawns (not through `std`, `libc`, `nix`, `rustix`, a raw
//! `syscall`, a file that `#[path]` or `include!` pulls in even from inside a
//! macro, a Cargo target outside `src`, or a path dependency crate; the one
//! other file that may spawn is the keychain tools of the sync client, which
//! is not linked into `napl` and stays under every other scan), (iv) the
//! bytes of the binary this test builds without `--features agent` hold no
//! provider endpoint or credential name, its `--help` lists no `agent`
//! command, and `agent` is no default feature of `napl`. A crate on
//! `p1-exempt.txt` is exempt from the source scan only, never from being
//! linked into `napl`. The scan is of names that are calls or credentials,
//! never of the word "claude": names that are data stay legal through
//! `p1-allow.txt`.
//!
//! Stage 2 makes the same four checks on `napl-sync`, one `p1_sync_` test per
//! clause. (i) holds as for `napl`, over every workspace crate linked into it,
//! exempt or not. (ii) holds in the form K-02 gives it: `napl-sync` may hold an
//! HTTP client and TLS, and every client or TLS crate, and the client features
//! of hyper, are in its tree and not in the tree of `napl`. (iii) holds with
//! `keychain.rs` beside `agent.rs`: it starts a program in `Keychain::call`
//! through `std::process::Command` and nowhere else, and the `agent` feature of
//! `napl` stays off in the tree of `napl-sync`. (iv) holds for the binary that
//! `cargo build -p napl-sync` makes, which the test runs itself in the target
//! directory and profile of the test run; a build that fails or names no
//! binary fails the test.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use tree_sitter::{Node, Parser, Tree};

const NAPL_BINARY: &str = env!("CARGO_BIN_EXE_napl");
const SCRATCH_DIR: &str = env!("CARGO_TARGET_TMPDIR");
const AGENT_SOURCE: &str = "crates/napl/src/agent.rs";
const AGENT_PREDICATE: &str = "feature=\"agent\"";
const KEYCHAIN_SOURCE: &str = "crates/napl-sync/src/keychain.rs";
const EXEMPT_LIST: &str = "scripts/verify/p1-exempt.txt";
const ALLOW_LIST: &str = "scripts/verify/p1-allow.txt";
const ANCHOR_CRATES: [&str; 2] = ["napl", "napl-store"];
const SYNC_CRATE: &str = "napl-sync";
const KEYCHAIN_STARTER: &str = "call";
const SYNC_ANCHOR_SOURCES: [&str; 3] = [
    "crates/napl-sync/src/main.rs",
    KEYCHAIN_SOURCE,
    AGENT_SOURCE,
];
const TLS_NAME_PARTS: &[&str] = &["rustls", "webpki", "openssl", "-tls"];
const CLIENT_FEATURES: [(&str, &str); 3] = [
    ("hyper", "client"),
    ("hyper-util", "client"),
    ("hyper-util", "client-legacy"),
];
const CARGO_TEST_ONLY_VARS: [&str; 4] = [
    "CARGO_PKG_",
    "CARGO_MANIFEST_",
    "CARGO_CRATE_",
    "CARGO_BIN_",
];
const TREE_SCOPES: [(&str, bool); 2] = [
    ("cargo tree -p napl -e normal", false),
    ("cargo tree -p napl -e normal --target all", true),
];

const PROVIDER_ENDPOINTS: &[&str] = &[
    "api.anthropic.com",
    "api.openai.com",
    "openai.azure.com",
    "generativelanguage.googleapis.com",
    "aiplatform.googleapis.com",
    "bedrock-runtime.",
    "api.cohere.com",
    "api.cohere.ai",
    "api.mistral.ai",
    "api.groq.com",
    "api.x.ai",
    "api.deepseek.com",
    "api.perplexity.ai",
    "api.together.xyz",
    "api.together.ai",
    "api.fireworks.ai",
    "openrouter.ai",
];

const CREDENTIAL_NAMES: &[&str] = &[
    "ANTHROPIC_",
    "OPENAI_",
    "GEMINI_",
    "GOOGLE_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
    "COHERE_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENROUTER_API_KEY",
];

const CLIENT_CRATES: &[&str] = &[
    "reqwest",
    "ureq",
    "rustls",
    "native-tls",
    "openssl",
    "hyper-rustls",
    "hyper-tls",
    "tokio-rustls",
    "tokio-native-tls",
    "openssl-sys",
    "curl",
    "isahc",
    "attohttpc",
    "surf",
];

const SPAWN_TYPES: &[&str] = &[
    "Command",
    "CommandExt",
    "Child",
    "ChildStdin",
    "ChildStdout",
    "ChildStderr",
    "Stdio",
];

const SPAWN_FUNCTIONS: &[&str] = &[
    "vfork",
    "forkpty",
    "execl",
    "execlp",
    "execle",
    "execv",
    "execve",
    "execvp",
    "execvpe",
    "fexecve",
    "posix_spawn",
    "posix_spawnp",
    "popen",
    "CreateProcessA",
    "CreateProcessW",
    "SYS_execve",
    "SYS_execveat",
    "SYS_fork",
    "SYS_vfork",
    "SYS_clone",
];

const SPAWN_FUNCTION_PREFIXES: &[&str] = &["ShellExecute"];

const LIBC_ONLY_FUNCTIONS: &[&str] = &["system", "fork", "clone", "syscall", "daemon"];

const WRAPPER_CRATES: &[&str] = &["nix", "rustix"];

const WRAPPER_MODULES: &[&str] = &["unistd", "runtime", "pty", "sched"];

const WRAPPER_SPAWN_NAMES: &[&str] = &[
    "fork",
    "daemon",
    "clone",
    "kernel_fork",
    "execveat",
    "spawn",
];

const SPAWN_CRATES: &[&str] = &["async-process", "duct", "subprocess", "command-group"];

const SHIPPED_TARGET_KINDS: &[&str] = &[
    "lib",
    "rlib",
    "dylib",
    "cdylib",
    "staticlib",
    "proc-macro",
    "bin",
];

struct Member {
    name: String,
    dir: PathBuf,
}

struct LocalPackage {
    name: String,
    dir: PathBuf,
    sources: Vec<PathBuf>,
}

struct Allowed {
    path: String,
    needle: String,
}

struct Needle {
    pattern: &'static str,
    label: String,
    ignore_case: bool,
}

struct Matcher {
    needles: Vec<Needle>,
    buckets: Vec<Vec<usize>>,
}

struct TreeNode {
    name: String,
    features: Vec<String>,
}

struct SpawnSite {
    line: usize,
    spelling: String,
    gated: bool,
}

struct Link {
    line: usize,
    target: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Truth {
    False,
    True,
    Maybe,
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the napl crate sits two levels under the workspace root")
        .to_path_buf()
}

fn read_text(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<String>>()
        .join("/")
}

fn table_rows(text: &str, columns: usize, file: &str) -> Vec<Vec<String>> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            let fields: Vec<String> = line
                .split('\t')
                .map(|field| field.trim().to_string())
                .collect();
            assert!(
                fields.len() == columns && fields.iter().all(|field| !field.is_empty()),
                "{file}:{} needs {columns} tab separated non-empty fields",
                index + 1
            );
            fields
        })
        .collect()
}

fn workspace_members(root: &Path) -> Vec<Member> {
    let manifest = read_text(&root.join("Cargo.toml"));
    let list = manifest
        .split_once("members")
        .and_then(|(_, rest)| rest.split_once('['))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(list, _)| list)
        .expect("the workspace manifest declares members");
    list.split('"')
        .skip(1)
        .step_by(2)
        .map(|member| {
            let dir = root.join(member);
            let name = read_text(&dir.join("Cargo.toml"))
                .lines()
                .find_map(|line| {
                    line.trim()
                        .strip_prefix("name = \"")?
                        .strip_suffix('"')
                        .map(String::from)
                })
                .unwrap_or_else(|| panic!("{member}/Cargo.toml names no package"));
            Member { name, dir }
        })
        .collect()
}

fn exempt_rows(root: &Path) -> Vec<(String, String)> {
    table_rows(&read_text(&root.join(EXEMPT_LIST)), 2, EXEMPT_LIST)
        .into_iter()
        .map(|mut row| {
            let reason = row.remove(1);
            (row.remove(0), reason)
        })
        .collect()
}

fn allow_entries(root: &Path) -> Vec<Allowed> {
    table_rows(&read_text(&root.join(ALLOW_LIST)), 3, ALLOW_LIST)
        .into_iter()
        .map(|row| Allowed {
            path: row[0].clone(),
            needle: row[1].clone(),
        })
        .collect()
}

fn shipped_names(members: &[&str], exempt: &[&str]) -> Vec<String> {
    members
        .iter()
        .filter(|member| !exempt.contains(member))
        .map(|member| member.to_string())
        .collect()
}

fn shipped_sources(root: &Path) -> Vec<PathBuf> {
    let exempt = exempt_names(root);
    let exempt_refs: Vec<&str> = exempt.iter().map(String::as_str).collect();
    let members = workspace_members(root);
    let member_names: Vec<&str> = members.iter().map(|member| member.name.as_str()).collect();
    let shipped = shipped_names(&member_names, &exempt_refs);
    for anchor in ANCHOR_CRATES {
        assert!(
            shipped.iter().any(|name| name == anchor),
            "P1 scope: {anchor} must be a shipped workspace member and not on {EXEMPT_LIST}"
        );
    }
    let mut files = Vec::new();
    for member in members
        .iter()
        .filter(|member| shipped.contains(&member.name))
    {
        collect_rust_files(&member.dir.join("src"), &mut files);
    }
    let reached = crate_names(normal_tree(true));
    for package in local_packages() {
        let member = shipped.contains(&package.name);
        let linked = reached.contains(&package.name) && !exempt.contains(&package.name);
        if member || linked {
            for file in package_files(package, !member) {
                if !files.contains(&file) {
                    files.push(file);
                }
            }
        }
    }
    linked_sources(root, files)
}

fn package_files(package: &LocalPackage, scan_src_dir: bool) -> Vec<PathBuf> {
    let source_dir = package.dir.join("src");
    let mut files = Vec::new();
    if scan_src_dir {
        collect_rust_files(&source_dir, &mut files);
    }
    files.extend(
        package
            .sources
            .iter()
            .filter(|source| !source.starts_with(&source_dir))
            .cloned(),
    );
    files
}

fn parse_local_packages(metadata: &str) -> Vec<LocalPackage> {
    let document: serde_json::Value =
        serde_json::from_str(metadata).expect("cargo metadata prints one JSON document");
    document["packages"]
        .as_array()
        .expect("the metadata lists packages")
        .iter()
        .filter(|package| package["source"].is_null())
        .map(|package| {
            let manifest = package["manifest_path"]
                .as_str()
                .expect("a package names its manifest");
            LocalPackage {
                name: package["name"]
                    .as_str()
                    .expect("a package has a name")
                    .to_string(),
                dir: Path::new(manifest)
                    .parent()
                    .expect("a manifest has a directory")
                    .to_path_buf(),
                sources: package["targets"]
                    .as_array()
                    .expect("a package lists targets")
                    .iter()
                    .filter(|target| {
                        target["kind"].as_array().is_some_and(|kinds| {
                            kinds.iter().any(|kind| {
                                kind.as_str()
                                    .is_some_and(|kind| SHIPPED_TARGET_KINDS.contains(&kind))
                            })
                        })
                    })
                    .filter_map(|target| target["src_path"].as_str().map(PathBuf::from))
                    .collect(),
            }
        })
        .collect()
}

fn run_cargo_metadata(root: &Path) -> Vec<LocalPackage> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--manifest-path",
        ])
        .arg(root.join("Cargo.toml"))
        .output()
        .expect("cargo metadata runs");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    parse_local_packages(&String::from_utf8_lossy(&output.stdout))
}

fn local_packages() -> &'static [LocalPackage] {
    static PACKAGES: OnceLock<Vec<LocalPackage>> = OnceLock::new();
    PACKAGES.get_or_init(|| run_cargo_metadata(&workspace_root()))
}

fn clean(path: &Path) -> PathBuf {
    let mut parts: Vec<Component> = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if matches!(parts.last(), Some(Component::Normal(_))) => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.iter().collect()
}

fn linked_sources(root: &Path, files: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut all = files;
    let mut next = 0;
    while next < all.len() {
        let file = all[next].clone();
        next += 1;
        for target in link_targets(root, &file) {
            if !all.contains(&target) {
                all.push(target);
            }
        }
    }
    all
}

fn link_targets(root: &Path, file: &Path) -> Vec<PathBuf> {
    let path = relative(root, file);
    let links =
        links_in(&read_text(file)).unwrap_or_else(|error| panic!("P1 scope: {path}: {error}"));
    links
        .into_iter()
        .map(|link| {
            let name = link.target.unwrap_or_else(|| {
                panic!(
                    "P1 scope: {path}:{} pulls in a file by a path the scan cannot read, so the scan of the shipped source cannot be trusted",
                    link.line
                )
            });
            let target = clean(
                &file
                    .parent()
                    .expect("a source file has a directory")
                    .join(&name),
            );
            assert!(
                target.is_file(),
                "P1 scope: {path}:{} pulls in {name}, which is not a file",
                link.line
            );
            target
        })
        .collect()
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot list {}: {error}", dir.display()))
        .map(|entry| entry.expect("a directory entry reads").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

fn provider_matcher() -> Matcher {
    let mut needles: Vec<Needle> = PROVIDER_ENDPOINTS
        .iter()
        .map(|pattern| Needle {
            pattern,
            label: format!("provider endpoint {pattern}"),
            ignore_case: true,
        })
        .collect();
    needles.extend(CREDENTIAL_NAMES.iter().map(|pattern| Needle {
        pattern,
        label: format!("provider credential variable {pattern}"),
        ignore_case: false,
    }));
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); 1 << 16];
    for (index, needle) in needles.iter().enumerate() {
        let head = needle.pattern.as_bytes();
        let mut keys = vec![pair_key(head[0], head[1])];
        if needle.ignore_case {
            for first in [head[0].to_ascii_lowercase(), head[0].to_ascii_uppercase()] {
                for second in [head[1].to_ascii_lowercase(), head[1].to_ascii_uppercase()] {
                    keys.push(pair_key(first, second));
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        for key in keys {
            buckets[key].push(index);
        }
    }
    Matcher { needles, buckets }
}

fn pair_key(first: u8, second: u8) -> usize {
    (usize::from(first) << 8) | usize::from(second)
}

fn names_found(matcher: &Matcher, haystack: &[u8]) -> BTreeMap<String, usize> {
    let mut first_seen: BTreeMap<String, usize> = BTreeMap::new();
    for (offset, pair) in haystack.windows(2).enumerate() {
        let candidates = &matcher.buckets[pair_key(pair[0], pair[1])];
        if candidates.is_empty() {
            continue;
        }
        let rest = &haystack[offset..];
        for index in candidates {
            let needle = &matcher.needles[*index];
            let pattern = needle.pattern.as_bytes();
            let hit = rest.len() >= pattern.len()
                && if needle.ignore_case {
                    rest[..pattern.len()].eq_ignore_ascii_case(pattern)
                } else {
                    &rest[..pattern.len()] == pattern
                };
            if hit {
                first_seen.entry(needle.label.clone()).or_insert(offset);
            }
        }
    }
    first_seen
}

fn provider_names_in(matcher: &Matcher, text: &str) -> Vec<String> {
    names_found(matcher, text.as_bytes()).into_keys().collect()
}

fn source_findings(root: &Path, files: &[PathBuf], allow: &[Allowed]) -> Vec<String> {
    let matcher = provider_matcher();
    let mut findings = Vec::new();
    for file in files {
        let path = relative(root, file);
        let needles: Vec<&str> = allow
            .iter()
            .filter(|entry| entry.path == path)
            .map(|entry| entry.needle.as_str())
            .collect();
        for (index, line) in read_text(file).lines().enumerate() {
            let visible = needles
                .iter()
                .fold(line.to_string(), |text, needle| text.replace(needle, ""));
            for name in provider_names_in(&matcher, &visible) {
                findings.push(format!("{path}:{} names a {name}", index + 1));
            }
        }
    }
    findings
}

fn parse_tree(listing: &str) -> Vec<TreeNode> {
    listing
        .lines()
        .filter_map(|line| {
            let (package, features) = line.trim_end_matches(" (*)").rsplit_once('|')?;
            Some(TreeNode {
                name: package.split_whitespace().next()?.to_string(),
                features: features
                    .split(',')
                    .filter(|feature| !feature.is_empty())
                    .map(String::from)
                    .collect(),
            })
        })
        .collect()
}

fn run_cargo_tree(root: &Path, package: &str, options: &[&str]) -> Vec<TreeNode> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args([
            "tree",
            "-p",
            package,
            "--locked",
            "--prefix",
            "none",
            "--format",
            "{p}|{f}",
            "--manifest-path",
        ])
        .arg(root.join("Cargo.toml"))
        .args(options)
        .output()
        .expect("cargo tree runs");
    assert!(
        output.status.success(),
        "cargo tree -p {package} {} failed: {}",
        options.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_tree(&String::from_utf8_lossy(&output.stdout))
}

fn normal_tree(all_targets: bool) -> &'static [TreeNode] {
    static HOST: OnceLock<Vec<TreeNode>> = OnceLock::new();
    static ALL: OnceLock<Vec<TreeNode>> = OnceLock::new();
    if all_targets {
        ALL.get_or_init(|| {
            run_cargo_tree(
                &workspace_root(),
                "napl",
                &["-e", "normal", "--target", "all"],
            )
        })
    } else {
        HOST.get_or_init(|| run_cargo_tree(&workspace_root(), "napl", &["-e", "normal"]))
    }
}

fn sync_tree(all_targets: bool) -> &'static [TreeNode] {
    static HOST: OnceLock<Vec<TreeNode>> = OnceLock::new();
    static ALL: OnceLock<Vec<TreeNode>> = OnceLock::new();
    if all_targets {
        ALL.get_or_init(|| {
            run_cargo_tree(
                &workspace_root(),
                SYNC_CRATE,
                &["-e", "normal", "--target", "all"],
            )
        })
    } else {
        HOST.get_or_init(|| run_cargo_tree(&workspace_root(), SYNC_CRATE, &["-e", "normal"]))
    }
}

fn resolved_root() -> &'static [TreeNode] {
    static ROOT: OnceLock<Vec<TreeNode>> = OnceLock::new();
    ROOT.get_or_init(|| run_cargo_tree(&workspace_root(), "napl", &["--depth", "0"]))
}

fn crate_names(nodes: &[TreeNode]) -> Vec<String> {
    let mut names: Vec<String> = nodes.iter().map(|node| node.name.clone()).collect();
    names.sort();
    names.dedup();
    names
}

fn root_features(nodes: &[TreeNode]) -> &[String] {
    nodes
        .first()
        .filter(|node| node.name == "napl")
        .map(|node| node.features.as_slice())
        .expect("the first line of the tree listing is the napl package")
}

fn exempt_names(root: &Path) -> Vec<String> {
    exempt_rows(root)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

fn exempt_crates_linked(names: &[String], exempt: &[String]) -> Vec<String> {
    exempt
        .iter()
        .filter(|name| names.contains(name))
        .cloned()
        .collect()
}

fn spawn_crates_in(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| SPAWN_CRATES.contains(&name.as_str()))
        .cloned()
        .collect()
}

fn client_crates_in(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| CLIENT_CRATES.contains(&name.as_str()))
        .cloned()
        .collect()
}

fn split_top_level(arguments: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut start = 0;
    for (index, ch) in arguments.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth = depth.saturating_sub(1),
            ',' if !quoted && depth == 0 => {
                parts.push(&arguments[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if start < arguments.len() {
        parts.push(&arguments[start..]);
    }
    parts
}

fn call_arguments<'a>(predicate: &'a str, name: &str) -> Option<&'a str> {
    predicate
        .strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')
}

fn evaluate_without_agent(predicate: &str) -> Truth {
    if predicate == AGENT_PREDICATE {
        return Truth::False;
    }
    if let Some(arguments) = call_arguments(predicate, "all") {
        let parts: Vec<Truth> = split_top_level(arguments)
            .into_iter()
            .map(evaluate_without_agent)
            .collect();
        return if parts.contains(&Truth::False) {
            Truth::False
        } else if parts.iter().all(|part| *part == Truth::True) {
            Truth::True
        } else {
            Truth::Maybe
        };
    }
    if let Some(arguments) = call_arguments(predicate, "any") {
        let parts: Vec<Truth> = split_top_level(arguments)
            .into_iter()
            .map(evaluate_without_agent)
            .collect();
        return if parts.contains(&Truth::True) {
            Truth::True
        } else if parts.iter().all(|part| *part == Truth::False) {
            Truth::False
        } else {
            Truth::Maybe
        };
    }
    if let Some(argument) = call_arguments(predicate, "not") {
        return match evaluate_without_agent(argument) {
            Truth::False => Truth::True,
            Truth::True => Truth::False,
            Truth::Maybe => Truth::Maybe,
        };
    }
    Truth::Maybe
}

fn attribute_requires_agent(attribute: &str) -> bool {
    let compact: String = attribute.chars().filter(|ch| !ch.is_whitespace()).collect();
    let inner = compact
        .strip_prefix("#![")
        .or_else(|| compact.strip_prefix("#["))
        .and_then(|rest| rest.strip_suffix(']'));
    inner
        .and_then(|inner| call_arguments(inner, "cfg"))
        .is_some_and(|predicate| evaluate_without_agent(predicate) == Truth::False)
}

fn gated_by_preceding_attribute(node: Node, source: &[u8]) -> bool {
    let mut previous = node.prev_sibling();
    while let Some(sibling) = previous {
        match sibling.kind() {
            "attribute_item" => {
                let text = sibling.utf8_text(source).unwrap_or_default();
                if attribute_requires_agent(text) {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => return false,
        }
        previous = sibling.prev_sibling();
    }
    false
}

fn gated_by_inner_attribute(root: Node, source: &[u8]) -> bool {
    let mut cursor = root.walk();
    let gated = root.children(&mut cursor).any(|child| {
        child.kind() == "inner_attribute_item"
            && attribute_requires_agent(child.utf8_text(source).unwrap_or_default())
    });
    gated
}

fn is_gated(node: Node, root: Node, source: &[u8]) -> bool {
    if gated_by_inner_attribute(root, source) {
        return true;
    }
    let mut current = Some(node);
    while let Some(ancestor) = current {
        if gated_by_preceding_attribute(ancestor, source) {
            return true;
        }
        current = ancestor.parent();
    }
    false
}

fn collect_tokens<'tree>(node: Node<'tree>, out: &mut Vec<Node<'tree>>) {
    if matches!(
        node.kind(),
        "line_comment" | "block_comment" | "char_literal"
    ) {
        return;
    }
    if node.child_count() == 0 || matches!(node.kind(), "string_literal" | "raw_string_literal") {
        out.push(node);
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_tokens(child, out);
    }
}

fn token_text<'a>(token: Option<&Node>, source: &'a [u8]) -> &'a str {
    let text = token
        .and_then(|node| node.utf8_text(source).ok())
        .unwrap_or_default();
    match text.strip_prefix("r#") {
        Some(name) if !name.starts_with(['"', '#']) => name,
        _ => text,
    }
}

fn group_spelling(
    tokens: &[Node],
    open: usize,
    source: &[u8],
    module: &str,
    members: &[&str],
) -> Option<String> {
    let mut depth = 0usize;
    for (offset, token) in tokens[open..].iter().enumerate() {
        match token_text(Some(token), source) {
            "{" => depth += 1,
            "}" => {
                depth -= 1;
                if depth == 0 {
                    return None;
                }
            }
            "self" if depth == 1 && token_text(tokens.get(open + offset + 1), source) == "as" => {
                return Some(format!("{module}::{{self as ..}}"));
            }
            name if members.contains(&name) => {
                return Some(format!("{module}::{{..{name}..}}"));
            }
            _ => {}
        }
    }
    None
}

fn in_foreign_block(node: Node) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if parent.kind() == "foreign_mod_item" {
            return true;
        }
        current = parent.parent();
    }
    false
}

fn spawn_crate_path(name: &str, previous: &str, following: &str) -> bool {
    let module = name.replace('_', "-");
    SPAWN_CRATES.contains(&module.as_str())
        && previous != "."
        && (previous == "crate" || following == "::" || following == "as")
}

fn path_tail<'a>(tokens: &[Node], start: usize, source: &'a [u8]) -> Vec<&'a str> {
    let mut tail: Vec<&str> = Vec::new();
    let mut depth = 0usize;
    for token in &tokens[start..] {
        let text = token_text(Some(token), source);
        let word = text
            .chars()
            .next()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
        match text {
            "{" if depth > 0 || tail.last() == Some(&"::") => depth += 1,
            "}" if depth > 0 => depth -= 1,
            "::" | "*" => {}
            _ if word || depth > 0 => {}
            _ => break,
        }
        tail.push(text);
    }
    tail
}

fn group_has_self(rest: &[&str]) -> bool {
    let mut depth = 0usize;
    for text in rest {
        match *text {
            "{" => depth += 1,
            "}" if depth == 0 => return false,
            "}" => depth -= 1,
            "self" if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn imported_wrapper_module<'a>(tail: &[&'a str]) -> Option<&'a str> {
    tail.iter().enumerate().find_map(|(position, name)| {
        if !WRAPPER_MODULES.contains(name) {
            return None;
        }
        let imported = match tail.get(position + 1).copied() {
            None | Some("as" | "," | "}") => true,
            Some("::") => match tail.get(position + 2).copied() {
                Some("*") => true,
                Some("{") => group_has_self(&tail[position + 3..]),
                _ => false,
            },
            _ => false,
        };
        imported.then_some(*name)
    })
}

fn wrapper_spelling(tokens: &[Node], index: usize, source: &[u8], wrapper: &str) -> Option<String> {
    let tail = path_tail(tokens, index + 1, source);
    if tail.get(1) == Some(&"*") {
        return Some(format!("{wrapper}::*"));
    }
    tail.iter()
        .find(|name| WRAPPER_SPAWN_NAMES.contains(name))
        .copied()
        .or_else(|| imported_wrapper_module(&tail))
        .map(|name| format!("{wrapper}::{name}"))
        .or_else(|| {
            if tail.get(1) == Some(&"{") {
                group_spelling(tokens, index + 2, source, wrapper, &[])
            } else {
                None
            }
        })
}

fn string_value(literal: &str) -> Option<&str> {
    let (quoted, raw) = match literal.strip_prefix('r') {
        Some(rest) => (rest.trim_matches('#'), true),
        None => (literal, false),
    };
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    (raw || !inner.contains('\\')).then_some(inner)
}

fn link_name_spelling(value: Option<&Node>, source: &[u8]) -> Option<String> {
    let literal =
        value.filter(|node| matches!(node.kind(), "string_literal" | "raw_string_literal"))?;
    match string_value(token_text(Some(literal), source)) {
        Some(name) if LIBC_ONLY_FUNCTIONS.contains(&name) || spawn_function_name(name) => {
            Some(format!("link_name {name}"))
        }
        Some(_) => None,
        None => Some("link_name unreadable".to_string()),
    }
}

fn spawn_function_name(name: &str) -> bool {
    SPAWN_FUNCTIONS.contains(&name)
        || SPAWN_FUNCTION_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn spawn_spelling(tokens: &[Node], index: usize, source: &[u8]) -> Option<String> {
    let at = |offset: usize| token_text(tokens.get(index + offset), source);
    let previous = token_text(
        index.checked_sub(1).and_then(|before| tokens.get(before)),
        source,
    );
    match at(0) {
        module @ ("process" | "libc") if at(1) == "as" => Some(format!("{module} as {}", at(2))),
        "process" if at(1) == "::" => {
            let next = at(2);
            if SPAWN_TYPES.contains(&next) || next == "*" {
                Some(format!("process::{next}"))
            } else if next == "{" {
                group_spelling(tokens, index + 2, source, "process", SPAWN_TYPES)
            } else {
                None
            }
        }
        "libc" if at(1) == "::" && LIBC_ONLY_FUNCTIONS.contains(&at(2)) => {
            Some(format!("libc::{}", at(2)))
        }
        "libc" if at(1) == "::" && at(2) == "*" => Some("libc::*".to_string()),
        "libc" if at(1) == "::" && at(2) == "{" => {
            group_spelling(tokens, index + 2, source, "libc", LIBC_ONLY_FUNCTIONS)
        }
        "link_name" if matches!(previous, "[" | ",") && at(1) == "=" => {
            link_name_spelling(tokens.get(index + 2), source)
        }
        wrapper if WRAPPER_CRATES.contains(&wrapper) && previous != "." && at(1) == "as" => {
            Some(format!("{wrapper} as {}", at(2)))
        }
        wrapper if WRAPPER_CRATES.contains(&wrapper) && previous != "." && at(1) == "::" => {
            wrapper_spelling(tokens, index, source, wrapper)
        }
        name if spawn_crate_path(name, previous, at(1)) => Some(format!("{name} crate")),
        name if previous != "." && spawn_function_name(name) => Some(name.to_string()),
        name if previous == "fn"
            && LIBC_ONLY_FUNCTIONS.contains(&name)
            && in_foreign_block(tokens[index]) =>
        {
            Some(format!("extern fn {name}"))
        }
        _ => None,
    }
}

fn parse_source(source: &str) -> Result<Tree, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|error| format!("the Rust grammar does not load: {error}"))?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "the parser returned no tree".to_string())?;
    if tree.root_node().has_error() {
        return Err(
            "the source does not parse cleanly, so no spawn scan can be trusted".to_string(),
        );
    }
    Ok(tree)
}

fn literal_text(node: Node, source: &[u8]) -> Option<String> {
    let text = node.utf8_text(source).ok()?;
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.contains('\\')).then(|| inner.to_string())
}

fn is_open(text: &str) -> bool {
    matches!(text, "(" | "[" | "{")
}

fn is_close(text: &str) -> bool {
    matches!(text, ")" | "]" | "}")
}

fn group_end(tokens: &[Node], open: usize, source: &[u8]) -> usize {
    let mut depth = 0usize;
    for (offset, token) in tokens[open..].iter().enumerate() {
        let text = token_text(Some(token), source);
        if is_open(text) {
            depth += 1;
        } else if is_close(text) {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return open + offset;
            }
        }
    }
    tokens.len()
}

fn include_aliases<'a>(tokens: &[Node], source: &'a [u8]) -> Vec<&'a str> {
    tokens
        .windows(3)
        .filter(|window| {
            token_text(Some(&window[0]), source) == "include"
                && token_text(Some(&window[1]), source) == "as"
        })
        .map(|window| token_text(Some(&window[2]), source))
        .filter(|alias| *alias != "_")
        .collect()
}

fn include_target(tokens: &[Node], open: usize, source: &[u8]) -> Option<String> {
    let end = group_end(tokens, open, source);
    let literal = match &tokens[open + 1..end] {
        [only] => only,
        [only, comma] if token_text(Some(comma), source) == "," => only,
        _ => return None,
    };
    literal_text(*literal, source)
}

fn names_path_attribute(tokens: &[Node], index: usize, open: Option<usize>, source: &[u8]) -> bool {
    let Some(open) = open else {
        return false;
    };
    let text = |position: Option<usize>| token_text(position.and_then(|at| tokens.get(at)), source);
    match text(Some(open)) {
        "[" => {
            index == open + 1
                && (text(open.checked_sub(1)) == "#"
                    || (text(open.checked_sub(1)) == "!" && text(open.checked_sub(2)) == "#"))
        }
        "(" => text(open.checked_sub(1)) == "cfg_attr" && text(index.checked_sub(1)) == ",",
        _ => false,
    }
}

fn links_in(source: &str) -> Result<Vec<Link>, String> {
    let tree = parse_source(source)?;
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    collect_tokens(tree.root_node(), &mut tokens);
    let aliases = include_aliases(&tokens, bytes);
    let mut open: Vec<usize> = Vec::new();
    let mut links = Vec::new();
    for index in 0..tokens.len() {
        let text = |offset: usize| token_text(tokens.get(index + offset), bytes);
        let line = tokens[index].start_position().row + 1;
        let name = text(0);
        if is_open(name) {
            open.push(index);
        } else if is_close(name) {
            open.pop();
        } else if (name == "include" || aliases.contains(&name))
            && text(1) == "!"
            && is_open(text(2))
        {
            links.push(Link {
                line,
                target: include_target(&tokens, index + 2, bytes),
            });
        } else if name == "path"
            && text(1) == "="
            && names_path_attribute(&tokens, index, open.last().copied(), bytes)
        {
            links.push(Link {
                line,
                target: tokens
                    .get(index + 2)
                    .and_then(|value| literal_text(*value, bytes)),
            });
        }
    }
    Ok(links)
}

fn spawn_sites(source: &str) -> Result<Vec<SpawnSite>, String> {
    let tree = parse_source(source)?;
    let root = tree.root_node();
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    collect_tokens(root, &mut tokens);
    Ok((0..tokens.len())
        .filter_map(|index| {
            let spelling = spawn_spelling(&tokens, index, bytes)?;
            Some(SpawnSite {
                line: tokens[index].start_position().row + 1,
                spelling,
                gated: is_gated(tokens[index], root, bytes),
            })
        })
        .collect())
}

fn spawn_findings(root: &Path, files: &[PathBuf]) -> Vec<String> {
    let mut findings = Vec::new();
    for file in files {
        let path = relative(root, file);
        if path == KEYCHAIN_SOURCE {
            continue;
        }
        let sites = spawn_sites(&read_text(file)).unwrap_or_else(|error| panic!("{path}: {error}"));
        for site in sites {
            if path != AGENT_SOURCE {
                findings.push(format!(
                    "{path}:{} spawns a process ({}) outside agent.rs",
                    site.line, site.spelling
                ));
            } else if !site.gated {
                findings.push(format!(
                    "{path}:{} spawn site {} is not in a cfg(feature = \"agent\") item",
                    site.line, site.spelling
                ));
            }
        }
    }
    findings
}

fn binary_findings(binary: &str, bytes: &[u8]) -> Vec<String> {
    names_found(&provider_matcher(), bytes)
        .into_iter()
        .map(|(name, offset)| format!("the {binary} binary holds a {name} at byte offset {offset}"))
        .collect()
}

fn linked_package_files(packages: &[LocalPackage], linked: &[String]) -> Vec<PathBuf> {
    packages
        .iter()
        .filter(|package| linked.contains(&package.name))
        .flat_map(|package| package_files(package, true))
        .collect()
}

fn sync_sources(root: &Path) -> Vec<PathBuf> {
    let linked = crate_names(sync_tree(true));
    linked_sources(root, linked_package_files(local_packages(), &linked))
}

fn client_or_tls_in(names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| {
            CLIENT_CRATES.contains(&name.as_str())
                || TLS_NAME_PARTS.iter().any(|part| name.contains(part))
        })
        .cloned()
        .collect()
}

fn features_of(nodes: &[TreeNode], name: &str) -> Vec<String> {
    nodes
        .iter()
        .filter(|node| node.name == name)
        .flat_map(|node| node.features.iter().cloned())
        .collect()
}

fn tree_difference_findings(napl: &[TreeNode], sync: &[TreeNode]) -> Vec<String> {
    let napl_names = crate_names(napl);
    let mut findings: Vec<String> = client_or_tls_in(&napl_names)
        .into_iter()
        .map(|name| format!("{name}, a client or TLS crate, is in the tree of napl"))
        .collect();
    findings.extend(
        CLIENT_FEATURES
            .iter()
            .filter(|(name, feature)| features_of(napl, name).iter().any(|on| on == feature))
            .map(|(name, feature)| format!("{name} has its {feature} feature in the tree of napl")),
    );
    if napl_names.iter().any(|name| name == SYNC_CRATE) {
        findings.push("napl-sync is in the tree of napl".to_string());
    }
    if client_or_tls_in(&crate_names(sync)).is_empty() {
        findings.push(
            "the tree of napl-sync lists no client or TLS crate, so the two trees do not differ"
                .to_string(),
        );
    }
    findings
}

fn agent_feature_findings(sync: &[TreeNode]) -> Vec<String> {
    features_of(sync, "napl")
        .iter()
        .filter(|feature| *feature == "agent")
        .take(1)
        .map(|_| {
            "the tree of napl-sync turns on the agent feature of napl, so its spawn code is linked into napl-sync"
                .to_string()
        })
        .collect()
}

fn enclosing_function<'a>(node: Node, source: &'a [u8]) -> &'a str {
    let mut current = node.parent();
    while let Some(parent) = current {
        if parent.kind() == "function_item" {
            return parent
                .child_by_field_name("name")
                .and_then(|name| name.utf8_text(source).ok())
                .unwrap_or_default();
        }
        current = parent.parent();
    }
    ""
}

fn keychain_findings(source: &str) -> Result<Vec<String>, String> {
    let tree = parse_source(source)?;
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    collect_tokens(tree.root_node(), &mut tokens);
    let text = |index: usize| token_text(tokens.get(index), bytes);
    let mut findings: Vec<String> = spawn_sites(source)?
        .into_iter()
        .filter(|site| !site.spelling.starts_with("process::"))
        .map(|site| format!("line {} spawns through {}", site.line, site.spelling))
        .collect();
    let mut starters = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let line = token.start_position().row + 1;
        match text(index) {
            "CommandExt" => findings.push(format!("line {line} names CommandExt")),
            "Command" if text(index + 1) == "as" => {
                findings.push(format!("line {line} renames Command"))
            }
            "Command" if text(index + 1) == "::" && text(index + 2) == "new" => {
                starters.push(enclosing_function(*token, bytes))
            }
            _ => {}
        }
    }
    if starters != [KEYCHAIN_STARTER] {
        findings.push(format!(
            "Command::new is in {starters:?}; the keychain tools are started once, in {KEYCHAIN_STARTER}"
        ));
    }
    Ok(findings)
}

fn built_executable(succeeded: bool, messages: &str, diagnostics: &str) -> Result<PathBuf, String> {
    if !succeeded {
        return Err(format!(
            "cargo build -p {SYNC_CRATE} failed, so its binary was not checked:\n{diagnostics}"
        ));
    }
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact"
                && message["target"]["name"] == SYNC_CRATE
                && message["target"]["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .ok_or_else(|| {
            format!(
                "cargo build -p {SYNC_CRATE} named no executable, so its binary was not checked"
            )
        })
}

fn build_sync_binary() -> Result<PathBuf, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target = Path::new(SCRATCH_DIR)
        .parent()
        .expect("the scratch directory sits in the target directory");
    let mut command = Command::new(cargo);
    command
        .args([
            "build",
            "-p",
            SYNC_CRATE,
            "--bin",
            SYNC_CRATE,
            "--locked",
            "--message-format=json-render-diagnostics",
            "--target-dir",
        ])
        .arg(target)
        .arg("--manifest-path")
        .arg(workspace_root().join("Cargo.toml"));
    if Path::new(NAPL_BINARY)
        .parent()
        .is_some_and(|profile| profile.ends_with("release"))
    {
        command.arg("--release");
    }
    for (name, _) in std::env::vars_os() {
        if CARGO_TEST_ONLY_VARS
            .iter()
            .any(|prefix| name.to_string_lossy().starts_with(prefix))
        {
            command.env_remove(name);
        }
    }
    let output = command
        .output()
        .map_err(|error| format!("cargo does not run, so {SYNC_CRATE} was not built: {error}"))?;
    built_executable(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

fn sync_binary() -> &'static Path {
    static BINARY: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BINARY
        .get_or_init(build_sync_binary)
        .as_deref()
        .unwrap_or_else(|reason| panic!("P1 (iv) cannot decide for {SYNC_CRATE}: {reason}"))
}

fn usage_command_names(help: &[u8]) -> Result<Vec<String>, String> {
    let document: serde_json::Value = serde_json::from_slice(help)
        .map_err(|error| format!("napl-sync --help prints no JSON document: {error}"))?;
    document["usage"]
        .as_array()
        .ok_or_else(|| "napl-sync --help lists no usage".to_string())?
        .iter()
        .map(|line| {
            line.as_str()
                .and_then(|line| line.strip_prefix("napl-sync "))
                .and_then(|rest| rest.split_whitespace().next())
                .map(String::from)
                .ok_or_else(|| format!("a usage line names no napl-sync command: {line}"))
        })
        .collect()
}

fn help_command_names() -> Vec<String> {
    let output = Command::new(NAPL_BINARY)
        .arg("--help")
        .current_dir(SCRATCH_DIR)
        .output()
        .expect("the napl binary runs");
    assert!(output.status.success(), "napl --help exited non-zero");
    let help: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("napl --help prints one JSON document");
    help["commands"]
        .as_array()
        .expect("the help document lists commands")
        .iter()
        .filter_map(|command| command["name"].as_str().map(String::from))
        .collect()
}

fn violation(clause: &str, what: &str, findings: &[String]) -> String {
    format!("P1 {clause} violated: {what}\n  {}", findings.join("\n  "))
}

#[test]
fn p1_i_shipped_source_holds_no_provider_endpoint_or_credential_variable() {
    let root = workspace_root();
    let files = shipped_sources(&root);
    assert!(
        files.len() > 10,
        "P1 (i): the scan found the shipped sources"
    );
    let findings = source_findings(&root, &files, &allow_entries(&root));
    assert!(
        findings.is_empty(),
        "{}",
        violation("(i)", "the shipped source set names a provider", &findings)
    );
}

#[test]
fn p1_ii_normal_dependency_tree_holds_no_http_client_or_tls_crate() {
    for (command, all_targets) in TREE_SCOPES {
        let names = crate_names(normal_tree(all_targets));
        for anchor in ANCHOR_CRATES {
            assert!(
                names.iter().any(|name| name == anchor),
                "P1 (ii): {command} lists {anchor}, so the listing is the real tree"
            );
        }
        let found = client_crates_in(&names);
        assert!(
            found.is_empty(),
            "{}",
            violation(
                "(ii)",
                &format!("{command} lists an outbound HTTP client or TLS crate"),
                &found
            )
        );
    }
}

#[test]
fn p1_ii_exempt_crates_are_not_linked_into_the_napl_binary() {
    let exempt = exempt_names(&workspace_root());
    for (command, all_targets) in TREE_SCOPES {
        let linked = exempt_crates_linked(&crate_names(normal_tree(all_targets)), &exempt);
        assert!(
            linked.is_empty(),
            "{}",
            violation(
                "(ii)",
                &format!(
                    "a crate on {EXEMPT_LIST} is in {command}, so it is linked into napl and is exempt from the source scan only"
                ),
                &linked
            )
        );
    }
}

#[test]
fn p1_iii_every_spawn_site_is_in_a_cfg_agent_item_of_agent_rs() {
    let root = workspace_root();
    let files = shipped_sources(&root);
    let findings = spawn_findings(&root, &files);
    assert!(
        findings.is_empty(),
        "{}",
        violation(
            "(iii)",
            "a spawn site is not in a cfg(feature = \"agent\") item of agent.rs",
            &findings
        )
    );
    for (command, all_targets) in TREE_SCOPES {
        let found = spawn_crates_in(&crate_names(normal_tree(all_targets)));
        assert!(
            found.is_empty(),
            "{}",
            violation(
                "(iii)",
                &format!("{command} lists a process-spawning crate"),
                &found
            )
        );
    }
    let agent = files
        .iter()
        .find(|file| relative(&root, file) == AGENT_SOURCE)
        .expect("agent.rs is part of the shipped source set");
    let agent_sites = spawn_sites(&read_text(agent)).expect("agent.rs parses");
    assert!(
        !agent_sites.is_empty(),
        "P1 (iii): the scan sees the spawn sites in agent.rs, so a count of 0 means the detector is blind"
    );
}

#[test]
fn p1_iv_binary_bytes_hold_no_provider_endpoint_or_credential_name() {
    let bytes = fs::read(NAPL_BINARY).expect("the napl binary reads");
    assert!(
        bytes.len() > 1_000_000,
        "P1 (iv): the binary under scan is the napl binary"
    );
    let findings = binary_findings("napl", &bytes);
    assert!(
        findings.is_empty(),
        "{}",
        violation(
            "(iv)",
            "the napl binary the test builds without --features agent names a provider",
            &findings
        )
    );
}

#[test]
fn p1_iv_default_binary_help_lists_no_agent_command() {
    let names = help_command_names();
    assert!(
        names.len() > 20,
        "P1 (iv): the help lists the command registry"
    );
    if !cfg!(feature = "agent") {
        assert!(
            !names.iter().any(|name| name == "agent"),
            "P1 (iv) violated: the napl binary the test builds without --features agent lists an agent command in --help"
        );
    }
}

#[test]
fn p1_iv_agent_is_not_in_the_default_feature_set_of_napl() {
    let features = root_features(resolved_root());
    assert!(
        !features.iter().any(|feature| feature == "agent"),
        "{}",
        violation(
            "(iv)",
            "cargo tree -p napl --depth 0 resolves agent among the features of napl without any --features flag, so the default binary lists the agent command and holds its spawn code",
            features
        )
    );
}

#[test]
fn p1_exempt_list_names_the_proxy_and_the_bench_with_reasons() {
    let rows = exempt_rows(&workspace_root());
    for name in ["napl-usage-proxy", "napl-bench"] {
        let reason = rows
            .iter()
            .find(|(listed, _)| listed == name)
            .map(|(_, reason)| reason.as_str());
        assert!(
            reason.is_some_and(|reason| reason.len() > 20),
            "{EXEMPT_LIST} names {name} with a reason"
        );
    }
}

#[test]
fn p1_allow_list_entries_name_data_that_is_still_in_the_source() {
    let root = workspace_root();
    let files = shipped_sources(&root);
    let entries = allow_entries(&root);
    assert!(
        !entries.is_empty(),
        "{ALLOW_LIST} lists the names that are data"
    );
    for entry in &entries {
        let file = files
            .iter()
            .find(|file| relative(&root, file) == entry.path)
            .unwrap_or_else(|| {
                panic!(
                    "{ALLOW_LIST} names {} outside the shipped source set",
                    entry.path
                )
            });
        assert!(
            read_text(file).contains(&entry.needle),
            "{ALLOW_LIST} is stale: {} no longer holds {}",
            entry.path,
            entry.needle
        );
    }
}

#[test]
fn p1_source_scan_flags_endpoints_and_credentials_and_passes_names_that_are_data() {
    let matcher = provider_matcher();
    for planted in [
        "const URL: &str = \"https://API.OpenAI.com/v1\";",
        "let host = \"api.anthropic.com\";",
        "let key = std::env::var(\"ANTHROPIC_API_KEY\");",
        "let key = std::env::var(\"OPENAI_API_KEY\");",
        "let key = std::env::var(\"GEMINI_API_KEY\");",
        "let host = \"generativelanguage.googleapis.com\";",
    ] {
        assert!(
            !provider_names_in(&matcher, planted).is_empty(),
            "not flagged: {planted}"
        );
    }
    for data in [
        "pub const CLAUDE_CLI_JSON: &str = \"application/vnd.claude-cli+json\";",
        "const CLAUDE_ENTRY_PATH: &str = \"CLAUDE.md\";",
        "(\"claude-opus-4-8\", 15_000_000, 75_000_000),",
        "const SPLIT: &str = concat!(\"api.\", \"openai.com\");",
    ] {
        assert!(
            provider_names_in(&matcher, data).is_empty(),
            "flagged: {data}"
        );
    }
}

#[test]
fn p1_allow_list_masks_only_the_named_data_on_a_line() {
    let allow = vec![Allowed {
        path: "crates/napl/src/evidence.rs".to_string(),
        needle: "application/vnd.claude-cli+json".to_string(),
    }];
    let scratch = Path::new(SCRATCH_DIR).join("p1-allow-mask");
    let file = scratch.join("crates/napl/src/evidence.rs");
    fs::create_dir_all(file.parent().expect("the file has a parent")).expect("scratch dir");
    fs::write(
        &file,
        "let a = \"application/vnd.claude-cli+json\";\nlet b = \"application/vnd.claude-cli+json api.openai.com\";\n",
    )
    .expect("scratch file");
    let findings = source_findings(&scratch, &[file], &allow);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert!(
        findings[0]
            .starts_with("crates/napl/src/evidence.rs:2 names a provider endpoint api.openai.com"),
        "{findings:?}"
    );
}

#[test]
fn p1_binary_scan_finds_endpoints_in_bytes_the_source_scan_cannot_see() {
    let mut bytes = vec![0u8; 64];
    bytes.extend_from_slice(b"xx api.openai.com xx");
    bytes.extend_from_slice(&[0, 0, 1]);
    bytes.extend_from_slice(b"ANTHROPIC_API_KEY");
    bytes.extend_from_slice(&[0, 0]);
    bytes.extend_from_slice(b"claude-opus-4-8 and CLAUDE.md");
    let findings = binary_findings("napl", &bytes);
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert!(findings
        .iter()
        .any(|finding| finding.contains("api.openai.com at byte offset 67")));
    assert!(findings
        .iter()
        .any(|finding| finding.contains("ANTHROPIC_")));
    assert!(binary_findings("napl", b"\0\0api\0.openai\0.com\0").is_empty());
}

#[test]
fn p1_client_crate_check_names_each_listed_crate() {
    let tree: Vec<String> = ["axum", "reqwest", "tokio", "hyper-rustls", "rustls", "ureq"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(
        client_crates_in(&tree),
        vec!["reqwest", "hyper-rustls", "rustls", "ureq"]
    );
    assert!(client_crates_in(&[
        "axum".to_string(),
        "hyper".to_string(),
        "hyper-util".to_string()
    ])
    .is_empty());
}

#[test]
fn p1_shipped_scope_ignores_exempt_names_absent_from_the_workspace() {
    let exempt = ["napl-usage-proxy", "napl-bench"];
    assert_eq!(
        shipped_names(&["napl", "napl-store", "napl-usage-proxy"], &exempt),
        vec!["napl", "napl-store"]
    );
    assert_eq!(
        shipped_names(
            &["napl", "napl-bench", "napl-store", "napl-usage-proxy"],
            &exempt
        ),
        vec!["napl", "napl-store"]
    );
    assert_eq!(
        shipped_names(&["napl", "napl-store", "napl-sync"], &exempt),
        vec!["napl", "napl-store", "napl-sync"]
    );
}

#[test]
fn p1_tree_listing_reads_package_names_and_the_features_of_the_root() {
    let nodes = parse_tree(
        "napl v0.1.0 (/w/crates/napl)|agent,default\n\
         axum v0.8.9|default,form\n\
         itoa v1.0.18|\n\
         axum v0.8.9|default,form (*)\n\
         itoa v1.0.18| (*)\n",
    );
    assert_eq!(
        crate_names(&nodes),
        vec!["axum".to_string(), "itoa".to_string(), "napl".to_string()]
    );
    assert_eq!(root_features(&nodes), ["agent", "default"]);
    assert!(root_features(&parse_tree("napl v0.1.0 (/w/crates/napl)|\naxum v0.8.9|\n")).is_empty());
}

#[test]
fn p1_exempt_crates_are_found_by_name_in_the_listing() {
    let names: Vec<String> = ["axum", "napl", "napl-store", "napl-helper"]
        .into_iter()
        .map(String::from)
        .collect();
    let exempt: Vec<String> = ["napl-usage-proxy", "napl-helper", "napl-bench"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(exempt_crates_linked(&names, &exempt), vec!["napl-helper"]);
    assert!(exempt_crates_linked(&names[..3], &exempt).is_empty());
}

fn sites_of(source: &str) -> Vec<(String, bool)> {
    spawn_sites(source)
        .expect("the planted source parses")
        .into_iter()
        .map(|site| (site.spelling, site.gated))
        .collect()
}

#[test]
fn p1_only_the_keychain_file_of_the_sync_client_may_spawn_besides_agent_rs() {
    let root = Path::new(SCRATCH_DIR).join("p1-keychain");
    let others = [
        "crates/napl-sync/src/app.rs",
        "crates/napl-sync/src/inner/keychain.rs",
        "crates/napl/src/keychain.rs",
    ];
    let files: Vec<PathBuf> = others
        .iter()
        .chain([&KEYCHAIN_SOURCE])
        .map(|path| {
            let file = root.join(path);
            fs::create_dir_all(file.parent().expect("parent")).expect("scratch");
            fs::write(
                &file,
                "fn run() { let _ = std::process::Command::new(\"x\"); }\n",
            )
            .expect("scratch");
            file
        })
        .collect();
    let findings = spawn_findings(&root, &files);
    assert_eq!(findings.len(), others.len(), "{findings:?}");
    for (finding, path) in findings.iter().zip(others) {
        assert!(finding.starts_with(path), "{findings:?}");
    }
}

#[test]
fn p1_spawn_scan_tells_gated_from_ungated_and_spawns_from_lookalikes() {
    let gate = "#[cfg(feature = \"agent\")]\n";
    let spawn = "fn run() { let _ = std::process::Command::new(\"x\"); }\n";
    assert_eq!(
        sites_of(&format!("{gate}{spawn}")),
        vec![("process::Command".to_string(), true)]
    );
    assert_eq!(
        sites_of(spawn),
        vec![("process::Command".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!("#[cfg(not(feature = \"agent\"))]\n{spawn}")),
        vec![("process::Command".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!("#[cfg(all(feature = \"agent\", unix))]\n{spawn}")),
        vec![("process::Command".to_string(), true)]
    );
    assert_eq!(
        sites_of(&format!("#[cfg(any(feature = \"agent\", test))]\n{spawn}")),
        vec![("process::Command".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!("{gate}mod inner {{\n{spawn}}}\n")),
        vec![("process::Command".to_string(), true)]
    );
    assert_eq!(
        sites_of("#![cfg(feature = \"agent\")]\nuse std::process::Command;\n"),
        vec![("process::Command".to_string(), true)]
    );
    assert_eq!(
        sites_of("use std::process::{self, Command};\n"),
        vec![("process::{..Command..}".to_string(), false)]
    );
    assert_eq!(
        sites_of("use std::process::*;\n"),
        vec![("process::*".to_string(), false)]
    );
    assert_eq!(
        sites_of("use std::os::unix::process::CommandExt as _;\n"),
        vec![("process::CommandExt".to_string(), false)]
    );
    assert_eq!(
        sites_of(
            "fn run() { unsafe { libc::fork(); libc::kill(1, 0); libc::system(c.as_ptr()); } }\n"
        ),
        vec![
            ("libc::fork".to_string(), false),
            ("libc::system".to_string(), false)
        ]
    );
}

fn spellings_of(source: &str) -> Vec<String> {
    sites_of(source)
        .into_iter()
        .map(|(spelling, _)| spelling)
        .collect()
}

#[test]
fn p1_spawn_scan_names_the_exec_spawn_and_fork_families_and_their_declarations() {
    for name in [
        "execl",
        "execlp",
        "execle",
        "execv",
        "execvp",
        "execvpe",
        "execve",
        "fexecve",
        "popen",
        "posix_spawn",
        "posix_spawnp",
        "vfork",
        "forkpty",
        "CreateProcessA",
        "CreateProcessW",
        "ShellExecuteW",
        "ShellExecuteExA",
        "SYS_execve",
        "SYS_execveat",
        "SYS_fork",
        "SYS_vfork",
        "SYS_clone",
    ] {
        assert_eq!(
            spellings_of(&format!(
                "fn run() {{ unsafe {{ libc::{name}(a, b); }} }}\n"
            )),
            vec![name.to_string()],
            "{name} through libc"
        );
        assert_eq!(
            spellings_of(&format!(
                "extern \"C\" {{ fn {name}(a: u8); }}\nfn run() {{ unsafe {{ {name}(1); }} }}\n"
            )),
            vec![name.to_string(), name.to_string()],
            "{name} declared by hand and called"
        );
    }
    for name in ["system", "fork", "clone", "syscall", "daemon"] {
        assert_eq!(
            spellings_of(&format!("fn run() {{ unsafe {{ libc::{name}(a); }} }}\n")),
            vec![format!("libc::{name}")],
            "{name} through libc"
        );
        assert_eq!(
            spellings_of(&format!(
                "use libc as c;\nfn run() {{ unsafe {{ c::{name}(a); }} }}\n"
            )),
            vec!["libc as c".to_string()],
            "{name} through a libc alias"
        );
        assert_eq!(
            spellings_of(&format!(
                "extern \"C\" {{ pub fn {name}(a: u8) -> i32; }}\nfn run() {{ unsafe {{ {name}(1); }} }}\n"
            )),
            vec![format!("extern fn {name}")],
            "{name} declared by hand"
        );
        assert_eq!(
            spellings_of(&format!(
                "extern \"system\" {{ fn {name}(a: u8) -> i32; }}\n"
            )),
            vec![format!("extern fn {name}")],
            "{name} declared in an extern system block"
        );
    }
    assert_eq!(
        spellings_of("use libc::*;\nfn run() { unsafe { system(a) }; }\n"),
        vec!["libc::*".to_string()]
    );
    assert_eq!(
        spellings_of("use libc::{kill, clone};\n"),
        vec!["libc::{..clone..}".to_string()]
    );
    assert_eq!(
        spellings_of("fn run() { unsafe { libc::syscall(libc::SYS_execve, a, b, c); } }\n"),
        vec!["libc::syscall".to_string(), "SYS_execve".to_string()]
    );
}

#[test]
fn p1_spawn_scan_names_a_path_into_a_process_spawning_crate() {
    assert_eq!(
        spellings_of("fn run() { let _ = duct::cmd(\"x\", [\"y\"]).run(); }\n"),
        vec!["duct crate".to_string()]
    );
    assert_eq!(
        spellings_of("use async_process::Command;\n"),
        vec!["async_process crate".to_string()]
    );
    assert_eq!(
        spellings_of("use command_group::CommandGroup;\n"),
        vec!["command_group crate".to_string()]
    );
    assert_eq!(
        spellings_of("extern crate subprocess;\n"),
        vec!["subprocess crate".to_string()]
    );
    assert_eq!(
        spellings_of("use duct as d;\n"),
        vec!["duct crate".to_string()]
    );
    assert!(spellings_of("fn run(duct: u8) -> u8 { duct + 1 }\n").is_empty());
    assert_eq!(
        spawn_crates_in(&[
            "napl".to_string(),
            "duct".to_string(),
            "async-process".to_string()
        ]),
        vec!["duct".to_string(), "async-process".to_string()]
    );
    assert!(spawn_crates_in(&["napl".to_string(), "libc".to_string()]).is_empty());
}

#[test]
fn p1_spawn_scan_passes_lookalike_names_that_are_not_calls_through_libc() {
    let source = "struct Repo;\n\
        impl Repo {\n    fn fork(&self) -> Repo { Repo }\n    fn system(&self) {}\n}\n\
        fn run(repo: Repo, text: String) {\n\
            let child = repo.fork();\n\
            let copy = text.clone();\n\
            repo.system();\n\
            let again = Clone::clone(&copy);\n\
            let _ = (child, again);\n}\n";
    assert!(spellings_of(source).is_empty());
    assert!(spellings_of("fn run(x: u8) { let _ = x.execv(); }\n").is_empty());
    assert!(spellings_of(
        "use libc::{kill, dup2, EPERM};\nfn f() { unsafe { libc::kill(1, 0); } }\n"
    )
    .is_empty());
}

#[test]
fn p1_spawn_scan_sees_a_spawn_module_reached_through_an_alias() {
    let call = "fn run() { let _ = p::Command::new(\"x\"); }\n";
    assert_eq!(
        sites_of(&format!("use std::process as p;\n{call}")),
        vec![("process as p".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!("use std::process::{{self as p}};\n{call}")),
        vec![("process::{self as ..}".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!("use std::process::{{exit, self as p}};\n{call}")),
        vec![("process::{self as ..}".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!("use std::{{io, process as p}};\n{call}")),
        vec![("process as p".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!("use ::std::process as p;\n{call}")),
        vec![("process as p".to_string(), false)]
    );
    assert_eq!(
        sites_of(&format!(
            "#[cfg(feature = \"agent\")]\nuse std::process as p;\n{call}"
        )),
        vec![("process as p".to_string(), true)]
    );
    assert_eq!(
        sites_of("use libc as l;\nfn run() { unsafe { l::system(c.as_ptr()) }; }\n"),
        vec![("libc as l".to_string(), false)]
    );
    assert_eq!(
        sites_of("use libc::{self as l};\n"),
        vec![("libc::{self as ..}".to_string(), false)]
    );
    assert_eq!(
        sites_of("use libc::{kill, system};\n"),
        vec![("libc::{..system..}".to_string(), false)]
    );
    assert!(
        sites_of("use std::process::{self, exit};\nfn run() { process::exit(1); }\n").is_empty()
    );
    assert!(sites_of("use libc::{dup2, kill, self};\n").is_empty());
}

#[test]
fn p1_spawn_scan_ignores_lookalikes_comments_and_strings() {
    let source = "// std::process::Command\n\
        /// use std::process::Command;\n\
        const NAME: &str = \"std::process::Command\";\n\
        fn grammar() { let _ = clap::Command::new(\"napl\"); }\n\
        fn leave() { let _ = std::process::id(); std::process::exit(2); }\n";
    assert!(sites_of(source).is_empty());
}

#[test]
fn p1_spawn_scan_refuses_a_source_it_cannot_parse() {
    assert!(spawn_sites("fn broken( {").is_err());
}

#[test]
fn p1_spawn_scan_names_a_hand_declared_syscall_with_raw_numbers() {
    assert_eq!(
        spellings_of(
            "extern \"C\" { fn syscall(number: i64, ...) -> i64; }\nfn run() { unsafe { syscall(59, 0, 0, 0); } }\n"
        ),
        vec!["extern fn syscall".to_string()]
    );
    assert_eq!(
        spellings_of("fn run() { unsafe { libc::syscall(59, a, b, c); } }\n"),
        vec!["libc::syscall".to_string()]
    );
    assert_eq!(
        spellings_of("use libc::syscall;\n"),
        vec!["libc::syscall".to_string()]
    );
    assert!(spellings_of("fn run(syscall: u8) -> u8 { syscall + 1 }\n").is_empty());
    assert!(spellings_of("fn run(t: Trace) { t.syscall(59); }\n").is_empty());
}

#[test]
fn p1_spawn_scan_names_the_nix_and_rustix_wrappers_and_their_aliases() {
    for (source, spellings) in [
        (
            "fn run() { let _ = unsafe { nix::unistd::fork() }; }\n",
            vec!["nix::fork"],
        ),
        (
            "fn run() { let _ = nix::unistd::execvp(a, b); }\n",
            vec!["execvp"],
        ),
        (
            "fn run() { let _ = nix::pty::forkpty(None, None); }\n",
            vec!["forkpty"],
        ),
        (
            "use nix::spawn::posix_spawn;\n",
            vec!["nix::spawn", "posix_spawn"],
        ),
        ("use nix::sched::clone;\n", vec!["nix::clone"]),
        ("use nix::unistd::{close, fork, Pid};\n", vec!["nix::fork"]),
        (
            "use nix::{sys::wait::waitpid, unistd::execve};\n",
            vec!["execve"],
        ),
        ("use ::nix::unistd::daemon;\n", vec!["nix::daemon"]),
        ("use nix::unistd;\n", vec!["nix::unistd"]),
        ("use nix::unistd as u;\n", vec!["nix::unistd"]),
        ("use nix::unistd::{self, Pid};\n", vec!["nix::unistd"]),
        ("use nix::unistd::*;\n", vec!["nix::unistd"]),
        ("use nix::{sys::stat, unistd};\n", vec!["nix::unistd"]),
        ("use nix::*;\n", vec!["nix::*"]),
        ("use nix as n;\n", vec!["nix as n"]),
        ("extern crate nix as n;\n", vec!["nix as n"]),
        (
            "fn run() { let _ = unsafe { rustix::runtime::kernel_fork() }; }\n",
            vec!["rustix::kernel_fork"],
        ),
        (
            "fn run() { let _ = unsafe { rustix::runtime::execve(a, b, c) }; }\n",
            vec!["execve"],
        ),
        (
            "use rustix::runtime::{execveat, tkill};\n",
            vec!["rustix::execveat"],
        ),
        ("use rustix::runtime;\n", vec!["rustix::runtime"]),
        ("use rustix as r;\n", vec!["rustix as r"]),
    ] {
        assert_eq!(spellings_of(source), spellings, "{source}");
    }
}

#[test]
fn p1_spawn_scan_passes_nix_and_rustix_paths_that_do_not_spawn() {
    for source in [
        "fn run() { let _ = nix::unistd::getpid(); }\n",
        "use nix::unistd::{getuid, Pid};\n",
        "use nix::sys::signal::{kill, Signal};\n",
        "use nix::errno::Errno;\n",
        "use nix::sys::{stat, wait};\n",
        "fn run() { let _ = rustix::fs::open(a, b, c); }\n",
        "fn run() { let _ = rustix::process::getpid(); }\n",
        "use rustix::runtime::tkill;\n",
        "use rustix::io;\n",
        "fn run(nix: u8) -> u8 { nix + 1 }\n",
        "fn run(r: Repo) { let _ = r.fork(); let _ = r.nix; }\n",
    ] {
        assert!(spellings_of(source).is_empty(), "{source}");
    }
}

fn link_targets_of(source: &str) -> Vec<(usize, Option<String>)> {
    links_in(source)
        .expect("the planted source parses")
        .into_iter()
        .map(|link| (link.line, link.target))
        .collect()
}

#[test]
fn p1_link_scan_reads_path_attributes_and_include_macros() {
    assert_eq!(
        link_targets_of("#[path = \"../extra/spawn.rs\"]\nmod spawn;\n"),
        vec![(1, Some("../extra/spawn.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("fn run() {}\n#[cfg_attr(unix, path = \"unix.rs\")]\nmod sys;\n"),
        vec![(2, Some("unix.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("#![path = \"inner.rs\"]\n"),
        vec![(1, Some("inner.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("include!(\"../extra/inc.rs\");\n"),
        vec![(1, Some("../extra/inc.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("fn run() { core::include!(\"x.rs\"); }\n"),
        vec![(1, Some("x.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n"),
        vec![(1, None)]
    );
    assert_eq!(
        link_targets_of("#[path = r\"raw.rs\"]\nmod raw;\n"),
        vec![(1, None)]
    );
    assert!(link_targets_of(
        "#[doc = \"path = x.rs\"]\nfn f() {}\nconst P: &str = include_str!(\"data.txt\");\nmod ordinary;\n"
    )
    .is_empty());
    assert!(link_targets_of(
        "#[utoipa::path(get, path = \"/q\")]\nfn q() {}\n#[cfg_attr(unix, utoipa::path(get, path = \"/r\"))]\nfn r() {}\n"
    )
    .is_empty());
}

#[test]
fn p1_spawn_scan_names_a_self_alias_of_nix_and_rustix() {
    for (source, spellings) in [
        ("use nix::{self as n};\n", vec!["nix::{self as ..}"]),
        ("use ::nix::{self as n};\n", vec!["nix::{self as ..}"]),
        (
            "use nix::{sys::stat, self as n};\n",
            vec!["nix::{self as ..}"],
        ),
        ("use rustix::{self as rx};\n", vec!["rustix::{self as ..}"]),
        (
            "use ::rustix::{self as rx, io};\n",
            vec!["rustix::{self as ..}"],
        ),
    ] {
        assert_eq!(spellings_of(source), spellings, "{source}");
    }
    for source in [
        "use nix::{self};\n",
        "use nix::{self, sys::stat};\n",
        "use nix::{sys::stat as s, errno::Errno};\n",
        "use rustix::{io, fs};\n",
    ] {
        assert!(spellings_of(source).is_empty(), "{source}");
    }
}

#[test]
fn p1_spawn_scan_reads_through_raw_identifiers() {
    for (source, spellings) in [
        (
            "fn run() { let _ = unsafe { nix::unistd::r#fork() }; }\n",
            vec!["nix::fork"],
        ),
        (
            "fn run() { let _ = unsafe { rustix::runtime::r#fork() }; }\n",
            vec!["rustix::fork"],
        ),
        (
            "fn run() { unsafe { libc::r#syscall(59, a, b, c); } }\n",
            vec!["libc::syscall"],
        ),
        ("fn run() { unsafe { libc::r#fork(); } }\n", vec!["libc::fork"]),
        (
            "fn run() { unsafe { libc::r#execve(a, b, c); } }\n",
            vec!["execve"],
        ),
        (
            "extern \"C\" { fn r#syscall(n: i64, ...) -> i64; }\nfn run() { unsafe { r#syscall(59, 0, 0, 0); } }\n",
            vec!["extern fn syscall"],
        ),
        ("use std::process::r#Command;\n", vec!["process::Command"]),
        ("use r#libc::r#system;\n", vec!["libc::system"]),
        ("use r#nix::r#unistd::r#fork;\n", vec!["nix::fork"]),
    ] {
        assert_eq!(spellings_of(source), spellings, "{source}");
    }
    assert!(spellings_of("fn run() { let r#type = 1; let r#fork = r#type; }\n").is_empty());
    assert!(spellings_of("const RAW: &str = r#\"libc::syscall\"#;\n").is_empty());
}

#[test]
fn p1_spawn_scan_names_a_link_name_that_renames_a_spawn_function() {
    for (source, spellings) in [
        (
            "extern \"C\" {\n    #[link_name = \"syscall\"]\n    fn sc(n: i64, ...) -> i64;\n}\n",
            vec!["link_name syscall"],
        ),
        (
            "extern \"C\" { #[link_name = \"fork\"] fn f() -> i32; }\n",
            vec!["link_name fork"],
        ),
        (
            "extern \"C\" { #[link_name = \"execve\"] fn e(a: u8); }\n",
            vec!["link_name execve"],
        ),
        (
            "extern \"C\" { #[link_name = \"daemon\"] fn d(a: i32, b: i32) -> i32; }\n",
            vec!["link_name daemon"],
        ),
        (
            "extern \"C\" { #[link_name = r\"syscall\"] fn sc(n: i64) -> i64; }\n",
            vec!["link_name syscall"],
        ),
        (
            "extern \"C\" { #[cfg_attr(unix, link_name = \"syscall\")] fn sc(n: i64) -> i64; }\n",
            vec!["link_name syscall"],
        ),
        (
            "extern \"C\" { #[link_name = \"sys\\x63all\"] fn sc(n: i64) -> i64; }\n",
            vec!["link_name unreadable"],
        ),
    ] {
        assert_eq!(spellings_of(source), spellings, "{source}");
    }
    for source in [
        "extern \"C\" { #[link_name = \"getpid\"] fn gp() -> i32; }\n",
        "fn run() { let link_name = \"fork\"; let _ = link_name; }\n",
        "struct Item { link_name: String }\nfn run(item: Item) { let _ = item.link_name; }\n",
        "fn run(mut link_name: String, other: String) { link_name = other; let _ = link_name; }\n",
    ] {
        assert!(spellings_of(source).is_empty(), "{source}");
    }
}

#[test]
fn p1_link_scan_follows_include_and_path_inside_macros_and_through_aliases() {
    assert_eq!(
        link_targets_of("macro_rules! inc { () => { include!(\"../extra/a.rs\"); }; }\ninc!();\n"),
        vec![(1, Some("../extra/a.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of(
            "macro_rules! pm {\n    () => {\n        #[path = \"../extra/b.rs\"]\n        mod b;\n    };\n}\npm!();\n"
        ),
        vec![(3, Some("../extra/b.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of(
            "macro_rules! cm { () => { #[cfg_attr(unix, path = \"../extra/c.rs\")] mod c; }; }\n"
        ),
        vec![(1, Some("../extra/c.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("cfg_wrap! { include!(\"../extra/d.rs\"); }\n"),
        vec![(1, Some("../extra/d.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of(
            "cfg_if::cfg_if! {\n    if #[cfg(unix)] {\n        include!(\"unix.rs\");\n    } else {\n        #[path = \"other.rs\"]\n        mod other;\n    }\n}\n"
        ),
        vec![(3, Some("unix.rs".to_string())), (5, Some("other.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("wrap!(wrap2!(include!(\"../extra/e.rs\")));\n"),
        vec![(1, Some("../extra/e.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("use core::include as inc;\ninc!(\"../extra/f.rs\");\n"),
        vec![(2, Some("../extra/f.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("use std::{io, include as inc};\nfn run() { inc!(\"g.rs\"); }\n"),
        vec![(2, Some("g.rs".to_string()))]
    );
    assert_eq!(
        link_targets_of("macro_rules! m { ($p:literal) => { include!($p); }; }\n"),
        vec![(1, None)]
    );
    assert_eq!(
        link_targets_of("macro_rules! m { () => { #[path = $p] mod p; }; }\n"),
        vec![(1, None)]
    );
    assert_eq!(
        link_targets_of("include!(\"trailing.rs\",);\n"),
        vec![(1, Some("trailing.rs".to_string()))]
    );
    assert!(link_targets_of(
        "use core::include as _;\nmacro_rules! m { () => { include_str!(\"d.txt\"); #[doc = \"path = x.rs\"] fn f() {} }; }\nwrap! { #[cfg(path = \"x\")] fn g() {} #[utoipa::path(get, path = \"/q\")] fn h() {} }\n"
    )
    .is_empty());
}

#[test]
fn p1_linked_sources_follow_includes_and_paths_that_a_macro_carries() {
    let scratch = Path::new(SCRATCH_DIR).join("p1-linked-macros");
    let _ = fs::remove_dir_all(&scratch);
    let src = scratch.join("crates/demo/src");
    let extra = scratch.join("crates/demo/extra");
    fs::create_dir_all(&src).expect("scratch src dir");
    fs::create_dir_all(&extra).expect("scratch extra dir");
    fs::write(
        src.join("lib.rs"),
        "macro_rules! inc { () => { include!(\"../extra/body.rs\"); }; }\n\
         inc!();\n\
         macro_rules! pm { () => { #[path = \"../extra/attr.rs\"] mod attr; }; }\n\
         pm!();\n\
         cfg_wrap! { include!(\"../extra/wrapped.rs\"); }\n\
         use core::include as aliased;\n\
         aliased!(\"../extra/alias.rs\");\n",
    )
    .expect("scratch lib");
    for (name, body) in [
        (
            "body.rs",
            "fn a() { let _ = std::process::Command::new(\"x\"); }\n",
        ),
        ("attr.rs", "fn b() { unsafe { libc::fork(); } }\n"),
        ("wrapped.rs", "fn c() { unsafe { libc::daemon(0, 0); } }\n"),
        ("alias.rs", "fn d() { let _ = nix::unistd::fork(); }\n"),
    ] {
        fs::write(extra.join(name), body).expect("scratch extra file");
    }
    let found = linked_sources(&scratch, vec![src.join("lib.rs")]);
    let names: Vec<String> = found.iter().map(|file| relative(&scratch, file)).collect();
    assert_eq!(
        names,
        vec![
            "crates/demo/src/lib.rs",
            "crates/demo/extra/body.rs",
            "crates/demo/extra/attr.rs",
            "crates/demo/extra/wrapped.rs",
            "crates/demo/extra/alias.rs"
        ]
    );
    let findings = spawn_findings(&scratch, &found);
    assert_eq!(findings.len(), 4, "{findings:?}");
}

#[test]
fn p1_package_listing_reads_the_shipped_target_sources_of_local_packages() {
    let packages = parse_local_packages(
        r#"{"packages":[
            {"name":"napl","source":null,"manifest_path":"/w/crates/napl/Cargo.toml","targets":[
                {"kind":["lib"],"src_path":"/w/crates/napl/src/lib.rs"},
                {"kind":["bin"],"src_path":"/w/crates/napl/extra/bin.rs"},
                {"kind":["test"],"src_path":"/w/crates/napl/tests/t.rs"},
                {"kind":["example"],"src_path":"/w/crates/napl/examples/e.rs"},
                {"kind":["bench"],"src_path":"/w/crates/napl/benches/b.rs"},
                {"kind":["custom-build"],"src_path":"/w/crates/napl/build.rs"}]},
            {"name":"serde","source":"registry+https://github.com/rust-lang/crates.io-index","manifest_path":"/c/serde/Cargo.toml","targets":[
                {"kind":["lib"],"src_path":"/c/serde/src/lib.rs"}]},
            {"name":"spawn-only","source":null,"manifest_path":"/w/crates/spawn-only/Cargo.toml","targets":[
                {"kind":["proc-macro"],"src_path":"/w/crates/spawn-only/src/lib.rs"}]}
        ]}"#,
    );
    let names: Vec<&str> = packages
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    assert_eq!(names, vec!["napl", "spawn-only"]);
    assert_eq!(packages[0].dir, PathBuf::from("/w/crates/napl"));
    assert_eq!(
        packages[0].sources,
        vec![
            PathBuf::from("/w/crates/napl/src/lib.rs"),
            PathBuf::from("/w/crates/napl/extra/bin.rs")
        ]
    );
    assert_eq!(
        package_files(&packages[0], false),
        vec![PathBuf::from("/w/crates/napl/extra/bin.rs")]
    );
}

#[test]
fn p1_package_files_reach_a_target_outside_src_and_the_whole_src_of_a_path_dependency() {
    let scratch = Path::new(SCRATCH_DIR).join("p1-package-files");
    let _ = fs::remove_dir_all(&scratch);
    let dir = scratch.join("crates/dep");
    fs::create_dir_all(dir.join("src/inner")).expect("scratch src dir");
    fs::create_dir_all(dir.join("extra")).expect("scratch extra dir");
    fs::write(dir.join("src/lib.rs"), "pub mod inner;\n").expect("scratch lib");
    fs::write(
        dir.join("src/inner/mod.rs"),
        "pub fn go() { let _ = std::process::Command::new(\"x\"); }\n",
    )
    .expect("scratch inner");
    fs::write(
        dir.join("extra/bin.rs"),
        "fn main() { unsafe { libc::fork(); } }\n",
    )
    .expect("scratch bin");
    let package = LocalPackage {
        name: "dep".to_string(),
        dir: dir.clone(),
        sources: vec![dir.join("src/lib.rs"), dir.join("extra/bin.rs")],
    };
    let files = package_files(&package, true);
    let names: Vec<String> = files.iter().map(|file| relative(&scratch, file)).collect();
    assert_eq!(
        names,
        vec![
            "crates/dep/src/inner/mod.rs",
            "crates/dep/src/lib.rs",
            "crates/dep/extra/bin.rs"
        ]
    );
    let findings = spawn_findings(&scratch, &files);
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert!(findings[0].starts_with("crates/dep/src/inner/mod.rs:1 spawns a process"));
    assert!(findings[1].starts_with("crates/dep/extra/bin.rs:1 spawns a process (libc::fork)"));
}

#[test]
fn p1_linked_sources_follow_path_attributes_and_includes_out_of_src() {
    let scratch = Path::new(SCRATCH_DIR).join("p1-linked-sources");
    let _ = fs::remove_dir_all(&scratch);
    let src = scratch.join("crates/demo/src");
    let extra = scratch.join("crates/demo/extra");
    fs::create_dir_all(&src).expect("scratch src dir");
    fs::create_dir_all(&extra).expect("scratch extra dir");
    fs::write(
        src.join("lib.rs"),
        "#[path = \"../extra/spawn.rs\"]\nmod spawn;\ninclude!(\"../extra/more.rs\");\n",
    )
    .expect("scratch lib");
    fs::write(
        extra.join("spawn.rs"),
        "pub fn go() { let _ = std::process::Command::new(\"x\"); }\ninclude!(\"./more.rs\");\n",
    )
    .expect("scratch spawn");
    fs::write(
        extra.join("more.rs"),
        "fn again() { unsafe { libc::fork(); } }\n",
    )
    .expect("scratch more");
    let found = linked_sources(&scratch, vec![src.join("lib.rs")]);
    let names: Vec<String> = found.iter().map(|file| relative(&scratch, file)).collect();
    assert_eq!(
        names,
        vec![
            "crates/demo/src/lib.rs",
            "crates/demo/extra/spawn.rs",
            "crates/demo/extra/more.rs"
        ]
    );
    let findings = spawn_findings(&scratch, &found);
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert!(
        findings[0].starts_with("crates/demo/extra/spawn.rs:1 spawns a process (process::Command)")
    );
    assert!(findings[1].starts_with("crates/demo/extra/more.rs:1 spawns a process (libc::fork)"));
}

#[test]
#[should_panic(expected = "pulls in a file by a path the scan cannot read")]
fn p1_linked_sources_refuse_an_include_whose_path_is_built_at_compile_time() {
    let scratch = Path::new(SCRATCH_DIR).join("p1-linked-unreadable");
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).expect("scratch dir");
    let lib = scratch.join("lib.rs");
    fs::write(&lib, "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n").expect("scratch lib");
    linked_sources(&scratch, vec![lib]);
}

#[test]
#[should_panic(expected = "which is not a file")]
fn p1_linked_sources_refuse_a_path_attribute_that_names_no_file() {
    let scratch = Path::new(SCRATCH_DIR).join("p1-linked-missing");
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).expect("scratch dir");
    let lib = scratch.join("lib.rs");
    fs::write(&lib, "#[path = \"gone.rs\"]\nmod gone;\n").expect("scratch lib");
    linked_sources(&scratch, vec![lib]);
}

#[test]
fn p1_clean_resolves_dot_and_dotdot_without_touching_the_disk() {
    assert_eq!(
        clean(Path::new("/w/crates/napl/src/../extra/./spawn.rs")),
        PathBuf::from("/w/crates/napl/extra/spawn.rs")
    );
    assert_eq!(clean(Path::new("/w/a/../../b")), PathBuf::from("/b"));
}

#[test]
fn p1_sync_i_shipped_source_holds_no_provider_endpoint_or_credential_variable() {
    let root = workspace_root();
    let files = sync_sources(&root);
    let paths: Vec<String> = files.iter().map(|file| relative(&root, file)).collect();
    for anchor in SYNC_ANCHOR_SOURCES {
        assert!(
            paths.iter().any(|path| path == anchor),
            "P1 (i): the scan of napl-sync reaches {anchor}"
        );
    }
    let findings = source_findings(&root, &files, &allow_entries(&root));
    assert!(
        findings.is_empty(),
        "{}",
        violation(
            "(i)",
            "the shipped source of napl-sync names a provider",
            &findings
        )
    );
}

#[test]
fn p1_sync_ii_client_and_tls_crates_are_in_the_tree_of_napl_sync_only() {
    let exempt = exempt_names(&workspace_root());
    for all_targets in [false, true] {
        let names = crate_names(sync_tree(all_targets));
        for anchor in [SYNC_CRATE, "napl", "napl-store"] {
            assert!(
                names.iter().any(|name| name == anchor),
                "P1 (ii): the tree of napl-sync lists {anchor}, so the listing is the real tree"
            );
        }
        let findings = tree_difference_findings(normal_tree(all_targets), sync_tree(all_targets));
        assert!(
            findings.is_empty(),
            "{}",
            violation(
                "(ii)",
                "the trees of napl and napl-sync do not differ as K-02 states",
                &findings
            )
        );
        let linked = exempt_crates_linked(&names, &exempt);
        assert!(
            linked.is_empty(),
            "{}",
            violation("(ii)", "an exempt crate is linked into napl-sync", &linked)
        );
    }
}

#[test]
fn p1_sync_iii_only_the_keychain_call_starts_a_program() {
    let root = workspace_root();
    let files = sync_sources(&root);
    let mut findings = spawn_findings(&root, &files);
    let keychain = read_text(&root.join(KEYCHAIN_SOURCE));
    findings.extend(
        keychain_findings(&keychain)
            .unwrap_or_else(|error| panic!("{KEYCHAIN_SOURCE}: {error}"))
            .into_iter()
            .map(|finding| format!("{KEYCHAIN_SOURCE}: {finding}")),
    );
    for all_targets in [false, true] {
        findings.extend(spawn_crates_in(&crate_names(sync_tree(all_targets))));
        findings.extend(agent_feature_findings(sync_tree(all_targets)));
    }
    assert!(
        findings.is_empty(),
        "{}",
        violation(
            "(iii)",
            "napl-sync can spawn elsewhere than keychain.rs does",
            &findings
        )
    );
}

#[test]
fn p1_sync_iv_binary_bytes_hold_no_provider_endpoint_or_credential_name() {
    let bytes = fs::read(sync_binary()).expect("the napl-sync binary reads");
    assert!(
        bytes.len() > 1_000_000,
        "P1 (iv): the binary under scan is the napl-sync binary"
    );
    let findings = binary_findings(SYNC_CRATE, &bytes);
    assert!(
        findings.is_empty(),
        "{}",
        violation("(iv)", "the napl-sync binary names a provider", &findings)
    );
}

#[test]
fn p1_sync_iv_help_lists_no_agent_command() {
    let output = Command::new(sync_binary())
        .arg("--help")
        .current_dir(SCRATCH_DIR)
        .output()
        .expect("the napl-sync binary runs");
    assert!(output.status.success(), "napl-sync --help exited non-zero");
    let names = usage_command_names(&output.stdout).unwrap_or_else(|error| panic!("{error}"));
    for command in ["login", "push", "pull"] {
        assert!(
            names.iter().any(|name| name == command),
            "P1 (iv): the help lists {command}"
        );
    }
    assert!(
        !names.iter().any(|name| name == "agent"),
        "P1 (iv) violated: napl-sync --help lists an agent command"
    );
}

#[test]
fn p1_sync_source_scan_reaches_linked_crates_whether_exempt_or_not() {
    let scratch = Path::new(SCRATCH_DIR).join("p1-sync-sources");
    let _ = fs::remove_dir_all(&scratch);
    let packages: Vec<LocalPackage> = [
        ("napl-sync", "let host = \"api.openai.com\";"),
        ("napl-bench", "let key = \"ANTHROPIC_API_KEY\";"),
        ("unlinked", "let host = \"api.anthropic.com\";"),
    ]
    .into_iter()
    .map(|(name, line)| {
        let dir = scratch.join("crates").join(name);
        fs::create_dir_all(dir.join("src")).expect("scratch src dir");
        fs::write(dir.join("src/lib.rs"), format!("fn f() {{ {line} }}\n")).expect("scratch lib");
        LocalPackage {
            name: name.to_string(),
            sources: vec![dir.join("src/lib.rs")],
            dir,
        }
    })
    .collect();
    let linked = ["napl-sync".to_string(), "napl-bench".to_string()];
    let files = linked_package_files(&packages, &linked);
    let findings = source_findings(&scratch, &files, &[]);
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert!(findings[0].starts_with("crates/napl-sync/src/lib.rs:1 names a provider endpoint"));
    assert!(findings[1].starts_with("crates/napl-bench/src/lib.rs:1 names a provider credential"));
}

#[test]
fn p1_sync_tree_check_names_each_way_the_trees_can_fail_to_differ() {
    let napl = "napl v0.1.0|\nhyper v1.0.0|http1,server\nhyper-util v0.1.0|server,service\n";
    let sync = "napl-sync v0.1.0|\nrustls v0.23.0|ring\nhyper v1.0.0|client,http1\n";
    assert!(tree_difference_findings(&parse_tree(napl), &parse_tree(sync)).is_empty());
    for (planted, named) in [
        ("reqwest v0.12.0|", "reqwest"),
        ("rustls-webpki v0.103.0|", "rustls-webpki"),
        ("webpki-roots v1.0.0|", "webpki-roots"),
        ("hyper-tls v0.6.0|", "hyper-tls"),
        ("hyper v1.0.0|client", "hyper has its client feature"),
        (
            "hyper-util v0.1.0|client-legacy",
            "hyper-util has its client-legacy feature",
        ),
        ("napl-sync v0.1.0|", "napl-sync is in the tree of napl"),
    ] {
        let findings = tree_difference_findings(
            &parse_tree(&format!("{napl}{planted}\n")),
            &parse_tree(sync),
        );
        assert_eq!(findings.len(), 1, "{planted}: {findings:?}");
        assert!(findings[0].contains(named), "{planted}: {findings:?}");
    }
    let bare = tree_difference_findings(&parse_tree(napl), &parse_tree("napl-sync v0.1.0|\n"));
    assert_eq!(bare.len(), 1, "{bare:?}");
    assert!(bare[0].contains("do not differ"), "{bare:?}");
}

#[test]
fn p1_sync_tree_check_refuses_the_agent_feature_of_napl() {
    assert_eq!(
        agent_feature_findings(&parse_tree("napl-sync v0.1.0|\nnapl v0.1.0|agent\n")).len(),
        1
    );
    assert!(agent_feature_findings(&parse_tree("napl v0.1.0|default\n")).is_empty());
}

#[test]
fn p1_sync_keychain_check_pins_the_one_place_that_starts_a_program() {
    let import = "use std::process::{Command, Stdio};\n";
    let call = "impl K { fn call(&self) { let _ = Command::new(&self.program).spawn(); } }\n";
    assert_eq!(
        keychain_findings(&format!("{import}{call}")),
        Ok(Vec::new())
    );
    for planted in [
        "fn other() { let _ = Command::new(\"sh\"); }\n",
        "fn call() { let _ = std::process::Command::new(\"sh\"); }\n",
        "fn run() { unsafe { libc::fork(); } }\n",
        "fn run() { unsafe { libc::execv(a, b); } }\n",
        "use std::os::unix::process::CommandExt as _;\n",
        "use std::process::Command as Run;\n",
    ] {
        let findings = keychain_findings(&format!("{import}{call}{planted}"))
            .expect("the planted source parses");
        assert!(!findings.is_empty(), "not flagged: {planted}");
    }
    for moved in [
        format!("{import}fn other() {{ let _ = Command::new(\"sh\"); }}\n"),
        import.to_string(),
    ] {
        let findings = keychain_findings(&moved).expect("the planted source parses");
        assert_eq!(findings.len(), 1, "{moved}: {findings:?}");
    }
}

#[test]
fn p1_sync_binary_that_was_not_built_is_a_failure_that_says_so() {
    let artifact = |name: &str, kind: &str, executable: &str| {
        format!(
            "{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"{name}\",\"kind\":[\"{kind}\"]}},\"executable\":{executable}}}\n"
        )
    };
    let built = artifact("napl-sync", "bin", "\"/t/debug/napl-sync\"");
    assert_eq!(
        built_executable(true, &built, ""),
        Ok(PathBuf::from("/t/debug/napl-sync"))
    );
    let failed = built_executable(false, &built, "error: boom").expect_err("a failed build");
    assert!(failed.contains("was not checked") && failed.contains("error: boom"));
    for messages in [
        String::new(),
        artifact("napl", "bin", "\"/t/debug/napl\""),
        artifact("napl-sync", "lib", "\"/t/debug/libnapl_sync.rlib\""),
        artifact("napl-sync", "bin", "null"),
    ] {
        let missing = built_executable(true, &messages, "").expect_err("no executable");
        assert!(missing.contains("named no executable"), "{missing}");
    }
}

#[test]
fn p1_sync_binary_and_help_checks_fail_on_made_up_input() {
    let findings = binary_findings(SYNC_CRATE, b"\0\0api.anthropic.com\0OPENAI_API_KEY\0");
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert!(findings
        .iter()
        .all(|finding| finding.starts_with("the napl-sync binary holds")));
    assert_eq!(
        usage_command_names(br#"{"usage":["napl-sync push [--dry-run]","napl-sync agent run"]}"#),
        Ok(vec!["push".to_string(), "agent".to_string()])
    );
    for unreadable in [&b"usage: napl-sync"[..], b"{}", br#"{"usage":["agent"]}"#] {
        assert!(usage_command_names(unreadable).is_err());
    }
}
