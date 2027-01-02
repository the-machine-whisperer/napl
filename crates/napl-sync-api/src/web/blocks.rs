use crate::web::html::escape;

#[derive(Default)]
struct Open {
    paragraph: Vec<String>,
    ordered: bool,
    items: Vec<String>,
}

impl Open {
    fn flush(&mut self, out: &mut String) {
        if !self.paragraph.is_empty() {
            out.push_str(&format!("<p>{}</p>", inline(&self.paragraph.join(" "))));
            self.paragraph.clear();
        }
        if !self.items.is_empty() {
            let tag = if self.ordered { "ol" } else { "ul" };
            let items: String = self
                .items
                .iter()
                .map(|item| format!("<li>{}</li>", inline(item)))
                .collect();
            out.push_str(&format!("<{tag}>{items}</{tag}>"));
            self.items.clear();
        }
    }
}

pub fn inline(text: &str) -> String {
    let parts: Vec<&str> = text.split('`').collect();
    let closed = parts.len() % 2 == 1;
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| match index % 2 {
            1 if closed || index + 1 < parts.len() => format!("<code>{}</code>", escape(part)),
            1 => format!("`{}", escape(part)),
            _ => escape(part),
        })
        .collect()
}

fn item(line: &str) -> Option<(bool, &str)> {
    if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
        return Some((false, rest));
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let rest = line.get(digits..)?.strip_prefix(". ")?;
    (digits > 0).then_some((true, rest))
}

fn heading(line: &str) -> Option<&str> {
    let level = line.bytes().take_while(|byte| *byte == b'#').count();
    (1..=6)
        .contains(&level)
        .then(|| line[level..].strip_prefix(' '))
        .flatten()
}

fn fenced<'a>(lines: &[&'a str], from: usize, closes: &str) -> (Vec<&'a str>, usize) {
    let mut inside = false;
    for (index, line) in lines.iter().enumerate().skip(from) {
        let trimmed = line.trim();
        if closes == ":::" && trimmed.starts_with("```") {
            inside = !inside;
        }
        if !inside && (trimmed == closes || (closes == "```" && trimmed.starts_with("```"))) {
            return (lines[from..index].to_vec(), index + 1);
        }
    }
    (lines[from..].to_vec(), lines.len())
}

fn preformatted(lines: &[&str]) -> String {
    format!("<pre><code>{}</code></pre>", escape(&lines.join("\n")))
}

pub fn render(text: &str) -> String {
    blocks(text, false)
}

/// A docs fence holds no further docs fence, as `napl` has it, so a prompt
/// cannot make this call itself until the stack is spent.
fn blocks(text: &str, within_docs: bool) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    let mut open = Open::default();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        index += 1;
        if trimmed.starts_with("```") {
            open.flush(&mut out);
            let (body, next) = fenced(&lines, index, "```");
            out.push_str(&preformatted(&body));
            index = next;
        } else if let Some(name) = trimmed
            .strip_prefix(":::")
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            open.flush(&mut out);
            let (body, next) = fenced(&lines, index, ":::");
            index = next;
            if name.starts_with("docs") && !within_docs {
                out.push_str(&format!(
                    "<div class=\"docs\">{}</div>",
                    blocks(&body.join("\n"), true)
                ));
            } else {
                out.push_str(&format!(
                    "<figure><figcaption>{}</figcaption>{}</figure>",
                    escape(name),
                    preformatted(&body)
                ));
            }
        } else if let Some(title) = heading(trimmed) {
            open.flush(&mut out);
            out.push_str(&format!("<p class=\"subhead\">{}</p>", inline(title)));
        } else if let Some((ordered, rest)) = item(trimmed) {
            if !open.paragraph.is_empty() || (open.ordered != ordered && !open.items.is_empty()) {
                open.flush(&mut out);
            }
            open.ordered = ordered;
            open.items.push(rest.to_string());
        } else if trimmed.is_empty() {
            open.flush(&mut out);
        } else if line.starts_with(char::is_whitespace) && !open.items.is_empty() {
            if let Some(last) = open.items.last_mut() {
                last.push(' ');
                last.push_str(trimmed);
            }
        } else {
            if !open.items.is_empty() {
                open.flush(&mut out);
            }
            open.paragraph.push(trimmed.to_string());
        }
    }
    open.flush(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_block_escapes_what_it_holds() {
        let hostile = "<script>x</script>";
        let text = format!(
            "Say {hostile}.\n\n- {hostile}\n  and `{hostile}`\n1. one\n\n```\n{hostile}\n```\n:::docs\n# {hostile}\n:::\n::: test\n{hostile}\n:::\n"
        );
        let out = render(&text);
        assert!(!out.contains("<script"), "{out}");
        assert_eq!(out.matches("&lt;script&gt;").count(), 6, "{out}");
        assert!(out.contains("<ul><li>") && out.contains("<ol><li>one</li></ol>"));
        assert!(out.contains("<div class=\"docs\"><p class=\"subhead\">"));
        assert!(out.contains("<figcaption>test</figcaption>"));
        assert_eq!(inline("a `b` c ` d"), "a <code>b</code> c ` d");
    }
}
