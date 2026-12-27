use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Str(String),
    Num(u64),
    Arr(Vec<Node>),
    Obj(Vec<(String, Node)>),
}

pub fn text(value: &str) -> Node {
    Node::Str(value.to_string())
}

pub fn object(members: Vec<(&str, Node)>) -> Node {
    Node::Obj(
        members
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

impl Node {
    pub fn to_value(&self) -> Value {
        match self {
            Node::Str(value) => json!(value),
            Node::Num(value) => json!(value),
            Node::Arr(items) => Value::Array(items.iter().map(Node::to_value).collect()),
            Node::Obj(members) => Value::Object(
                members
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_value()))
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub start: usize,
    pub end: usize,
    pub body: Body,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Object(Vec<Member>),
    Array(Vec<Tree>),
    Scalar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub key: String,
    pub key_start: usize,
    pub value: Tree,
}

const BOM: char = '\u{feff}';

pub fn parse(document: &str) -> Result<Tree, String> {
    let offset = if document.starts_with(BOM) {
        BOM.len_utf8()
    } else {
        0
    };
    serde_json::from_str::<Value>(&document[offset..]).map_err(|error| error.to_string())?;
    let mut cursor = Cursor {
        bytes: document.as_bytes(),
        at: offset,
    };
    cursor.value()
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn skip_space(&mut self) {
        while self
            .bytes
            .get(self.at)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.at += 1;
        }
    }

    fn peek(&mut self) -> Result<u8, String> {
        self.skip_space();
        self.bytes
            .get(self.at)
            .copied()
            .ok_or_else(|| "unexpected end of document".to_string())
    }

    fn string_end(&mut self) -> Result<usize, String> {
        let mut index = self.at + 1;
        while let Some(byte) = self.bytes.get(index) {
            match byte {
                b'\\' => index += 2,
                b'"' => return Ok(index + 1),
                _ => index += 1,
            }
        }
        Err("unterminated string".to_string())
    }

    fn key(&mut self) -> Result<(String, usize), String> {
        self.peek()?;
        let start = self.at;
        let end = self.string_end()?;
        let key: String =
            serde_json::from_slice(&self.bytes[start..end]).map_err(|error| error.to_string())?;
        self.at = end;
        Ok((key, start))
    }

    fn value(&mut self) -> Result<Tree, String> {
        let first = self.peek()?;
        let start = self.at;
        let body = match first {
            b'{' => Body::Object(self.members()?),
            b'[' => Body::Array(self.elements()?),
            b'"' => {
                self.at = self.string_end()?;
                Body::Scalar
            }
            _ => {
                while self.bytes.get(self.at).is_some_and(|byte| {
                    !byte.is_ascii_whitespace() && !matches!(byte, b',' | b']' | b'}')
                }) {
                    self.at += 1;
                }
                Body::Scalar
            }
        };
        Ok(Tree {
            start,
            end: self.at,
            body,
        })
    }

    fn members(&mut self) -> Result<Vec<Member>, String> {
        let mut out = Vec::new();
        self.at += 1;
        while self.peek()? != b'}' {
            let (key, key_start) = self.key()?;
            self.peek()?;
            self.at += 1;
            let value = self.value()?;
            out.push(Member {
                key,
                key_start,
                value,
            });
            if self.peek()? == b',' {
                self.at += 1;
            }
        }
        self.at += 1;
        Ok(out)
    }

    fn elements(&mut self) -> Result<Vec<Tree>, String> {
        let mut out = Vec::new();
        self.at += 1;
        while self.peek()? != b']' {
            out.push(self.value()?);
            if self.peek()? == b',' {
                self.at += 1;
            }
        }
        self.at += 1;
        Ok(out)
    }
}

pub fn member<'a>(tree: &'a Tree, key: &str) -> Option<&'a Tree> {
    match &tree.body {
        Body::Object(members) => members
            .iter()
            .rev()
            .find(|member| member.key == key)
            .map(|member| &member.value),
        _ => None,
    }
}

fn step<'a>(node: &'a Tree, key: &str) -> Option<&'a Tree> {
    match &node.body {
        Body::Array(items) => key.parse::<usize>().ok().and_then(|index| items.get(index)),
        _ => member(node, key),
    }
}

pub fn lookup<'a>(tree: &'a Tree, path: &[String]) -> Option<&'a Tree> {
    path.iter().try_fold(tree, |node, key| step(node, key))
}

pub fn value_of(document: &str, tree: &Tree) -> Value {
    serde_json::from_str(&document[tree.start..tree.end]).unwrap_or(Value::Null)
}

fn spans(tree: &Tree) -> Vec<(usize, usize)> {
    match &tree.body {
        Body::Object(members) => members
            .iter()
            .map(|member| (member.key_start, member.value.end))
            .collect(),
        Body::Array(items) => items.iter().map(|item| (item.start, item.end)).collect(),
        Body::Scalar => Vec::new(),
    }
}

pub fn is_empty(tree: &Tree) -> bool {
    spans(tree).is_empty()
}

pub fn inner(document: &str, tree: &Tree) -> String {
    document[tree.start + 1..tree.end - 1].to_string()
}

fn splice(document: &str, from: usize, to: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(document.len() + replacement.len());
    out.push_str(&document[..from]);
    out.push_str(replacement);
    out.push_str(&document[to..]);
    out
}

fn newline(document: &str) -> &'static str {
    if document.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn indent_unit(document: &str) -> String {
    document
        .lines()
        .map(|line| &line[..line.len() - line.trim_start_matches([' ', '\t']).len()])
        .find(|indent| !indent.is_empty())
        .map_or_else(|| "  ".to_string(), str::to_string)
}

fn line_start(document: &str, at: usize) -> usize {
    document[..at].rfind('\n').map_or(0, |index| index + 1)
}

fn line_indent(document: &str, at: usize) -> String {
    let line = &document[line_start(document, at)..];
    let rest = line.trim_start_matches([' ', '\t']);
    line[..line.len() - rest.len()].to_string()
}

fn own_line_indent(document: &str, at: usize) -> Option<String> {
    let before = &document[line_start(document, at)..at];
    before
        .chars()
        .all(|c| c == ' ' || c == '\t')
        .then(|| before.to_string())
}

fn quoted(value: &str) -> String {
    Value::String(value.to_string()).to_string()
}

fn compact(node: &Node) -> String {
    match node {
        Node::Str(value) => quoted(value),
        Node::Num(value) => value.to_string(),
        Node::Arr(items) => format!(
            "[{}]",
            items.iter().map(compact).collect::<Vec<_>>().join(", ")
        ),
        Node::Obj(members) => format!(
            "{{{}}}",
            members
                .iter()
                .map(|(key, value)| format!("{}: {}", quoted(key), compact(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn pretty(node: &Node, indent: &str, unit: &str, nl: &str) -> String {
    let child = format!("{indent}{unit}");
    let (open, close, entries): (char, char, Vec<String>) = match node {
        Node::Arr(items)
            if items
                .iter()
                .all(|item| matches!(item, Node::Str(_) | Node::Num(_))) =>
        {
            return compact(node)
        }
        Node::Arr(items) => (
            '[',
            ']',
            items
                .iter()
                .map(|item| pretty(item, &child, unit, nl))
                .collect(),
        ),
        Node::Obj(members) => (
            '{',
            '}',
            members
                .iter()
                .map(|(key, value)| format!("{}: {}", quoted(key), pretty(value, &child, unit, nl)))
                .collect(),
        ),
        _ => return compact(node),
    };
    if entries.is_empty() {
        return format!("{open}{close}");
    }
    let body = entries.join(&format!(",{nl}{child}"));
    format!("{open}{nl}{child}{body}{nl}{indent}{close}")
}

fn append(document: &str, container: &Tree, key: Option<&str>, node: &Node) -> String {
    let nl = newline(document);
    let unit = indent_unit(document);
    let base = line_indent(document, container.start);
    let prefix = key.map_or_else(String::new, |key| format!("{}: ", quoted(key)));
    match spans(container).last() {
        None => {
            let child = format!("{base}{unit}");
            let entry = pretty(node, &child, &unit, nl);
            let body = format!("{nl}{child}{prefix}{entry}{nl}{base}");
            splice(document, container.start + 1, container.end - 1, &body)
        }
        Some(&(start, end)) => {
            let multiline = document[container.start..container.end].contains('\n');
            let added = if multiline {
                let child =
                    own_line_indent(document, start).unwrap_or_else(|| format!("{base}{unit}"));
                let entry = pretty(node, &child, &unit, nl);
                format!(",{nl}{child}{prefix}{entry}")
            } else {
                format!(", {prefix}{}", compact(node))
            };
            splice(document, end, end, &added)
        }
    }
}

fn located(document: &str, path: &[String]) -> Result<Tree, String> {
    let tree = parse(document)?;
    lookup(&tree, path)
        .cloned()
        .ok_or_else(|| format!("no {}", path.join(".")))
}

pub fn replace_string(document: &str, tree: &Tree, value: &str) -> String {
    splice(document, tree.start, tree.end, &quoted(value))
}

pub fn append_member(
    document: &str,
    path: &[String],
    key: &str,
    node: &Node,
) -> Result<String, String> {
    let container = located(document, path)?;
    Ok(append(document, &container, Some(key), node))
}

pub fn append_element(document: &str, path: &[String], node: &Node) -> Result<String, String> {
    let container = located(document, path)?;
    Ok(append(document, &container, None, node))
}

pub fn remove_entry(
    document: &str,
    path: &[String],
    index: usize,
    emptied: &str,
) -> Result<String, String> {
    let container = located(document, path)?;
    let spans = spans(&container);
    let Some(&(start, end)) = spans.get(index) else {
        return Err(format!("no entry {index} in {}", path.join(".")));
    };
    Ok(if spans.len() == 1 {
        splice(document, container.start + 1, container.end - 1, emptied)
    } else if index > 0 {
        splice(document, spans[index - 1].1, end, "")
    } else {
        splice(document, start, spans[1].0, "")
    })
}

pub fn member_index(document: &str, path: &[String], key: &str) -> Option<usize> {
    let container = located(document, path).ok()?;
    match container.body {
        Body::Object(members) => members.iter().rposition(|member| member.key == key),
        _ => None,
    }
}

pub fn replace_inner(document: &str, path: &[String], replacement: &str) -> Result<String, String> {
    let container = located(document, path)?;
    Ok(splice(
        document,
        container.start + 1,
        container.end - 1,
        replacement,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|key| key.to_string()).collect()
    }

    fn entry() -> Node {
        object(vec![("command", text("run")), ("timeout", Node::Num(10))])
    }

    #[test]
    fn appending_and_removing_an_element_restores_the_bytes() {
        for original in [
            "{\n    \"hooks\": {\n        \"Stop\": [\n            {\"command\": \"mine\"}\n        ]\n    }\n}\n",
            "{\"hooks\": {\"Stop\": []}}",
            "{\r\n\t\"hooks\": {\r\n\t\t\"Stop\": [ ]\r\n\t}\r\n}",
            "{\"hooks\":{\"Stop\":[1,2]},\"z\":true}",
        ] {
            let at = path(&["hooks", "Stop"]);
            let tree = parse(original).unwrap();
            let container = lookup(&tree, &at).unwrap();
            let before = inner(original, container);
            let count = spans(container).len();
            let added = append_element(original, &at, &entry()).unwrap();
            serde_json::from_str::<Value>(&added).unwrap();
            let removed = remove_entry(&added, &at, count, &before).unwrap();
            assert_eq!(removed, original);
        }
    }

    #[test]
    fn a_new_member_follows_the_files_own_indentation() {
        let original = "{\n    \"a\": 1\n}\n";
        let added = append_member(original, &[], "b", &entry()).unwrap();
        assert_eq!(
            added,
            "{\n    \"a\": 1,\n    \"b\": {\n        \"command\": \"run\",\n        \"timeout\": 10\n    }\n}\n"
        );
        let removed = remove_entry(&added, &[], 1, "").unwrap();
        assert_eq!(removed, original);
    }

    #[test]
    fn a_document_that_is_not_strict_json_is_refused() {
        for document in ["{ // no\n}", "{\"a\": 1,}", "", "{"] {
            assert!(parse(document).is_err(), "{document:?}");
        }
    }
}
