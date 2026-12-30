//! The `.napl` source model: frontmatter and normalized body.
//!
//! A source file is YAML frontmatter (`module`, `deps`, `targets`, `tests`, and
//! the optional `roots` declaration) followed by a markdown body. The
//! frontmatter grammar is a deliberately small subset: a scalar and a handful of
//! string sequences, in flow or block form, plus a block sequence of mappings
//! for `tests`. Anything else is an error rather than a guess, because a guess
//! would make the dependency graph depend on parser mood.
//!
//! A module declares its kind with `kind:`, and an absent key means `generated`.
//! An `anchored` module names the code it describes with `covers:` globs and a
//! `spec` module describes no code, so neither declares a target, a dependency
//! or a placement. Any module may name the spec sections it satisfies.

use std::collections::BTreeSet;

use napl_store::store_hash::{object_name, ObjectKind};

use crate::error::{error, OutcomeCode, Result};
use crate::kinds::ModuleKind;

/// The file extension discovery looks for.
pub const SOURCE_EXTENSION: &str = "napl";

/// Largest source file discovery will accept, in bytes.
pub const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;

/// The smallest prompt this reader accepts, complete and valid: both frontmatter
/// fences, the three required keys, and one body line.
///
/// It lives here, beside the reader that judges it, because two commands teach
/// with it and neither may drift from the grammar: `napl init` puts it in the
/// success payload's next steps, and the missing-fence finding of `napl check`
/// embeds it inline, so the first error a cold user sees carries the whole
/// grammar they were missing. The module name is a placeholder the writer
/// replaces; every other byte is the shape.
///
/// The frontmatter declares `roots` naming its own module, so the very first
/// workspace is lint-ready: reachability analysis refuses without a roots
/// declaration, and a minimal prompt that omits one hands the cold user a
/// workspace that fails the first lint they run. Declaring it here turns lint's
/// prerequisite into a reminder they have already met rather than a first
/// encounter with a concept nothing introduced.
pub const MINIMAL_PROMPT: &str = "---\nmodule: example\ndeps: []\nroots: [example]\ntargets: [rust]\n---\nOne sentence of specification prose.\n";

/// One parsed `.napl` source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceModule {
    /// Declared module name; also the placement directory for built-in targets.
    pub module: String,
    /// Workspace-relative canonical path of the source file.
    pub path: String,
    /// The declared kind, `generated` when the frontmatter names none.
    pub kind: ModuleKind,
    /// The code globs an anchored module covers, sorted and deduplicated.
    pub covers: Vec<String>,
    /// The spec sections the module satisfies, each `module#anchor`, sorted and
    /// deduplicated.
    pub satisfies: Vec<String>,
    /// Declared direct dependencies, sorted and deduplicated.
    pub deps: Vec<String>,
    /// Declared targets, sorted and deduplicated.
    pub targets: Vec<String>,
    /// Declared test names, sorted and deduplicated.
    pub tests: Vec<String>,
    /// The frontmatter `tests:` cases in declared order, each a canonical JSON
    /// object `{name, given, expect}` (an omitted `given`/`expect` is `null`).
    /// These have no body position; they join the body directive cases in the
    /// module's case set until migrated into `::: test` blocks.
    pub frontmatter_cases: Vec<serde_json::Value>,
    /// The declared reachability roots, present only where the file declares
    /// them. `None` is what makes the unreachable-module analysis refuse.
    pub roots: Option<Vec<String>>,
    /// The semantic body: the normalized body with every docs fence removed.
    /// This is the byte string inputKey, attribution prompt hashes, and every
    /// freshness derivation consume, and the coordinate system attribution
    /// endpoints name.
    pub normalized_body: String,
    /// The normalized body as written, docs fences included. Docs payload
    /// coordinates are lines of this body and of nothing else.
    pub physical_body: String,
    /// Blob hash of the normalized body.
    pub normalized_source_hash: String,
    /// The top-level docs fences of the body in physical order.
    pub docs: Vec<crate::directive::DocsFence>,
    /// The module preamble: the first docs fence, when it stands before the
    /// module's first heading. Its attributes may carry `title` and
    /// `description`.
    pub preamble: Option<crate::directive::DocsFence>,
    /// The `::: test` directive cases extracted from the normalized body, in
    /// body order. A malformed directive block is a parse error, so a source
    /// that parses always carries a well-formed case set.
    pub directive_cases: Vec<crate::directive::DirectiveCase>,
}

/// Normalize a body for hashing: LF line endings, no trailing blanks, one final
/// newline. The normalization is what makes a source hash independent of the
/// editor that last touched the file.
pub fn normalize_body(raw: &str) -> String {
    let unified = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = unified
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Validate a name in any position the parser reads one: the `module`
/// frontmatter value, a `deps` entry, or a declared root.
///
/// A name is any non-empty single-line scalar. No character class, case, or
/// identifier shape is required, so `todo-app` and a non-ascii name are as legal
/// as `todo_app`. The empty string is the only rejection; a line break cannot
/// reach here through the line-oriented frontmatter grammar, and is refused
/// explicitly so the rule holds for every caller.
pub fn check_module_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(error(OutcomeCode::MappingIntegrity, "module name is empty"));
    }
    if name.contains('\n') || name.contains('\r') {
        return Err(error(
            OutcomeCode::MappingIntegrity,
            format!("module name {name:?} spans more than one line"),
        ));
    }
    Ok(())
}

/// The most characters a module name or a hand-written anchor may hold.
pub const MAX_NAME_CHARS: usize = 100;

const MODULE_NAME_RULE: &str =
    "a module name is 1 to 100 characters, each a letter or digit, -, _ or ., and is not . or ..";
const ANCHOR_RULE: &str =
    "an anchor written as {#id} is 1 to 100 ASCII letters, digits, -, _, / and .";

/// Whether a prompt may be recorded under this module name.
///
/// The reader still takes any one-line name, so that what an older napl recorded
/// stays readable; this rule is asked where a prompt would be recorded.
pub fn is_module_name(name: &str) -> bool {
    (1..=MAX_NAME_CHARS).contains(&name.chars().count())
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|one| one.is_alphanumeric() || matches!(one, '-' | '_' | '.'))
}

/// Whether `{#anchor}` on a heading sets that anchor.
pub fn is_anchor_name(anchor: &str) -> bool {
    (1..=MAX_NAME_CHARS).contains(&anchor.len())
        && anchor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'/' | b'.'))
}

/// One name of a prompt that breaks the rule for names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameFault {
    pub line: u32,
    pub rule: &'static str,
    pub detail: String,
}

/// Every module name and hand-written anchor of a prompt that breaks its rule,
/// each with its file line.
pub fn name_faults(text: &str) -> Vec<NameFault> {
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut faults = frontmatter_name_faults(&unified);
    faults.extend(anchor_name_faults(&unified));
    faults
}

/// A `{#...}` that sets no anchor stays in its heading's title, which is where
/// the outline leaves it to be found.
fn anchor_name_faults(unified: &str) -> Vec<NameFault> {
    crate::amend::outline(unified)
        .sections
        .iter()
        .filter(|section| section.level > 0 && !section.explicit)
        .filter_map(|section| {
            let (_, tail) = section.title.rsplit_once("{#")?;
            let anchor = tail.strip_suffix('}')?.trim();
            let line = unified[..section.start].matches('\n').count() as u32 + 1;
            (!anchor.is_empty()).then(|| NameFault {
                line,
                rule: "anchor-grammar",
                detail: format!("the heading anchor {anchor:?} breaks the rule: {ANCHOR_RULE}"),
            })
        })
        .collect()
}

fn frontmatter_name_faults(unified: &str) -> Vec<NameFault> {
    let Some(rest) = unified.strip_prefix("---\n") else {
        return Vec::new();
    };
    let Some(front) = find_fence(rest).map(|fence| &rest[..fence.0]) else {
        return Vec::new();
    };
    let Ok(fields) = parse_frontmatter(front) else {
        return Vec::new();
    };
    let lines: Vec<&str> = front.split('\n').collect();
    let line_of = |key: &str, name: &str| {
        let from = lines
            .iter()
            .position(|line| line.starts_with(key))
            .unwrap_or(0);
        let found = lines[from..].iter().position(|line| line.contains(name));
        (from + found.unwrap_or(0) + 2) as u32
    };
    let named = fields.module.iter().map(|name| ("module:", name));
    let deps = fields.deps.iter().map(|name| ("deps:", name));
    let roots = fields.roots.iter().flatten().map(|name| ("roots:", name));
    named
        .chain(deps)
        .chain(roots)
        .filter(|(_, name)| !is_module_name(name))
        .map(|(key, name)| NameFault {
            line: line_of(key, name),
            rule: "module-name-grammar",
            detail: format!("the `{key}` value {name:?} breaks the rule: {MODULE_NAME_RULE}"),
        })
        .collect()
}

/// Refuse to record a prompt whose names break the rule.
pub fn check_names(path: &str, text: &str) -> Result<()> {
    let faults = name_faults(text);
    if faults.is_empty() {
        return Ok(());
    }
    let said: Vec<String> = faults
        .iter()
        .map(|fault| format!("{path}:{}: {}", fault.line, fault.detail))
        .collect();
    let findings: Vec<serde_json::Value> = faults
        .iter()
        .map(|fault| {
            serde_json::json!({
                "detail": fault.detail,
                "file": path,
                "line": fault.line,
                "rule": fault.rule,
            })
        })
        .collect();
    Err(crate::error::error_with(
        OutcomeCode::MappingIntegrity,
        said.join("; "),
        serde_json::json!({ "findings": findings }),
    ))
}

/// The semantic body of a prompt's bytes: the fence split and nothing else.
///
/// A committed prompt is history. Its bytes were judged by the door that recorded
/// them, and the door moves: an example language is renamed, an attribute is
/// retired. Asking what a recorded prompt's semantic body is must never re-run
/// those judgments, or a grammar that tightened today would make yesterday's
/// record unreadable and every docs edit against it refuse. The split is a pure
/// fact about the bytes, so it is all this reads.
pub fn semantic_body(path: &str, text: &str) -> Result<String> {
    let reject = |why: String| error(OutcomeCode::MappingIntegrity, format!("{path}: {why}"));
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let rest = unified
        .strip_prefix("---\n")
        .ok_or_else(|| reject("missing opening frontmatter fence".into()))?;
    let fence =
        find_fence(rest).ok_or_else(|| reject("missing closing frontmatter fence".into()))?;
    let physical = normalize_body(&rest[fence.1..]);
    let split = crate::directive::split_docs(&physical).map_err(|err| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("{path}: {}", err.detail),
        )
    })?;
    Ok(split.semantic)
}

/// Parse one `.napl` file already read into memory.
pub fn parse_source(path: &str, text: &str) -> Result<SourceModule> {
    let reject = |why: String| error(OutcomeCode::MappingIntegrity, format!("{path}: {why}"));
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let rest = unified
        .strip_prefix("---\n")
        .ok_or_else(|| reject("missing opening frontmatter fence".into()))?;
    let fence =
        find_fence(rest).ok_or_else(|| reject("missing closing frontmatter fence".into()))?;
    let front = &rest[..fence.0];
    let body = &rest[fence.1..];

    let fields = parse_frontmatter(front).map_err(reject)?;
    let module = fields
        .module
        .ok_or_else(|| reject("frontmatter has no `module:` key".into()))?;
    check_module_name(&module)?;

    let deps = sorted_unique(fields.deps);
    let targets = sorted_unique(fields.targets);
    let tests = sorted_unique(fields.tests);
    let roots = fields.roots.map(sorted_unique);
    let kind = fields.kind.unwrap_or(ModuleKind::Generated);
    let covers = sorted_unique(fields.covers);
    let satisfies = sorted_unique(fields.satisfies);
    check_kind(kind, &targets, &deps, &covers).map_err(reject)?;
    for reference in &satisfies {
        check_satisfies(reference).map_err(reject)?;
    }
    for dep in &deps {
        check_module_name(dep)?;
        if *dep == module {
            return Err(reject(format!("module {module:?} depends on itself")));
        }
    }
    if let Some(roots) = &roots {
        for root in roots {
            check_module_name(root)?;
        }
    }

    let physical_body = normalize_body(body);
    let split = crate::directive::split_docs(&physical_body).map_err(|err| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("{path}: {}", err.detail),
        )
    })?;
    for fence in &split.docs {
        if fence.directive == "example" {
            validate_example(path, fence)?;
        }
        if fence.directive == "docs" {
            validate_no_attributes(path, fence)?;
        }
    }
    let preamble = split
        .docs
        .first()
        .filter(|fence| fence.line_start < first_heading(&physical_body))
        .cloned();
    let directive_cases = crate::directive::extract_from_split(&split, &tests).map_err(|err| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("{path}: {}", err.detail),
        )
    })?;
    let normalized_body = split.semantic;
    let normalized_source_hash = object_name(ObjectKind::Blob, normalized_body.as_bytes());
    let frontmatter_cases: Vec<serde_json::Value> = fields
        .front_cases
        .iter()
        .map(|(name, given, expect)| {
            serde_json::json!({
                "expect": expect.clone().unwrap_or(serde_json::Value::Null),
                "given": given.clone().unwrap_or(serde_json::Value::Null),
                "name": name,
            })
        })
        .collect();
    Ok(SourceModule {
        module,
        path: path.to_string(),
        kind,
        covers,
        satisfies,
        deps,
        targets,
        tests,
        frontmatter_cases,
        roots,
        normalized_body,
        physical_body,
        normalized_source_hash,
        docs: split.docs,
        preamble,
        directive_cases,
    })
}

/// The kind and the covers globs a prompt's frontmatter declares, read without
/// judging the body, so a caller can route a prompt by kind before the door
/// judges it.
pub fn declared_kind(text: &str) -> Result<(ModuleKind, Vec<String>)> {
    let front = frontmatter_text("the prompt", text)?;
    let fields = parse_frontmatter(&front)
        .map_err(|why| error(OutcomeCode::MappingIntegrity, format!("the prompt: {why}")))?;
    Ok((
        fields.kind.unwrap_or(ModuleKind::Generated),
        sorted_unique(fields.covers),
    ))
}

/// Hold a module's frontmatter to its kind.
///
/// A key that would do nothing is refused rather than ignored: a target on an
/// anchored module or a glob on a generated one is a misunderstanding the author
/// can only repair by being told.
fn check_kind(
    kind: ModuleKind,
    targets: &[String],
    deps: &[String],
    covers: &[String],
) -> std::result::Result<(), String> {
    if kind == ModuleKind::Generated {
        if targets.is_empty() {
            return Err("frontmatter declares no targets".into());
        }
        if !covers.is_empty() {
            return Err("`covers:` belongs to an anchored module, and this module is generated; add `kind: anchored` or drop the key".into());
        }
        return Ok(());
    }
    let name = kind.as_str();
    if !targets.is_empty() {
        return Err(format!(
            "`targets:` belongs to a generated module, and napl generates nothing for a module of `kind: {name}`; drop the key"
        ));
    }
    if !deps.is_empty() {
        return Err(format!(
            "`deps:` names generated surfaces, and a module of `kind: {name}` reads none; drop the key, or name spec sections with `satisfies:`"
        ));
    }
    match kind {
        ModuleKind::Anchored if covers.is_empty() => Err(
            "an anchored module declares no `covers:` globs, so it describes no code; name them, as in covers: [\"app/**\"]"
                .into(),
        ),
        ModuleKind::Spec if !covers.is_empty() => Err(
            "`covers:` belongs to an anchored module, and a spec module describes no code; drop the key".into(),
        ),
        _ => covers.iter().try_for_each(|glob| check_glob(glob)),
    }
}

/// Validate one covers glob: workspace-relative, `/`-separated, no relative
/// segment, and `**` only as a whole segment.
fn check_glob(glob: &str) -> std::result::Result<(), String> {
    let refuse = |why: &str| Err(format!("the `covers:` glob {glob:?} {why}"));
    if glob.starts_with('/') || glob.contains('\\') {
        return refuse("is not a workspace-relative path separated by `/`");
    }
    for segment in glob.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return refuse("has an empty or relative segment");
        }
        if segment.contains("**") && segment != "**" {
            return refuse("spells `**` inside a segment; `**` stands alone between slashes");
        }
    }
    Ok(())
}

fn check_satisfies(reference: &str) -> std::result::Result<(), String> {
    match reference.split_once('#') {
        Some((module, anchor)) if !module.is_empty() && !anchor.is_empty() => Ok(()),
        _ => Err(format!(
            "the `satisfies:` entry {reference:?} is not `module#anchor`, a spec module and one of its section anchors"
        )),
    }
}

/// The frontmatter region of a prompt file, line endings unified, fences
/// excluded.
///
/// It lives beside the reader that parses it so the two can never disagree about
/// where the frontmatter ends. A docs edit is judged against it: `deps`, `targets`,
/// `roots` and `tests` all feed identities the module is keyed on, so prose moving
/// while the frontmatter holds still is the whole question a docs record asks.
pub fn frontmatter_text(path: &str, text: &str) -> Result<String> {
    let reject = |why: String| error(OutcomeCode::MappingIntegrity, format!("{path}: {why}"));
    let unified = text.replace("\r\n", "\n").replace('\r', "\n");
    let rest = unified
        .strip_prefix("---\n")
        .ok_or_else(|| reject("missing opening frontmatter fence".into()))?;
    let fence =
        find_fence(rest).ok_or_else(|| reject("missing closing frontmatter fence".into()))?;
    Ok(rest[..fence.0].to_string())
}

/// The physical body line of the module's first heading, or one past the body
/// when it has none. A docs fence standing before it is the module preamble.
fn first_heading(body: &str) -> u32 {
    for (index, line) in body.lines().enumerate() {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
            return (index + 1) as u32;
        }
    }
    body.lines().count() as u32 + 1
}

/// Prove a docs fence carries no attributes, naming the first one it does.
///
/// A docs fence's markdown already says everything about it a renderer needs: its
/// first heading is the display title and the first paragraph after that heading
/// is the description. Metadata spelled outside the prose would be a second way to
/// say what the markdown already says, so the docs fence accepts no attributes at
/// all. This is a door judgment, not a splitting fact: bytes recorded when the
/// attributes were legal still split into the prose they always carried.
fn validate_no_attributes(path: &str, fence: &crate::directive::DocsFence) -> Result<()> {
    let Some(named) = fence
        .attrs
        .as_object()
        .and_then(|attrs| attrs.keys().next())
    else {
        return Ok(());
    };
    Err(error(
        OutcomeCode::MappingIntegrity,
        format!(
            "{path}: body line {}: the docs fence carries the attribute {named:?}; a docs fence accepts no attributes, and its title and description come from its own markdown",
            fence.line_start
        ),
    ))
}

/// What an example body is, and therefore which validator judges it.
///
/// A validated vocabulary with an unvalidated discriminator would let examples
/// rot behind a typo, so the set is closed: `napl` is prompt source and `cli` is
/// command invocations, and nothing else is a language the toolchain knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExampleLang {
    Napl,
    Cli,
}

/// The known spellings of the `lang` attribute, named in every refusal so a typo
/// reads as a typo.
const EXAMPLE_LANGS: [&str; 2] = ["napl", "cli"];

/// The validator an example fence's `lang` attribute selects, or `None` when the
/// fence carries no `lang` and the body is judged by inspection as before.
fn example_lang(path: &str, fence: &crate::directive::DocsFence) -> Result<Option<ExampleLang>> {
    let Some(named) = fence.attrs.get("lang").and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    match named {
        "napl" => Ok(Some(ExampleLang::Napl)),
        "cli" => Ok(Some(ExampleLang::Cli)),
        other => Err(error(
            OutcomeCode::MappingIntegrity,
            format!(
                "{path}: body line {}: the example fence carries lang={other:?}, which the language does not know; the example languages are {}",
                fence.line_start,
                EXAMPLE_LANGS
                    .iter()
                    .map(|name| format!("{name:?}"))
                    .collect::<Vec<String>>()
                    .join(" and ")
            ),
        )),
    }
}

/// Prove an example fence cannot rot: napl source blocks in it must parse, and
/// CLI invocations in it must parse under the live command grammar. The refusal
/// names the physical body line of the block that failed.
///
/// A `lang` attribute names what the body is, and it covers only content that
/// carries no annotation of its own: a fenced code block keeps the validator its
/// own info string names, so a `lang` can never switch off a validation the block
/// already asked for. A fence that names its language and carries no code block is
/// judged whole, because the body is then the block.
fn validate_example(path: &str, fence: &crate::directive::DocsFence) -> Result<()> {
    let declared = example_lang(path, fence)?;
    let reject = |line: u32, why: String| {
        error(
            OutcomeCode::MappingIntegrity,
            format!("{path}: body line {line}: {why}"),
        )
    };
    let mut open: Option<(char, usize, String, u32)> = None;
    let mut block: Vec<String> = Vec::new();
    let mut judged_a_block = false;
    for (index, raw) in fence.body.lines().enumerate() {
        let line = fence.line_start + 1 + index as u32;
        let indent = raw.chars().take_while(|c| *c == ' ').count();
        let text = &raw[indent.min(raw.len())..];
        let fence_char = text.chars().next().filter(|c| *c == '`' || *c == '~');
        let run = fence_char
            .map(|c| text.chars().take_while(|ch| *ch == c).count())
            .unwrap_or(0);
        match &open {
            Some((open_char, open_len, info, start)) => {
                if fence_char == Some(*open_char)
                    && run >= *open_len
                    && text[run..].trim().is_empty()
                {
                    let lang = block_validator(declared, info);
                    validate_block(lang, &block).map_err(|why| reject(*start, why))?;
                    judged_a_block = true;
                    block.clear();
                    open = None;
                } else {
                    block.push(raw.to_string());
                }
            }
            None => {
                if run >= 3 {
                    let info = text[run..].trim().to_string();
                    open = Some((
                        fence_char.expect("a run of three implies a fence character"),
                        run,
                        info,
                        line,
                    ));
                }
            }
        }
    }
    if let Some((_, _, info, start)) = open {
        let lang = block_validator(declared, &info);
        validate_block(lang, &block).map_err(|why| reject(start, why))?;
        judged_a_block = true;
    }
    if !judged_a_block && declared.is_some() {
        let body: Vec<String> = fence.body.lines().map(str::to_string).collect();
        validate_block(declared, &body).map_err(|why| reject(fence.line_start, why))?;
    }
    Ok(())
}

/// The validator that judges one code block inside an example fence.
///
/// A block that annotates itself keeps the validator its own info string names,
/// whatever the fence declared: a `lang` selects a validator for content that has
/// not chosen one, and can never switch off a validation a block already asked
/// for. A block naming a language the toolchain does not judge keeps that answer
/// too, which is no judgment. Only an unannotated block defers to the declared
/// `lang`, and without one it keeps the historical default of a CLI transcript.
fn block_validator(declared: Option<ExampleLang>, info: &str) -> Option<ExampleLang> {
    match info.split_whitespace().next().unwrap_or("") {
        "" => declared.or(Some(ExampleLang::Cli)),
        "napl" => Some(ExampleLang::Napl),
        "sh" | "shell" | "bash" | "console" | "zsh" => Some(ExampleLang::Cli),
        _ => None,
    }
}

/// Judge one block of an example fence. A napl block is a prompt and must parse;
/// a CLI block's `napl` lines must parse under the command grammar; a block in
/// any other language is carried without judgment.
fn validate_block(lang: Option<ExampleLang>, block: &[String]) -> std::result::Result<(), String> {
    match lang {
        Some(ExampleLang::Napl) => {
            let mut text = block.join("\n");
            text.push('\n');
            parse_source("example", &text).map(|_| ()).map_err(|err| {
                format!("the napl example block does not pass check: {}", err.detail)
            })
        }
        Some(ExampleLang::Cli) => {
            for raw in block {
                let line = raw.trim().trim_start_matches("$ ").trim();
                if !line.starts_with("napl ") && line != "napl" {
                    continue;
                }
                crate::cli::check_invocation(line).map_err(|why| {
                    format!("the example invocation {line:?} does not parse under the command grammar: {why}")
                })?;
            }
            Ok(())
        }
        None => Ok(()),
    }
}

/// Rewrite a source file's `deps:` declaration in place.
///
/// The edit is line-preserving by construction: it replaces the value of the
/// existing `deps:` line and never deletes a line, which is exactly the
/// mapping-safe class `napl lint --fix` is allowed to apply.
pub fn rewrite_deps(text: &str, deps: &[String]) -> Result<String> {
    let mut sorted: Vec<String> = deps.to_vec();
    sorted.sort();
    sorted.dedup();
    let rendered = format!("deps: [{}]", sorted.join(", "));
    let mut out: Vec<String> = Vec::new();
    let mut replaced = false;
    let mut in_front = false;
    let mut fences = 0usize;
    for line in text.split('\n') {
        if line == "---" {
            fences += 1;
            in_front = fences == 1;
            out.push(line.to_string());
            continue;
        }
        if in_front && line.starts_with("deps:") {
            out.push(rendered.clone());
            replaced = true;
            continue;
        }
        out.push(line.to_string());
    }
    if !replaced {
        return Err(error(
            OutcomeCode::MappingIntegrity,
            "source has no `deps:` line to rewrite",
        ));
    }
    Ok(out.join("\n"))
}

struct Frontmatter {
    module: Option<String>,
    kind: Option<ModuleKind>,
    covers: Vec<String>,
    satisfies: Vec<String>,
    deps: Vec<String>,
    targets: Vec<String>,
    tests: Vec<String>,
    roots: Option<Vec<String>>,
    front_cases: Vec<(String, Option<serde_json::Value>, Option<serde_json::Value>)>,
}

fn find_fence(rest: &str) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.strip_suffix('\n').unwrap_or(line);
        if trimmed == "---" {
            return Some((offset, offset + line.len()));
        }
        offset += line.len();
    }
    None
}

fn parse_frontmatter(front: &str) -> std::result::Result<Frontmatter, String> {
    let mut out = Frontmatter {
        module: None,
        kind: None,
        covers: Vec::new(),
        satisfies: Vec::new(),
        deps: Vec::new(),
        targets: Vec::new(),
        tests: Vec::new(),
        roots: None,
        front_cases: Vec::new(),
    };
    let mut current: Option<&'static str> = None;
    for raw in front.split('\n') {
        if raw.trim().is_empty() {
            continue;
        }
        if let Some(item) = raw.strip_prefix("  - ") {
            let key = current.ok_or_else(|| format!("stray list item {raw:?}"))?;
            let value = match item.trim().strip_prefix("name:") {
                Some(name) if key == "tests" => parse_item(name.trim())?,
                _ => parse_item(item.trim())?,
            };
            if key == "tests" {
                out.front_cases.push((value.clone(), None, None));
            }
            push_field(&mut out, key, value);
            continue;
        }
        if raw.starts_with(' ') {
            if current == Some("tests") {
                if let Some((key, value)) = raw.trim().split_once(':') {
                    if let Some(case) = out.front_cases.last_mut() {
                        let parsed = crate::directive::parse_inline_value(value);
                        match key.trim() {
                            "given" => case.1 = parsed,
                            "expect" => case.2 = parsed,
                            _ => {}
                        }
                    }
                }
                continue;
            }
            return Err(format!("unexpected indentation in {raw:?}"));
        }
        let (key, value) = raw
            .split_once(':')
            .ok_or_else(|| format!("frontmatter line {raw:?} is not `key: value`"))?;
        let value = value.trim();
        match key {
            "module" => {
                if out.module.is_some() {
                    return Err("duplicate `module:` key".into());
                }
                out.module = Some(
                    parse_item(value)
                        .map_err(|why| format!("the `module:` value is not a name: {why}"))?,
                );
                current = None;
            }
            "kind" => {
                if out.kind.is_some() {
                    return Err("duplicate `kind:` key".into());
                }
                let named = parse_item(value)
                    .map_err(|why| format!("the `kind:` value is not a kind: {why}"))?;
                out.kind = Some(ModuleKind::from_name(&named).ok_or_else(|| {
                    format!("the `kind:` value {named:?} is not a kind; the kinds are generated, anchored and spec")
                })?);
                current = None;
            }
            "deps" | "targets" | "tests" | "roots" | "covers" | "satisfies" => {
                let field: &'static str = match key {
                    "deps" => "deps",
                    "targets" => "targets",
                    "roots" => "roots",
                    "covers" => "covers",
                    "satisfies" => "satisfies",
                    _ => "tests",
                };
                if field == "roots" && out.roots.is_none() {
                    out.roots = Some(Vec::new());
                }
                if value.is_empty() {
                    current = Some(field);
                } else {
                    for item in parse_flow_sequence(value)? {
                        push_field(&mut out, field, item);
                    }
                    current = None;
                }
            }
            other => return Err(format!("unknown frontmatter key {other:?}")),
        }
    }
    Ok(out)
}

fn push_field(out: &mut Frontmatter, key: &str, value: String) {
    match key {
        "deps" => out.deps.push(value),
        "targets" => out.targets.push(value),
        "covers" => out.covers.push(value),
        "satisfies" => out.satisfies.push(value),
        "roots" => out.roots.get_or_insert_with(Vec::new).push(value),
        _ => out.tests.push(value),
    }
}

fn parse_flow_sequence(value: &str) -> std::result::Result<Vec<String>, String> {
    let inner = value
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .ok_or_else(|| format!("expected a flow sequence, found {value:?}"))?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|item| parse_item(item.trim()))
        .collect()
}

fn parse_item(item: &str) -> std::result::Result<String, String> {
    if item.is_empty() {
        return Err("empty scalar".into());
    }
    let quoted = item.len() >= 2
        && ((item.starts_with('"') && item.ends_with('"'))
            || (item.starts_with('\'') && item.ends_with('\'')));
    let unquoted = if quoted {
        &item[1..item.len() - 1]
    } else {
        item
    };
    if unquoted.is_empty() {
        return Err("empty scalar".into());
    }
    Ok(unquoted.to_string())
}

fn sorted_unique(values: Vec<String>) -> Vec<String> {
    let set: BTreeSet<String> = values.into_iter().collect();
    set.into_iter().collect()
}
