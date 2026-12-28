pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

pub fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

pub fn element_id(parts: &[&str]) -> String {
    let cleaned: Vec<String> = parts
        .iter()
        .map(|part| {
            part.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect()
        })
        .collect();
    format!("m-{}", cleaned.join("--"))
}

pub fn short(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}

pub fn code(text: &str) -> String {
    format!("<code>{}</code>", escape(text))
}

pub fn link(href: &str, text: &str) -> String {
    format!("<a href=\"{}\">{}</a>", escape(href), escape(text))
}

pub fn project_path(project: &str, page: &str) -> String {
    match page {
        "" => format!("/app/p/{}", encode(project)),
        page => format!("/app/p/{}/{page}", encode(project)),
    }
}

pub fn on_branch(project: &str, page: &str, branch: &str) -> String {
    format!("{}?ref={}", project_path(project, page), encode(branch))
}

pub fn table(caption: &str, heads: &[&str], rows: &[Vec<String>]) -> String {
    let head: String = heads
        .iter()
        .map(|head| format!("<th scope=\"col\">{}</th>", escape(head)))
        .collect();
    let body: String = rows
        .iter()
        .map(|row| {
            let cells: String = row.iter().map(|cell| format!("<td>{cell}</td>")).collect();
            format!("<tr>{cells}</tr>")
        })
        .collect();
    let caption = escape(caption);
    format!(
        "<div class=\"scroll\" role=\"region\" aria-label=\"{caption}\" tabindex=\"0\">\
         <table><caption>{caption}</caption><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table></div>"
    )
}

pub const TABS: [(&str, &str); 7] = [
    ("", "Overview"),
    ("spec", "Spec"),
    ("diff", "Intent diff"),
    ("drift", "Drift"),
    ("decisions", "Decisions"),
    ("proposals", "Proposals"),
    ("conflicts", "Conflicts"),
];

pub struct Chrome<'a> {
    pub title: &'a str,
    pub principal: Option<&'a str>,
    pub project: Option<(&'a str, &'a str)>,
}

fn account(principal: &str) -> String {
    format!(
        "<div class=\"account\"><span>Signed in as <strong>{}</strong></span>\
         <form method=\"post\" action=\"/app/sign-out\"><button type=\"submit\">Sign out</button></form></div>",
        escape(principal)
    )
}

fn project_nav(project: &str, tab: &str) -> String {
    let items: String = TABS
        .iter()
        .map(|(page, label)| {
            let current = if *page == tab {
                " aria-current=\"page\""
            } else {
                ""
            };
            format!(
                "<li><a href=\"{}\"{current}>{label}</a></li>",
                escape(&project_path(project, page))
            )
        })
        .collect();
    format!("<nav class=\"tabs\" aria-label=\"Project\"><ul>{items}</ul></nav>")
}

pub fn page(chrome: &Chrome<'_>, body: &str) -> String {
    framed(
        chrome,
        body,
        "<p>Read only. Change the spec with napl in your checkout.</p>",
    )
}

pub fn framed(chrome: &Chrome<'_>, body: &str, footer: &str) -> String {
    let title = match chrome.project {
        Some((project, _)) => format!("{} - {project} - NAPL", chrome.title),
        None => format!("{} - NAPL", chrome.title),
    };
    let account = chrome.principal.map(account).unwrap_or_default();
    let crumb = chrome
        .project
        .map(|(project, _)| format!("<span class=\"crumb\">{}</span>", escape(project)))
        .unwrap_or_default();
    let tabs = chrome
        .project
        .map(|(project, tab)| project_nav(project, tab))
        .unwrap_or_default();
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"color-scheme\" content=\"light dark\">\n<title>{}</title>\n\
         <link rel=\"stylesheet\" href=\"/app/style.css\">\n</head>\n<body>\n\
         <a class=\"skip\" href=\"#content\">Skip to content</a>\n\
         <header><nav aria-label=\"Site\"><a class=\"brand\" href=\"/app\">NAPL</a>{crumb}</nav>{account}</header>\n\
         {tabs}\n<main id=\"content\" tabindex=\"-1\">\n<h1>{}</h1>\n{body}\n</main>\n\
         <footer>{footer}</footer>\n</body>\n</html>\n",
        escape(&title),
        escape(chrome.title),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_quotes_and_query_values_are_neutralised() {
        assert_eq!(
            escape("<a href='x' b=\"y\">&"),
            "&lt;a href=&#39;x&#39; b=&quot;y&quot;&gt;&amp;"
        );
        assert_eq!(encode("branches/a b&c"), "branches%2Fa%20b%26c");
        assert_eq!(element_id(&["m.n", "greet ing"]), "m-m-n--greet-ing");
        let page = page(
            &Chrome {
                title: "<xt>",
                principal: Some("<xp>"),
                project: Some(("<xq>", "spec")),
            },
            "",
        );
        for raw in ["<xt>", "<xp>", "<xq>"] {
            assert!(!page.contains(raw), "{raw}");
        }
        assert!(page.contains("<html lang=\"en\">") && page.contains("aria-current=\"page\""));
    }
}
