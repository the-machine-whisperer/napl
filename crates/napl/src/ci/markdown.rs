use std::collections::BTreeMap;

use serde_json::Value;

use super::intent::Unchanged;

pub const MARKER: &str = "<!-- napl:intent-diff -->";
const MAX_COMMENT: usize = 60_000;
const MAX_SPAN: usize = 600;
const CUT: &str = "\nThe comment is cut at the size limit; the check's JSON holds everything.\n";

fn hidden(ch: char) -> bool {
    matches!(ch, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

fn code(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .filter(|ch| !hidden(*ch))
        .collect();
    let mut shown: String = flat.split_whitespace().collect::<Vec<&str>>().join(" ");
    if shown.chars().count() > MAX_SPAN {
        shown = shown.chars().take(MAX_SPAN).collect::<String>() + "...";
    }
    if shown.is_empty() {
        return "` `".to_string();
    }
    let longest = shown.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    if shown.starts_with('`') || shown.ends_with('`') {
        format!("{fence} {shown} {fence}")
    } else {
        format!("{fence}{shown}{fence}")
    }
}

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn entries<'a>(body: &'a Value, key: &str) -> &'a [Value] {
    body[key].as_array().map_or(&[], Vec::as_slice)
}

fn section(lines: &mut Vec<String>, title: &str, listed: Vec<String>) {
    if !listed.is_empty() {
        lines.push(String::new());
        lines.push(format!("### {title}"));
        lines.extend(listed);
    }
}

fn modules(body: &Value) -> BTreeMap<String, Vec<String>> {
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut note = |entry: &Value, line: String| {
        found
            .entry(text_of(&entry["module"]).to_string())
            .or_default()
            .push(line);
    };
    for entry in entries(body, "sentencesAdded") {
        note(
            entry,
            format!("- added: {}", code(text_of(&entry["sentence"]))),
        );
    }
    for entry in entries(body, "sentencesChanged") {
        note(
            entry,
            format!(
                "- changed from {} to {}",
                code(text_of(&entry["before"])),
                code(text_of(&entry["after"]))
            ),
        );
    }
    for entry in entries(body, "sentencesRemoved") {
        note(
            entry,
            format!("- removed: {}", code(text_of(&entry["sentence"]))),
        );
    }
    found
}

fn hunk_line(entry: &Value) -> String {
    let lines = match (entry["lines"][0].as_u64(), entry["lines"][1].as_u64()) {
        (Some(first), Some(last)) if first == last => format!(" line {first}"),
        (Some(first), Some(last)) => format!(" lines {first} to {last}"),
        _ => String::new(),
    };
    let removed = entry["deleted"]
        .as_u64()
        .map_or_else(String::new, |count| format!(", {count} removed"));
    let proposal = entry["proposal"]
        .as_str()
        .map_or_else(String::new, |id| format!(", proposal {}", code(id)));
    format!(
        "- {}{lines}{removed} (module {}{proposal})",
        code(text_of(&entry["path"])),
        code(text_of(&entry["module"]))
    )
}

fn code_sections(lines: &mut Vec<String>, body: &Value, unchanged: &Unchanged) {
    let hunks = entries(body, "uncoveredHunks");
    let listed = |wanted: fn(&Value) -> bool| -> Vec<String> {
        hunks
            .iter()
            .enumerate()
            .filter(|(at, hunk)| !unchanged.contains_key(at) && wanted(hunk))
            .map(|(_, hunk)| hunk_line(hunk))
            .collect()
    };
    section(
        lines,
        "Unexplained code",
        listed(|hunk| hunk.get("proposal").is_none()),
    );
    section(
        lines,
        "Code said to change no requirement",
        unchanged
            .iter()
            .filter_map(|(at, sentences)| {
                let line = hunk_line(hunks.get(*at)?);
                let said: Vec<String> = sentences.iter().map(|sentence| code(sentence)).collect();
                Some(if said.is_empty() {
                    line
                } else {
                    format!("{line}: {}", said.join(" "))
                })
            })
            .collect(),
    );
    section(
        lines,
        "Code a waiting proposal claims",
        listed(|hunk| hunk.get("proposal").is_some()),
    );
    section(
        lines,
        "Code outside every `covers`",
        entries(body, "outsideCovers")
            .iter()
            .map(|path| format!("- {}", code(text_of(path))))
            .collect(),
    );
}

fn clipped(lines: Vec<String>) -> String {
    let mut out = String::new();
    for line in lines {
        if out.len() + line.len() + 1 > MAX_COMMENT - CUT.len() {
            out.push_str(CUT);
            return out;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn summary(body: &Value, compared: bool) -> Vec<String> {
    let count = |key: &str| entries(body, key).len();
    let (added, changed, removed) = (
        count("sentencesAdded"),
        count("sentencesChanged"),
        count("sentencesRemoved"),
    );
    let edited = entries(body, "unexplainedSpecs");
    let new = entries(body, "newSpecs");
    let mut said = Vec::new();
    if added + changed + removed > 0 {
        said.push(format!(
            "Spec sentences: {added} added, {changed} changed, {removed} removed."
        ));
    } else if compared && edited.is_empty() && new.is_empty() {
        said.push("No sentence of the spec changed.".to_string());
    }
    if !compared {
        said.push("The prompt files could not be compared with the spec history.".to_string());
    }
    for (files, done) in [
        (edited, "was changed or deleted"),
        (new, "is new and was added"),
    ] {
        said.extend(files.iter().map(|entry| {
            let file = entry["path"]
                .as_str()
                .map_or_else(String::new, |path| format!(" {}", code(path)));
            format!(
                "**The prompt file{file} of module {} {done} without a proposal or a landing.**",
                code(text_of(&entry["module"]))
            )
        }));
    }
    said
}

pub fn render(body: &Value, unchanged: &Unchanged, compared: bool) -> String {
    let mut lines = vec![MARKER.to_string(), "## napl intent diff".to_string()];
    for said in summary(body, compared) {
        lines.push(String::new());
        lines.push(said);
    }
    if body["policyChanged"] == true {
        lines.push(String::new());
        lines.push("**The policy file changes in this pull request.**".to_string());
    }
    for warning in entries(body, "warnings") {
        lines.push(String::new());
        lines.push(format!("**Warning:** {}", text_of(&warning["detail"])));
    }
    for (module, listed) in modules(body) {
        section(&mut lines, &code(&module), listed);
    }
    code_sections(&mut lines, body, unchanged);
    section(
        &mut lines,
        "Proposals waiting",
        entries(body, "pendingProposals")
            .iter()
            .map(|entry| {
                format!(
                    "- {} on {}: {}",
                    code(text_of(&entry["id"])),
                    code(text_of(&entry["module"])),
                    text_of(&entry["state"])
                )
            })
            .collect(),
    );
    section(
        &mut lines,
        "Prompts behind this change",
        entries(body, "promptRefs")
            .iter()
            .map(|entry| {
                let harness = entry["harness"]
                    .as_str()
                    .map_or_else(String::new, |harness| format!(" ({})", code(harness)));
                format!("- {}{harness}", code(text_of(&entry["id"])))
            })
            .collect(),
    );
    clipped(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn untrusted_text_stays_inside_one_code_span() {
        let body = json!({
            "sentencesAdded": [{"module": "m", "sentence": "x ``` <!-- @everyone\n# h `` y`"}],
            "sentencesChanged": [],
            "sentencesRemoved": [],
            "pendingProposals": [],
            "promptRefs": [],
        });
        let out = render(&body, &Unchanged::new(), true);
        assert!(out.starts_with(MARKER));
        assert!(
            out.contains("- added: ```` x ``` <!-- @everyone # h `` y` ````"),
            "{out}"
        );
        assert_eq!(out.matches('\n').count(), out.lines().count());
    }

    #[test]
    fn a_hunk_that_removed_lines_says_how_many() {
        let body = json!({
            "uncoveredHunks": [{"module": "m", "path": "a.py", "lines": [4, 4], "deleted": 2}],
        });
        let out = render(&body, &Unchanged::new(), true);
        assert!(
            out.contains("- `a.py` line 4, 2 removed (module `m`)"),
            "{out}"
        );
    }
}
