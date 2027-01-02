use crate::web::blocks::{inline, render};
use crate::web::html::{
    code, element_id, encode, escape, link, on_branch, project_path, short, table,
};
use crate::web::view::{Ref, Refs, MAX_LISTED};
use napl::amend::{outline, sentence_diff};
use serde_json::Value;
use std::collections::BTreeMap;

const PREAMBLE: &str = "_preamble";

pub struct ProposalCard {
    pub id: String,
    pub object: String,
    pub module: String,
    pub rationale: Option<String>,
    pub change: Option<(Vec<String>, Vec<String>)>,
    pub decisions: Vec<Value>,
}

fn label(branch: &str) -> &str {
    branch.strip_prefix("branches/").unwrap_or(branch)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn items<'a>(value: &'a Value, key: &str) -> Vec<&'a Value> {
    value[key].as_array().into_iter().flatten().collect()
}

fn names(value: &Value, key: &str) -> Vec<String> {
    items(value, key)
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect()
}

fn options(branches: &[Ref], selected: &str) -> String {
    branches
        .iter()
        .map(|branch| {
            let chosen = if branch.name == selected {
                " selected"
            } else {
                ""
            };
            format!(
                "<option value=\"{}\"{chosen}>{}</option>",
                escape(&branch.name),
                escape(label(&branch.name))
            )
        })
        .collect()
}

fn select(name: &str, title: &str, branches: &[Ref], selected: &str) -> String {
    format!(
        "<label for=\"{name}\">{title}</label><select id=\"{name}\" name=\"{name}\">{}</select>",
        options(branches, selected)
    )
}

fn picker(project: &str, page: &str, fields: &str, button: &str) -> String {
    format!(
        "<form class=\"picker\" method=\"get\" action=\"{}\">{fields}<button type=\"submit\">{button}</button></form>",
        escape(&project_path(project, page))
    )
}

fn branch_picker(project: &str, page: &str, refs: &Refs, branch: &str) -> String {
    picker(
        project,
        page,
        &select("ref", "Branch", &refs.branches, branch),
        "Show",
    )
}

fn note(message: &str) -> String {
    format!("<p class=\"note\">{}</p>", escape(message))
}

fn listed<'a>(view: &'a Value, key: &str) -> Vec<&'a Value> {
    items(&view["document"]["state"], key)
}

pub fn no_branch() -> String {
    note("No branch has been pushed yet. Run napl-sync push in a checkout of this project.")
}

pub fn projects(me: &Value) -> String {
    let rows: Vec<Vec<String>> = items(me, "projects")
        .into_iter()
        .map(|project| {
            let name = text(project, "project");
            vec![
                link(&project_path(name, ""), name),
                escape(text(project, "role")),
            ]
        })
        .collect();
    if rows.is_empty() {
        note("You are not a member of any project on this server.")
    } else {
        table("Your projects", &["Project", "Your role"], &rows)
    }
}

pub fn overview(project: &str, refs: &Refs) -> String {
    let rows: Vec<Vec<String>> = refs
        .branches
        .iter()
        .map(|branch| {
            let name = &branch.name;
            vec![
                escape(label(name)),
                code(short(&branch.value)),
                branch.version.to_string(),
                [
                    ("spec", "Spec"),
                    ("drift", "Drift"),
                    ("decisions", "Decisions"),
                ]
                .iter()
                .map(|(page, title)| {
                    link(
                        &on_branch(project, page, name),
                        &format!("{title} of {}", label(name)),
                    )
                })
                .collect::<Vec<String>>()
                .join("<br>"),
            ]
        })
        .collect();
    let branches = if rows.is_empty() {
        no_branch()
    } else {
        table("Branches", &["Branch", "Head", "Version", "Pages"], &rows)
    };
    format!(
        "{branches}<h2>Waiting on people</h2><ul><li>{}</li><li>{}</li></ul>",
        link(
            &project_path(project, "proposals"),
            &format!("Approved proposals not landed: {}", refs.proposals.len())
        ),
        link(
            &project_path(project, "conflicts"),
            &format!("Predicted conflicts: {}", refs.conflicts.len())
        ),
    )
}

fn depth(sections: &[napl::amend::Section], index: usize) -> usize {
    let mut cursor = sections[index].parent;
    let mut depth = 0;
    while let Some(parent) = cursor {
        if sections[parent].level > 0 {
            depth += 1;
        }
        cursor = sections[parent].parent;
    }
    depth
}

/// `seen` holds every id given out, each with the last number tried after it,
/// so that a thousand sections of one name are not a million tries.
fn unique(id: String, seen: &mut BTreeMap<String, usize>) -> String {
    let Some(&last) = seen.get(&id) else {
        seen.insert(id.clone(), 1);
        return id;
    };
    let mut number = last + 1;
    while seen.contains_key(&format!("{id}-{number}")) {
        number += 1;
    }
    let candidate = format!("{id}-{number}");
    seen.insert(id, number);
    seen.insert(candidate.clone(), 1);
    candidate
}

fn prose(module: &str, source: &str, seen: &mut BTreeMap<String, usize>) -> String {
    let shape = outline(source);
    let mut out = String::new();
    for (index, section) in shape.sections.iter().enumerate() {
        let from = if section.level == 0 {
            section.start
        } else {
            let level = (3 + depth(&shape.sections, index)).min(6);
            let id = unique(element_id(&[module, &section.anchor]), seen);
            out.push_str(&format!(
                "<h{level} id=\"{id}\">{}</h{level}>",
                inline(&section.title)
            ));
            section.heading_end
        };
        out.push_str(&render(
            source.get(from..section.body_end).unwrap_or_default(),
        ));
    }
    out
}

fn files(module: &Value) -> String {
    let entries: Vec<String> = items(module, "files")
        .into_iter()
        .map(|file| match file.as_str() {
            Some(path) => format!("<li>{}</li>", code(path)),
            None => format!(
                "<li>{} (code is not stored here)</li>",
                code(text(file, "path"))
            ),
        })
        .collect();
    if entries.is_empty() {
        return String::new();
    }
    format!(
        "<details><summary>Files: {}</summary><ul>{}</ul></details>",
        entries.len(),
        entries.concat()
    )
}

fn module_section(
    module: &Value,
    id: &str,
    prompts: &Value,
    seen: &mut BTreeMap<String, usize>,
) -> String {
    let name = text(module, "name");
    let mut facts = vec![format!("kind {}", escape(text(module, "kind")))];
    let deps = names(module, "deps");
    if !deps.is_empty() {
        facts.push(format!("depends on {}", escape(&deps.join(", "))));
    }
    if module["pending"].as_bool() == Some(true) {
        facts.push("pending regeneration".to_string());
    }
    let body = prompts[name].as_str().map_or_else(
        || note("This module has no committed spec text."),
        |source| prose(name, source, seen),
    );
    format!(
        "<section class=\"module\" aria-labelledby=\"{id}\"><h2 id=\"{id}\">{}</h2><p class=\"meta\">{}</p>{}{body}</section>",
        escape(name),
        facts.join(", "),
        files(module),
    )
}

pub fn spec(project: &str, branch: &str, refs: &Refs, view: &Value) -> String {
    let modules = items(&view["document"], "modules");
    let mut seen = BTreeMap::new();
    let ids: Vec<String> = modules
        .iter()
        .map(|module| unique(element_id(&[text(module, "name")]), &mut seen))
        .collect();
    let contents: String = modules
        .iter()
        .zip(&ids)
        .map(|(module, id)| format!("<li>{}</li>", link(&format!("#{id}"), text(module, "name"))))
        .collect();
    let sections: String = modules
        .iter()
        .zip(&ids)
        .map(|(module, id)| module_section(module, id, &view["prompts"], &mut seen))
        .collect();
    let body = if modules.is_empty() {
        note("This branch holds no modules.")
    } else {
        format!(
            "<nav aria-label=\"Modules\"><ul class=\"contents\">{contents}</ul></nav>{sections}"
        )
    };
    format!(
        "{}<p class=\"meta\">The committed spec of {} at {}.</p>{body}",
        branch_picker(project, "spec", refs, branch),
        escape(label(branch)),
        code(short(view["document"]["head"].as_str().unwrap_or("none"))),
    )
}

fn sentence_rows(changes: &[&Value]) -> Vec<Vec<String>> {
    changes
        .iter()
        .map(|change| {
            vec![
                escape(text(change, "module")),
                inline(text(change, "sentence")),
            ]
        })
        .collect()
}

pub fn diff(project: &str, from: &str, to: &str, refs: &Refs, view: Option<&Value>) -> String {
    let fields = format!(
        "{}{}",
        select("from", "From", &refs.branches, from),
        select("to", "To", &refs.branches, to)
    );
    let form = picker(project, "diff", &fields, "Compare");
    let Some(view) = view else {
        return format!("{form}{}", note("Pick two branches to compare."));
    };
    let diff = &view["diff"];
    let changed: Vec<Vec<String>> = items(diff, "sentencesChanged")
        .into_iter()
        .map(|change| {
            vec![
                escape(text(change, "module")),
                inline(text(change, "before")),
                inline(text(change, "after")),
            ]
        })
        .collect();
    let added = sentence_rows(&items(diff, "sentencesAdded"));
    let removed = sentence_rows(&items(diff, "sentencesRemoved"));
    let mut body = format!(
        "<p class=\"meta\">From {} to {}: {} changed, {} added, {} removed.</p>",
        escape(label(from)),
        escape(label(to)),
        changed.len(),
        added.len(),
        removed.len()
    );
    if changed.is_empty() && added.is_empty() && removed.is_empty() {
        body.push_str(&note("No spec sentence differs between these two heads."));
    }
    if !changed.is_empty() {
        body.push_str(&table(
            "Changed sentences",
            &["Module", "Before", "After"],
            &changed,
        ));
    }
    if !added.is_empty() {
        body.push_str(&table("Added sentences", &["Module", "Sentence"], &added));
    }
    if !removed.is_empty() {
        body.push_str(&table(
            "Removed sentences",
            &["Module", "Sentence"],
            &removed,
        ));
    }
    format!("{form}{body}")
}

fn sentence_link(project: &str, branch: &str, reference: &str) -> String {
    let Some((module, rest)) = reference.split_once('#') else {
        return escape(reference);
    };
    let anchor = rest.split_once('/').map_or(rest, |(anchor, _)| anchor);
    let target = if anchor == PREAMBLE {
        element_id(&[module])
    } else {
        element_id(&[module, anchor])
    };
    link(
        &format!("{}#{target}", on_branch(project, "spec", branch)),
        reference,
    )
}

fn place(finding: &Value) -> String {
    let path = text(finding, "path");
    let lines: Vec<String> = items(finding, "lines")
        .into_iter()
        .filter_map(Value::as_u64)
        .map(|line| line.to_string())
        .collect();
    match (path.is_empty(), lines.is_empty()) {
        (true, _) => String::new(),
        (false, true) => code(path),
        (false, false) => format!("{} lines {}", code(path), lines.join("-")),
    }
}

fn judge_name(judge: &Value) -> String {
    match judge["model"].as_str() {
        Some(model) => format!("{} ({model})", text(judge, "harness")),
        None => text(judge, "harness").to_string(),
    }
}

pub fn drift(project: &str, branch: &str, refs: &Refs, view: &Value) -> String {
    let findings: Vec<Vec<String>> = listed(view, "driftFindings")
        .into_iter()
        .map(|finding| {
            vec![
                escape(text(finding, "level")),
                escape(text(finding, "type")),
                escape(text(finding, "module")),
                sentence_link(project, branch, text(finding, "sentence")),
                place(finding),
            ]
        })
        .collect();
    let verdicts: Vec<Vec<String>> = listed(view, "awaitingDirection")
        .into_iter()
        .map(|verdict| {
            let reference = text(verdict, "sentence");
            let spoken = view["sentences"][reference].as_str().unwrap_or_default();
            vec![
                sentence_link(project, branch, reference),
                inline(spoken),
                escape(text(verdict, "verdict")),
                escape(&judge_name(&verdict["judge"])),
            ]
        })
        .collect();
    let structural = if findings.is_empty() {
        note("No structural drift is recorded on this branch.")
    } else {
        table(
            "Structural drift",
            &["Level", "Type", "Module", "Sentence", "Place"],
            &findings,
        )
    };
    let waiting = if verdicts.is_empty() {
        note("No verdict is waiting for a person to choose a direction.")
    } else {
        format!(
            "{}{}",
            table(
                "Verdicts waiting for a direction",
                &["Reference", "Sentence", "Verdict", "Judge"],
                &verdicts,
            ),
            note("The evidence behind a verdict stays on the machine that wrote it. Choose a direction with napl review.")
        )
    };
    format!(
        "{}<h2>Structural drift</h2>{structural}<h2>Verdicts</h2>{waiting}",
        branch_picker(project, "drift", refs, branch)
    )
}

fn principal(value: &Value) -> String {
    match value {
        Value::String(name) => name.clone(),
        Value::Object(members) => members
            .values()
            .filter_map(Value::as_str)
            .collect::<Vec<&str>>()
            .join(", "),
        _ => String::new(),
    }
}

pub fn decisions(project: &str, branch: &str, refs: &Refs, view: &Value) -> String {
    let proposals: BTreeMap<&str, (&str, &str)> = listed(view, "proposals")
        .into_iter()
        .filter_map(|proposal| {
            Some((
                proposal["object"].as_str()?,
                (text(proposal, "module"), text(proposal, "summary")),
            ))
        })
        .collect();
    let mut found = listed(view, "decisions");
    found.sort_by(|left, right| text(right, "at").cmp(text(left, "at")));
    let total = found.len();
    let rows: Vec<Vec<String>> = found
        .into_iter()
        .take(MAX_LISTED)
        .map(|decision| {
            let subject = &decision["subject"];
            let id = text(subject, "id");
            let about = proposals.get(id).map_or_else(
                || code(short(id)),
                |(module, summary)| format!("{}: {}", escape(module), inline(summary)),
            );
            vec![
                escape(text(decision, "at")),
                escape(text(decision, "outcome")),
                format!("{} {about}", escape(text(subject, "kind"))),
                escape(&principal(&decision["principal"])),
                escape(text(decision, "surface")),
                inline(text(decision, "note")),
            ]
        })
        .collect();
    let body = if rows.is_empty() {
        note("No decision is recorded on this branch.")
    } else {
        format!(
            "{}{}",
            table(
                "Decisions, newest first",
                &["Decided at", "Outcome", "About", "Declared by", "Surface", "Note"],
                &rows,
            ),
            note(&format!(
                "Showing {} of {total}. The name is what the decision declares, not an identity the service checked.",
                rows.len()
            ))
        )
    };
    format!(
        "{}{body}",
        branch_picker(project, "decisions", refs, branch)
    )
}

fn bullets(title: &str, sentences: &[String]) -> String {
    if sentences.is_empty() {
        return String::new();
    }
    let list: String = sentences
        .iter()
        .map(|sentence| format!("<li>{}</li>", inline(sentence)))
        .collect();
    format!("<h3>{title}</h3><ul>{list}</ul>")
}

pub fn changes(base: &str, result: &str) -> (Vec<String>, Vec<String>) {
    let body = |prompt: &str| {
        napl::source::parse_source("proposal.napl", prompt)
            .map(|parsed| parsed.normalized_body)
            .unwrap_or_else(|_| prompt.to_string())
    };
    let diff = sentence_diff(&body(base), &body(result));
    (diff.removed, diff.added)
}

fn card(card: &ProposalCard) -> String {
    let id = element_id(&[&card.id]);
    let change = card.change.as_ref().map_or_else(
        || note("The text of this change is not stored on this server."),
        |(removed, added)| {
            format!(
                "{}{}",
                bullets("Removed sentences", removed),
                bullets("Added sentences", added)
            )
        },
    );
    let approvals: Vec<Vec<String>> = card
        .decisions
        .iter()
        .map(|decision| {
            vec![
                escape(text(decision, "outcome")),
                escape(&principal(&decision["principal"])),
                escape(text(decision, "surface")),
                escape(text(decision, "at")),
            ]
        })
        .collect();
    let decided = if approvals.is_empty() {
        note("The decisions about this proposal are not on the default branch.")
    } else {
        table(
            &format!("Decisions on {}", card.id),
            &["Outcome", "Declared by", "Surface", "Decided at"],
            &approvals,
        )
    };
    format!(
        "<article aria-labelledby=\"{id}\"><h2 id=\"{id}\">{}</h2><p class=\"meta\">module {}, object {}</p><p>{}</p>{change}{decided}</article>",
        escape(&card.id),
        escape(&card.module),
        code(short(&card.object)),
        inline(card.rationale.as_deref().unwrap_or("No rationale was shared.")),
    )
}

pub fn proposals(cards: &[ProposalCard], total: usize) -> String {
    if cards.is_empty() {
        return note("No approved proposal is waiting to land.");
    }
    let more = if total > cards.len() {
        note(&format!("Showing {} of {total}.", cards.len()))
    } else {
        String::new()
    };
    format!("{}{}", cards.iter().map(card).collect::<String>(), more)
}

fn side(conflict: &Value, key: &str, title: &str) -> String {
    match conflict[key].as_str() {
        Some(said) => format!("<dt>{}</dt><dd>{}</dd>", escape(title), inline(said)),
        None => String::new(),
    }
}

pub fn conflicts(project: &str, reports: &[(String, Value)], total: usize) -> String {
    if reports.is_empty() {
        return note("No conflict is predicted against the main branch.");
    }
    let cards: String = reports
        .iter()
        .map(|(name, report)| {
            let id = element_id(&[name]);
            let source = text(report, "source");
            let target = label(text(report, "target"));
            let title = format!("{} against {target}", label(source));
            let found: String = items(report, "conflicts")
                .into_iter()
                .map(|conflict| {
                    let named = text(conflict, "module");
                    let module = named.split_once(':').map_or(named, |(_, name)| name);
                    let level = match text(conflict, "level") {
                        "generated" => "generated code",
                        level => level,
                    };
                    let what = [text(conflict, "sentence"), text(conflict, "section"), text(conflict, "detail")]
                        .into_iter()
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<&str>>()
                        .join(" ");
                    let sides = [
                        side(conflict, "base", "Common ancestor"),
                        side(conflict, "ours", &format!("On {target}")),
                        side(conflict, "theirs", &format!("On {}", label(source))),
                    ]
                    .concat();
                    let sides = if sides.is_empty() {
                        sides
                    } else {
                        format!("<dl>{sides}</dl>")
                    };
                    format!(
                        "<li>{} conflict{}{} {}{sides}</li>",
                        escape(level),
                        if module.is_empty() { "" } else { " in " },
                        escape(module),
                        escape(&what),
                    )
                })
                .collect();
            let link_to = match source.strip_prefix("proposals/") {
                Some(_) => link(&project_path(project, "proposals"), "See the proposals"),
                None => link(
                    &format!(
                        "{}?from={}&to={}",
                        project_path(project, "diff"),
                        encode(text(report, "target")),
                        encode(source)
                    ),
                    "Compare the two branches",
                ),
            };
            format!(
                "<article aria-labelledby=\"{id}\"><h2 id=\"{id}\">{}</h2><ul>{found}</ul><p>{link_to}</p></article>",
                escape(&title)
            )
        })
        .collect();
    let more = if total > reports.len() {
        note(&format!("Showing {} of {total}.", reports.len()))
    } else {
        String::new()
    };
    format!("{cards}{more}")
}

pub fn invitation(token: &str, principal: &str) -> String {
    format!(
        "<p>This link signs you in as <strong>{}</strong> to read the projects you belong to. It works once.</p>\
         <form method=\"post\" action=\"/app/sign-in\"><input type=\"hidden\" name=\"token\" value=\"{}\">\
         <button type=\"submit\">Sign in</button></form>",
        escape(principal),
        escape(token)
    )
}

pub fn sign_in_needed() -> String {
    "<p>Run <code>napl-sync web</code> in your checkout and open the link it prints. The link works once, for five minutes.</p>".to_string()
}

pub fn message(said: &str) -> String {
    format!("<p>{}</p>", escape(said))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spec_text_is_shown_under_its_headings_and_escaped() {
        let source = "---\nmodule: m\ndeps: []\ntargets: [rust]\n---\n:::docs\n# For people\n:::\n\n# m\n\n## <img src=x onerror=alert(1)>\nSay <script>x</script>.\n";
        let view = json!({
            "document": {"head": "a".repeat(64), "modules": [{"name": "m", "kind": "generated", "deps": [], "files": ["<b>", {"path": "src/a.rs", "promised": "x"}]}]},
            "prompts": {"m": source},
        });
        let out = spec("p", "branches/main", &Refs::default(), &view);
        assert!(
            !out.contains("<script") && !out.contains("<img") && !out.contains("<b>"),
            "{out}"
        );
        assert!(out.contains("&lt;img src=x onerror=alert(1)&gt;"), "{out}");
        assert!(out.contains("<h3 id=\"m-m--m\">"), "{out}");
        assert!(out.contains("<h4 id="), "{out}");
        assert!(out.contains("(code is not stored here)"));
        assert!(!out.contains("module: m"));
    }

    #[test]
    fn a_change_names_what_left_and_what_came() {
        let prompt = |said: &str| {
            format!("---\nmodule: m\ndeps: []\ntargets: [rust]\n---\n## Greeting\n{said}\n")
        };
        let (removed, added) = changes(&prompt("Say hello. Wave."), &prompt("Say hi. Wave."));
        assert_eq!(
            (removed, added),
            (vec!["Say hello.".to_string()], vec!["Say hi.".to_string()])
        );
    }
}
