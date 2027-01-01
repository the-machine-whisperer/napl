use std::borrow::Cow;
use std::path::{is_separator, Path, PathBuf, MAIN_SEPARATOR_STR};

use super::shell::{self, Dir, Word, DEPTH_LIMIT, PATH_LIMIT};

const VALUED_PARAMETERS: [(&str, usize); 10] = [
    ("executionpolicy", 2),
    ("windowstyle", 1),
    ("inputformat", 3),
    ("outputformat", 1),
    ("version", 1),
    ("psconsolefile", 3),
    ("configurationname", 6),
    ("configurationfile", 14),
    ("custompipename", 3),
    ("settingsfile", 8),
];
const VALUED_ALIASES: [&str; 3] = ["ep", "if", "of"];
const BLOCK_KEYWORDS: [&str; 10] = [
    "if", "elseif", "else", "try", "catch", "finally", "do", "while", "for", "foreach",
];
const REPOSITORY_VARIABLES: [&str; 2] = ["env:git_dir", "env:git_work_tree"];
const ASSIGNMENTS: [&str; 7] = ["=", "+=", "-=", "*=", "/=", "%=", "??="];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quote {
    Single,
    Double,
}

enum Target {
    Missing,
    Unread,
    Path(Word),
}

struct Reader<'a> {
    chars: Vec<char>,
    at: usize,
    depth: usize,
    home: Option<&'a Path>,
    found: Vec<PathBuf>,
}

pub fn gated_directories(script: &str, start: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let found = read(script, Some(start.to_path_buf()), home, 0).unwrap_or_default();
    let mut found = shell::existing(found);
    found.sort();
    found.dedup();
    found
}

fn read(script: &str, mut dir: Dir, home: Option<&Path>, depth: usize) -> Option<Vec<PathBuf>> {
    let mut reader = Reader {
        chars: script.chars().collect(),
        at: 0,
        depth,
        home,
        found: Vec::new(),
    };
    statements(&mut reader, None, &mut dir)?;
    Some(reader.found)
}

fn peek(reader: &Reader, ahead: usize) -> Option<char> {
    reader.chars.get(reader.at + ahead).copied()
}

fn take(reader: &mut Reader) -> Option<char> {
    let found = peek(reader, 0);
    reader.at += usize::from(found.is_some());
    found
}

fn quote(found: char) -> Option<Quote> {
    match found {
        '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => Some(Quote::Single),
        '"' | '\u{201c}' | '\u{201d}' | '\u{201e}' => Some(Quote::Double),
        _ => None,
    }
}

fn blank(found: char) -> bool {
    found.is_whitespace() && found != '\n'
}

fn ends_word(found: char) -> bool {
    blank(found) || matches!(found, '\n' | ';' | '|' | '&' | '(' | ')' | '{' | '}')
}

fn named(found: char) -> bool {
    found.is_alphanumeric() || found == '_'
}

fn unknown() -> Word {
    Word {
        text: String::new(),
        known: false,
    }
}

fn blanks(reader: &mut Reader) {
    while peek(reader, 0).is_some_and(blank) {
        reader.at += 1;
    }
}

fn continuation(reader: &mut Reader) -> bool {
    let length = match (peek(reader, 0), peek(reader, 1), peek(reader, 2)) {
        (Some('`'), Some('\n'), _) => 2,
        (Some('`'), Some('\r'), Some('\n')) => 3,
        _ => return false,
    };
    reader.at += length;
    true
}

fn line_comment(reader: &mut Reader) {
    while !matches!(peek(reader, 0), None | Some('\n')) {
        reader.at += 1;
    }
}

fn block_comment(reader: &mut Reader) -> Option<()> {
    reader.at += 2;
    loop {
        if take(reader)? == '#' && peek(reader, 0) == Some('>') {
            reader.at += 1;
            return Some(());
        }
    }
}

fn statements(reader: &mut Reader, closer: Option<char>, dir: &mut Dir) -> Option<()> {
    reader.depth += 1;
    if reader.depth > DEPTH_LIMIT {
        return None;
    }
    let mut words: Vec<Word> = Vec::new();
    let mut piped = false;
    let mut called = false;
    loop {
        if continuation(reader) {
            continue;
        }
        let Some(found) = peek(reader, 0) else {
            if closer.is_some() {
                return None;
            }
            run(reader, &words, dir, true);
            break;
        };
        let next = peek(reader, 1);
        match found {
            ')' | '}' => {
                if closer != Some(found) {
                    return None;
                }
                reader.at += 1;
                run(reader, &words, dir, true);
                break;
            }
            '#' => line_comment(reader),
            '<' if next == Some('#') => block_comment(reader)?,
            '<' => return None,
            '>' => redirect(reader)?,
            '1'..='6' | '*' if next == Some('>') => redirect(reader)?,
            '(' => {
                reader.at += 1;
                statements(reader, Some(')'), dir)?;
                words.push(unknown());
            }
            '{' if !piped && !called && opens_a_block(&words) => {
                reader.at += 1;
                statements(reader, Some('}'), dir)?;
                words.clear();
            }
            '{' => {
                reader.at += 1;
                skip(reader, '}')?;
                words.push(unknown());
            }
            '@' if matches!(next, Some('(' | '{')) => {
                reader.at += 2;
                skip(reader, if next == Some('(') { ')' } else { '}' })?;
                words.push(unknown());
            }
            '&' if words.is_empty() && !called && next != Some('&') => {
                reader.at += 1;
                called = true;
            }
            '.' if words.is_empty() && !called && sources(next) => {
                reader.at += 1;
                called = true;
            }
            '\n' if opens_a_block(&words) && brace_ahead(reader) => {}
            '\n' | ';' | '|' | '&' => {
                let doubled = matches!(found, '|' | '&') && next == Some(found);
                reader.at += 1 + usize::from(doubled);
                run(reader, &words, dir, found != '&' || doubled);
                if !words.is_empty() || found != '\n' {
                    piped = found == '|' && !doubled;
                    called = false;
                }
                words.clear();
            }
            _ if blank(found) => reader.at += 1,
            '$' if words.is_empty() && !called && assigns(reader)? => {}
            _ => {
                let first = words.is_empty() && !called;
                words.push(argument(reader, first)?);
            }
        }
    }
    reader.depth -= 1;
    Some(())
}

fn sources(next: Option<char>) -> bool {
    next.is_none_or(|next| blank(next) || matches!(next, '{' | '(' | '$') || quote(next).is_some())
}

fn opens_a_block(words: &[Word]) -> bool {
    words.first().is_some_and(|first| {
        first.known
            && BLOCK_KEYWORDS
                .iter()
                .any(|keyword| first.text.eq_ignore_ascii_case(keyword))
    })
}

fn brace_ahead(reader: &mut Reader) -> bool {
    let start = reader.at;
    loop {
        match peek(reader, 0) {
            Some(found) if found.is_whitespace() => reader.at += 1,
            Some('#') => line_comment(reader),
            Some('<') if peek(reader, 1) == Some('#') && block_comment(reader).is_some() => {}
            Some('{') => return true,
            _ => break,
        }
    }
    reader.at = start;
    false
}

fn argument(reader: &mut Reader, first: bool) -> Option<Word> {
    let found = peek(reader, 0)?;
    let literal = quote(found).is_some() || here_string_at(reader).is_some();
    let mut word = word(reader)?;
    if literal {
        word.known &= !first;
    } else if word.text == "--%" {
        while !matches!(peek(reader, 0), None | Some('\n' | '|')) {
            reader.at += 1;
        }
        return Some(unknown());
    }
    Some(word)
}

fn assigns(reader: &mut Reader) -> Option<bool> {
    let start = reader.at;
    reader.at += 1;
    if peek(reader, 0) == Some('{') {
        while take(reader)? != '}' {}
    } else {
        while peek(reader, 0).is_some_and(|found| named(found) || found == ':') {
            reader.at += 1;
        }
    }
    let name: String = reader.chars[start + 1..reader.at]
        .iter()
        .filter(|found| !matches!(found, '{' | '}'))
        .map(char::to_ascii_lowercase)
        .collect();
    blanks(reader);
    let operator = ASSIGNMENTS.iter().find(|operator| {
        operator
            .chars()
            .enumerate()
            .all(|(ahead, expected)| peek(reader, ahead) == Some(expected))
    });
    let Some(operator) = operator else {
        reader.at = start;
        return Some(false);
    };
    if REPOSITORY_VARIABLES.contains(&name.as_str()) {
        return None;
    }
    reader.at += operator.len();
    Some(true)
}

fn redirect(reader: &mut Reader) -> Option<()> {
    reader.at += usize::from(peek(reader, 0) != Some('>')) + 1;
    reader.at += usize::from(peek(reader, 0) == Some('>'));
    if peek(reader, 0) == Some('&') && peek(reader, 1).is_some_and(|found| found.is_ascii_digit()) {
        reader.at += 2;
        return Some(());
    }
    blanks(reader);
    word(reader).map(|_| ())
}

fn here_string_at(reader: &Reader) -> Option<Quote> {
    peek(reader, 1)
        .and_then(quote)
        .filter(|_| peek(reader, 0) == Some('@'))
}

fn header_ahead(reader: &Reader) -> Option<Quote> {
    let kind = peek(reader, 0).and_then(quote)?;
    let rest = reader.chars[reader.at + 1..]
        .iter()
        .find(|found| !blank(**found));
    (rest == Some(&'\n')).then_some(kind)
}

fn here_string(reader: &mut Reader, kind: Quote, word: &mut Word) -> Option<()> {
    reader.at += 2;
    blanks(reader);
    if take(reader)? != '\n' {
        return None;
    }
    loop {
        if peek(reader, 0).and_then(quote) == Some(kind) && peek(reader, 1) == Some('@') {
            reader.at += 2;
            return Some(());
        }
        loop {
            let found = take(reader)?;
            word.known &= !(kind == Quote::Double && found == '$');
            word.text.push(found);
            if found == '\n' {
                break;
            }
        }
    }
}

fn word(reader: &mut Reader) -> Option<Word> {
    let mut word = Word {
        text: String::new(),
        known: true,
    };
    let start = reader.at;
    if let Some(kind) = here_string_at(reader) {
        here_string(reader, kind, &mut word)?;
        return Some(word);
    }
    if let Some(kind) = peek(reader, 0).and_then(quote) {
        reader.at += 1;
        quoted(reader, kind, &mut word)?;
        return Some(word);
    }
    word.known = !(peek(reader, 0) == Some('@') && peek(reader, 1).is_some_and(named));
    while let Some(found) = peek(reader, 0).filter(|found| !ends_word(*found)) {
        if continuation(reader) {
            break;
        }
        reader.at += 1;
        match found {
            '`' => escape(reader, &mut word)?,
            '$' => variable(reader, &mut word)?,
            '*' | '?' | '[' => {
                word.known = false;
                word.text.push(found);
            }
            other => match quote(other) {
                Some(kind) => quoted(reader, kind, &mut word)?,
                None => word.text.push(other),
            },
        }
    }
    (reader.at > start).then_some(word)
}

fn quoted(reader: &mut Reader, kind: Quote, word: &mut Word) -> Option<()> {
    loop {
        let found = take(reader)?;
        if quote(found) == Some(kind) {
            if peek(reader, 0).and_then(quote) != Some(kind) {
                return Some(());
            }
            word.text.push(take(reader)?);
            continue;
        }
        match found {
            '`' if kind == Quote::Double => escape(reader, word)?,
            '$' if kind == Quote::Double => variable(reader, word)?,
            other => word.text.push(other),
        }
    }
}

fn escape(reader: &mut Reader, word: &mut Word) -> Option<()> {
    let escaped = match take(reader)? {
        '0' => '\0',
        'a' => '\u{7}',
        'b' => '\u{8}',
        'e' => '\u{1b}',
        'f' => '\u{c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\u{b}',
        'u' if peek(reader, 0) == Some('{') => {
            while take(reader)? != '}' {}
            word.known = false;
            return Some(());
        }
        other => other,
    };
    word.text.push(escaped);
    Some(())
}

fn variable(reader: &mut Reader, word: &mut Word) -> Option<()> {
    match peek(reader, 0) {
        Some('(') => {
            reader.at += 1;
            skip(reader, ')')?;
        }
        Some('{') => while take(reader)? != '}' {},
        Some('?' | '^' | '$') => reader.at += 1,
        Some(found) if named(found) => {
            while peek(reader, 0).is_some_and(|found| named(found) || found == ':') {
                reader.at += 1;
            }
        }
        _ => {
            word.text.push('$');
            return Some(());
        }
    }
    word.known = false;
    Some(())
}

fn skip(reader: &mut Reader, close: char) -> Option<()> {
    let mut open = vec![close];
    while let Some(&inside) = open.last() {
        let found = take(reader)?;
        if inside == '"' {
            match found {
                '`' => {
                    take(reader)?;
                }
                '$' if peek(reader, 0) == Some('(') => {
                    reader.at += 1;
                    open.push(')');
                }
                other if quote(other) == Some(Quote::Double) => {
                    if peek(reader, 0).and_then(quote) == Some(Quote::Double) {
                        reader.at += 1;
                    } else {
                        open.pop();
                    }
                }
                _ => {}
            }
            continue;
        }
        let starts_token = reader.at < 2 || ends_word(reader.chars[reader.at - 2]);
        match found {
            '`' => {
                take(reader)?;
            }
            '(' => open.push(')'),
            '{' => open.push('}'),
            ')' | '}' => {
                if found != inside {
                    return None;
                }
                open.pop();
            }
            '#' if starts_token => line_comment(reader),
            '<' if starts_token && peek(reader, 0) == Some('#') => {
                reader.at -= 1;
                block_comment(reader)?;
            }
            '@' => {
                if let Some(kind) = header_ahead(reader) {
                    reader.at -= 1;
                    here_string(reader, kind, &mut unknown())?;
                }
            }
            other => match quote(other) {
                Some(Quote::Single) => quoted(reader, Quote::Single, &mut unknown())?,
                Some(Quote::Double) => open.push('"'),
                None => {}
            },
        }
    }
    Some(())
}

fn separators(text: &str) -> String {
    text.replace('\\', MAIN_SEPARATOR_STR)
}

fn target(args: &[Word]) -> Target {
    let mut path: Option<Word> = None;
    let mut args = args.iter();
    while let Some(word) = args.next() {
        let parameter = word
            .text
            .strip_prefix('-')
            .filter(|parameter| word.known && !parameter.is_empty());
        let value = match parameter {
            None => word.clone(),
            Some(parameter) => {
                let (name, inline) = parameter.split_once(':').unwrap_or((parameter, ""));
                let name = name.to_ascii_lowercase();
                if name.len() > 2 && "passthru".starts_with(&name) {
                    continue;
                }
                if name == "ea" || (name.len() > 5 && "erroraction".starts_with(&name)) {
                    if inline.is_empty() {
                        args.next();
                    }
                    continue;
                }
                let named_path = (name.len() > 2 && "path".starts_with(&name))
                    || "literalpath".starts_with(&name)
                    || name == "lp"
                    || name == "pspath";
                if !named_path {
                    return Target::Unread;
                }
                if inline.is_empty() {
                    let Some(value) = args.next() else {
                        return Target::Unread;
                    };
                    value.clone()
                } else {
                    Word {
                        text: inline.to_string(),
                        known: true,
                    }
                }
            }
        };
        if path.replace(value).is_some() {
            return Target::Unread;
        }
    }
    path.map_or(Target::Missing, Target::Path)
}

fn location(home: Option<&Path>, dir: &Dir, to: &Word) -> Dir {
    if !to.known || to.text == "-" || to.text == "+" {
        return None;
    }
    let text = separators(&to.text);
    let under_home = text
        .strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with(is_separator));
    let found = match under_home {
        Some(rest) => home.map(|home| home.join(rest.trim_start_matches(is_separator))),
        None => shell::joined(dir, &Word { text, known: true }),
    };
    found.filter(|found| found.as_os_str().len() <= PATH_LIMIT)
}

fn run(reader: &mut Reader, words: &[Word], dir: &mut Dir, persists: bool) {
    let Some((first, args)) = words.split_first() else {
        return;
    };
    if !first.known {
        return;
    }
    let name = first.text.to_ascii_lowercase();
    let home = reader.home;
    let to = |text: &str| Word {
        text: text.to_string(),
        known: true,
    };
    match name.as_str() {
        "cd" | "chdir" | "sl" | "set-location" if persists => {
            *dir = match target(args) {
                Target::Path(word) => location(home, dir, &word),
                Target::Missing | Target::Unread => None,
            };
        }
        "pushd" | "push-location" if persists => match target(args) {
            Target::Path(word) => *dir = location(home, dir, &word),
            Target::Missing => {}
            Target::Unread => *dir = None,
        },
        "popd" | "pop-location" if persists => *dir = None,
        "cd.." if persists => *dir = location(home, dir, &to("..")),
        "cd\\" if persists => *dir = location(home, dir, &to("\\")),
        "cd~" if persists => *dir = location(home, dir, &to("~")),
        drive if persists && drive.len() == 2 && drive.ends_with(':') => *dir = None,
        _ => match shell::called(first).as_str() {
            "git" => reader.found.extend(git(args, dir)),
            program => {
                reader
                    .found
                    .extend(shell::inner_shell(program, args, dir, home, reader.depth))
            }
        },
    }
}

fn git(args: &[Word], dir: &Dir) -> Dir {
    let args: Vec<Word> = args
        .iter()
        .map(|word| Word {
            text: separators(&word.text),
            known: word.known,
        })
        .collect();
    shell::git(&args, dir.clone())
}

fn parameter(word: &Word) -> Option<String> {
    let text = word.text.as_str();
    let name = text
        .strip_prefix("--")
        .or_else(|| text.strip_prefix('-'))
        .or_else(|| text.strip_prefix('/').filter(|name| !name.contains('/')))?;
    word.known.then(|| name.to_ascii_lowercase())
}

fn short_for(name: &str, full: &str, least: usize) -> bool {
    name.len() >= least && full.starts_with(name)
}

fn text_of(words: &[Word], unread: &str, quote_spaces: bool) -> Option<String> {
    match words {
        [] => None,
        [only] => only.known.then(|| only.text.clone()),
        words => Some(
            words
                .iter()
                .map(|word| match word.text.as_str() {
                    _ if !word.known => unread.to_string(),
                    text if quote_spaces && text.contains(char::is_whitespace) => {
                        format!("\"{text}\"")
                    }
                    text => text.to_string(),
                })
                .collect::<Vec<_>>()
                .join(" "),
        ),
    }
}

fn reads_as_itself(words: &[Word]) -> bool {
    words.first().is_some_and(|first| first.text != ".")
        && words.iter().all(|word| {
            word.known
                && !word.text.is_empty()
                && word
                    .text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./\\:".contains(&b))
        })
}

fn one_command(
    words: &[Word],
    mut dir: Dir,
    home: Option<&Path>,
    depth: usize,
) -> Option<Vec<PathBuf>> {
    if depth > DEPTH_LIMIT {
        return None;
    }
    let mut reader = Reader {
        chars: Vec::new(),
        at: 0,
        depth,
        home,
        found: Vec::new(),
    };
    run(&mut reader, words, &mut dir, true);
    Some(reader.found)
}

pub(super) fn command_line(
    mut args: &[Word],
    dir: &Dir,
    home: Option<&Path>,
    depth: usize,
) -> Option<Vec<PathBuf>> {
    let mut dir = dir.clone();
    loop {
        let (first, mut after) = args.split_first()?;
        let name = parameter(first)?;
        if name == "cwa" || short_for(&name, "commandwithargs", 8) {
            let script = text_of(after.get(..1)?, "$_", false)?;
            return read(&script, dir, home, depth + 1);
        }
        if short_for(&name, "command", 1) {
            if reads_as_itself(after) {
                return one_command(after, dir, home, depth + 2);
            }
            return read(&text_of(after, "$_", false)?, dir, home, depth + 1);
        }
        if name == "ec" || short_for(&name, "encodedcommand", 1) || short_for(&name, "file", 1) {
            return None;
        }
        if name == "wd" || short_for(&name, "workingdirectory", 2) {
            dir = location(home, &dir, after.first()?);
            after = &after[1..];
        } else if VALUED_ALIASES.contains(&name.as_str())
            || VALUED_PARAMETERS
                .iter()
                .any(|(full, least)| short_for(&name, full, *least))
        {
            after = after.get(1..).unwrap_or_default();
        }
        args = after;
    }
}

pub(super) fn cmd_line(
    args: &[Word],
    dir: &Dir,
    home: Option<&Path>,
    depth: usize,
) -> Option<Vec<PathBuf>> {
    for (at, word) in args.iter().enumerate() {
        let switch = word.text.strip_prefix('/')?;
        let mut letters = switch.strip_prefix('/').unwrap_or(switch).chars();
        if matches!(letters.next(), Some('c' | 'C' | 'k' | 'K')) {
            let rest = &args[at + 1..];
            let joined_to_switch = Some(letters.as_str()).filter(|text| !text.is_empty());
            let words = match joined_to_switch {
                None => Cow::Borrowed(rest),
                Some(text) => Cow::Owned(
                    std::iter::once(Word {
                        text: text.to_string(),
                        known: word.known,
                    })
                    .chain(rest.iter().cloned())
                    .collect(),
                ),
            };
            return command_prompt(&words, dir.clone(), home, depth + 2);
        }
    }
    None
}

fn command_prompt(
    words: &[Word],
    dir: Dir,
    home: Option<&Path>,
    depth: usize,
) -> Option<Vec<PathBuf>> {
    if depth > DEPTH_LIMIT {
        return None;
    }
    let mut batch = Batch {
        words: Vec::new(),
        word: None,
        dir,
        home,
        depth,
        piped: false,
        redirected: false,
        found: Vec::new(),
    };
    if reads_as_itself(words) {
        execute(&mut batch, words, true)?;
    } else {
        lines(&mut batch, &text_of(words, "%_%", true)?)?;
    }
    Some(batch.found)
}

struct Batch<'a> {
    words: Vec<Word>,
    word: Option<Word>,
    dir: Dir,
    home: Option<&'a Path>,
    depth: usize,
    piped: bool,
    redirected: bool,
    found: Vec<PathBuf>,
}

fn lines(batch: &mut Batch, script: &str) -> Option<()> {
    let mut quoting = false;
    let mut groups = 0_usize;
    let mut chars = script.chars().peekable();
    while let Some(found) = chars.next() {
        match found {
            '"' => {
                quoting = !quoting;
                batch.word.get_or_insert_with(empty);
            }
            '\n' => {
                quoting = false;
                end_command(batch, false)?;
            }
            _ if quoting => literal(batch, found),
            '^' => match chars.next() {
                Some('\r') => {
                    chars.next_if_eq(&'\n');
                }
                Some('\n') | None => {}
                Some(escaped) => literal(batch, escaped),
            },
            ' ' | '\t' | '\r' => {
                if end_word(batch) {
                    while chars.next_if(|next| *next != '\n').is_some() {}
                }
            }
            '&' | '|' => {
                let doubled = chars.next_if_eq(&found).is_some();
                end_command(batch, found == '|' && !doubled)?;
            }
            '(' if batch.words.is_empty() && batch.word.is_none() => groups += 1,
            ')' if groups > 0 => {
                groups -= 1;
                end_command(batch, false)?;
            }
            '<' | '>' => {
                let descriptor = batch.word.as_ref().is_some_and(|word| {
                    word.text.len() == 1 && word.text.chars().all(|c| c.is_ascii_digit())
                });
                if descriptor {
                    batch.word = None;
                } else {
                    end_word(batch);
                }
                while chars.next_if(|next| matches!(next, '>' | '&')).is_some() {}
                batch.redirected = true;
            }
            other => literal(batch, other),
        }
    }
    end_command(batch, false)
}

fn empty() -> Word {
    Word {
        text: String::new(),
        known: true,
    }
}

fn literal(batch: &mut Batch, found: char) {
    let word = batch.word.get_or_insert_with(empty);
    word.known &= found != '%';
    word.text.push(found);
}

fn end_word(batch: &mut Batch) -> bool {
    let Some(word) = batch.word.take() else {
        return false;
    };
    if std::mem::take(&mut batch.redirected) {
        return false;
    }
    let remark = batch.words.is_empty()
        && (word.text.eq_ignore_ascii_case("rem") || word.text.starts_with(':'));
    if !remark {
        batch.words.push(word);
    }
    remark
}

fn end_command(batch: &mut Batch, pipe: bool) -> Option<()> {
    end_word(batch);
    let persists = !(batch.piped || pipe);
    batch.piped = pipe;
    batch.redirected = false;
    let words = std::mem::take(&mut batch.words);
    execute(batch, &words, persists)
}

fn folder(dir: &Dir, to: &str) -> Dir {
    let text = separators(to);
    shell::joined(dir, &Word { text, known: true })
}

fn execute(batch: &mut Batch, words: &[Word], persists: bool) -> Option<()> {
    let words = match words.split_first() {
        Some((first, rest)) if first.text.eq_ignore_ascii_case("call") => rest,
        _ => words,
    };
    let Some((first, args)) = words.split_first() else {
        return Some(());
    };
    if !first.known {
        return Some(());
    }
    let command = first.text.trim_start_matches('@');
    let glued = ["cd..", "cd\\"].iter().any(|prefix| {
        command
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    });
    if glued {
        if persists {
            batch.dir = folder(&batch.dir, &command[2..]);
        }
        return Some(());
    }
    let name = shell::called(&Word {
        text: command.to_string(),
        known: true,
    });
    match name.as_str() {
        "cd" | "chdir" | "pushd" if persists => {
            let to: Vec<&Word> = args
                .iter()
                .filter(|word| !word.text.eq_ignore_ascii_case("/d"))
                .collect();
            if !to.is_empty() {
                let text: Vec<&str> = to.iter().map(|word| word.text.as_str()).collect();
                batch.dir = to
                    .iter()
                    .all(|word| word.known)
                    .then(|| folder(&batch.dir, &text.join(" ")))
                    .flatten();
            }
        }
        "popd" if persists => batch.dir = None,
        "set"
            if args.iter().any(|word| {
                word.text
                    .split_once('=')
                    .is_some_and(|(name, _)| shell::moves_repository(&name.to_ascii_uppercase()))
            }) =>
        {
            return None
        }
        "git" => batch.found.extend(git(args, &batch.dir)),
        drive if persists && drive.len() == 2 && drive.ends_with(':') => batch.dir = None,
        program => batch.found.extend(shell::inner_shell(
            program,
            args,
            &batch.dir,
            batch.home,
            batch.depth,
        )),
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::gated_directories;

    const PIECES: [&str; 48] = [
        "'", "\"", "@'", "\n'@", "@\"", "\n\"@", "`", "$", "$(", "${", "@(", "@{", "(", ")", "{",
        "}", "<#", "#>", "#", "<", ">", "2>", "&", "&&", "|", "||", ";", "\n", " ", "-", "--%",
        "git", "commit", "cd", "-Path", "if", "else", "=", "\\", ".", "..", "~", "*", ":", "é",
        "‘", "”", "\r",
    ];

    #[test]
    fn no_mix_of_the_marks_it_reads_panics_it() {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        for _ in 0..50_000 {
            let script: String = (0..24)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    PIECES[usize::try_from(state % 48).unwrap_or_default()]
                })
                .collect();
            gated_directories(&script, Path::new("/nonexistent"), Some(Path::new("/h")));
        }
    }
}
