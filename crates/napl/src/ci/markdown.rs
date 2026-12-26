use std::collections::BTreeMap;

use serde_json::Value;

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
    format!(
        "- {}{lines} (module {})",
        code(text_of(&entry["path"])),
        code(text_of(&entry["module"]))
    )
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

pub fn render(body: &Value) -> String {
    let count = |key: &str| entries(body, key).len();
    let (added, changed, removed) = (
        count("sentencesAdded"),
        count("sentencesChanged"),
        count("sentencesRemoved"),
    );
    let mut lines = vec![
        MARKER.to_string(),
        "## napl intent diff".to_string(),
        String::new(),
    ];
    lines.push(if added + changed + removed == 0 {
        "No sentence of the spec changed.".to_string()
    } else {
        format!("Spec sentences: {added} added, {changed} changed, {removed} removed.")
    });
    if body["policyChanged"] == true {
        lines.push(String::new());
        lines.push("**The policy file changes in this pull request.**".to_string());
    }
    for (module, listed) in modules(body) {
        section(&mut lines, &code(&module), listed);
    }
    section(
        &mut lines,
        "Code with no claim",
        entries(body, "uncoveredHunks")
            .iter()
            .map(hunk_line)
            .collect(),
    );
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
        let out = render(&body);
        assert!(out.starts_with(MARKER));
        assert!(
            out.contains("- added: ```` x ``` <!-- @everyone # h `` y` ````"),
            "{out}"
        );
        assert_eq!(out.matches('\n').count(), out.lines().count());
    }
}
