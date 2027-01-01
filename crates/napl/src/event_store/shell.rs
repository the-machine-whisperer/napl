use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::powershell;

pub(super) const DEPTH_LIMIT: usize = 32;
pub(super) const PATH_LIMIT: usize = 4096;
const RESERVED: [&str; 12] = [
    "if", "then", "else", "elif", "do", "while", "until", "!", "{", "}", "fi", "done",
];
const SHELLS: [&str; 4] = ["sh", "bash", "zsh", "dash"];
const PLAIN_GIT_OPTIONS: [&str; 10] = [
    "--no-pager",
    "-p",
    "--paginate",
    "-P",
    "--no-optional-locks",
    "--no-replace-objects",
    "--no-lazy-fetch",
    "--no-advice",
    "--literal-pathspecs",
    "--icase-pathspecs",
];
const COMMIT_VALUES: [&str; 11] = [
    "-m",
    "-F",
    "-C",
    "-c",
    "-t",
    "--message",
    "--file",
    "--template",
    "--author",
    "--date",
    "--reuse-message",
];
const PUSH_VALUES: [&str; 2] = ["-o", "--push-option"];

pub(super) type Dir = Option<PathBuf>;

#[derive(Debug, Clone)]
pub(super) struct Word {
    pub(super) text: String,
    pub(super) known: bool,
}

struct Heredoc {
    end: String,
    tabs: bool,
}

struct Reader<'a> {
    chars: Vec<char>,
    at: usize,
    depth: usize,
    home: Option<&'a Path>,
    heredocs: Vec<Heredoc>,
    found: Vec<PathBuf>,
}

pub fn gated_directories(script: &str, start: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    existing(read(script, Some(start.to_path_buf()), home, 0).unwrap_or_default())
}

fn read(script: &str, dir: Dir, home: Option<&Path>, depth: usize) -> Option<Vec<PathBuf>> {
    let mut reader = reader_of(script, home, depth);
    list(&mut reader, None, dir)?;
    Some(reader.found)
}

pub(super) fn existing(mut found: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeMap::new();
    found.retain(|dir| {
        *seen
            .entry(dir.as_os_str().to_os_string())
            .or_insert_with(|| dir.is_dir())
    });
    found
}

fn reader_of<'a>(script: &str, home: Option<&'a Path>, depth: usize) -> Reader<'a> {
    Reader {
        chars: script.chars().collect(),
        at: 0,
        depth,
        home,
        heredocs: Vec::new(),
        found: Vec::new(),
    }
}

fn peek(reader: &Reader, ahead: usize) -> Option<char> {
    reader.chars.get(reader.at + ahead).copied()
}

fn take(reader: &mut Reader) -> Option<char> {
    let found = peek(reader, 0);
    reader.at += usize::from(found.is_some());
    found
}

fn ends_word(found: Option<char>) -> bool {
    matches!(
        found,
        None | Some(' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')')
    )
}

fn nested(script: &str, reader: &mut Reader, dir: Dir) -> Option<()> {
    if reader.depth >= DEPTH_LIMIT {
        return None;
    }
    reader
        .found
        .append(&mut read(script, dir, reader.home, reader.depth + 1)?);
    Some(())
}

fn list(reader: &mut Reader, closer: Option<char>, mut dir: Dir) -> Option<()> {
    reader.depth += 1;
    if reader.depth > DEPTH_LIMIT {
        return None;
    }
    let mut words: Vec<Word> = Vec::new();
    let mut plain = false;
    let mut piped = false;
    loop {
        match peek(reader, 0) {
            None => {
                if closer.is_some() {
                    return None;
                }
                run(reader, &words, &mut dir, !piped)?;
                break;
            }
            Some(' ' | '\t' | '\r') => reader.at += 1,
            Some('\\') if peek(reader, 1) == Some('\n') => reader.at += 2,
            Some('#') => {
                while !matches!(peek(reader, 0), None | Some('\n')) {
                    reader.at += 1;
                }
            }
            Some(')') => {
                closer?;
                reader.at += 1;
                run(reader, &words, &mut dir, !piped)?;
                break;
            }
            Some('(') => {
                if plain {
                    return None;
                }
                reader.at += 1;
                list(reader, Some(')'), dir.clone())?;
            }
            Some(separator @ ('\n' | ';' | '&' | '|')) => {
                if separator == '&' && peek(reader, 1) == Some('>') {
                    redirect(reader, &dir)?;
                    continue;
                }
                let doubled = matches!(separator, '&' | '|') && peek(reader, 1) == Some(separator);
                let pipe = separator == '|' && !doubled;
                let background = separator == '&' && !doubled;
                reader.at += 1 + usize::from(doubled);
                run(reader, &words, &mut dir, !(piped || pipe || background))?;
                if !words.is_empty() || separator != '\n' {
                    piped = pipe;
                }
                words.clear();
                plain = false;
                if separator == '\n' {
                    heredoc_bodies(reader);
                }
            }
            Some('<' | '>') => redirect(reader, &dir)?,
            Some(_) => {
                let word = word(reader, &dir)?;
                let descriptor = matches!(peek(reader, 0), Some('<' | '>'))
                    && word.text.chars().all(|c| c.is_ascii_digit());
                if !descriptor {
                    plain |= !RESERVED.contains(&word.text.as_str());
                    words.push(word);
                }
            }
        }
    }
    reader.depth -= 1;
    Some(())
}

fn blanks(reader: &mut Reader) {
    while matches!(peek(reader, 0), Some(' ' | '\t')) {
        reader.at += 1;
    }
}

fn redirect(reader: &mut Reader, dir: &Dir) -> Option<()> {
    if peek(reader, 1) == Some('(') && peek(reader, 0) != Some('&') {
        reader.at += 2;
        return list(reader, Some(')'), dir.clone());
    }
    let here = peek(reader, 0) == Some('<') && peek(reader, 1) == Some('<');
    if here && peek(reader, 2) != Some('<') {
        reader.at += 2;
        let tabs = peek(reader, 0) == Some('-');
        reader.at += usize::from(tabs);
        blanks(reader);
        let end = word(reader, dir)?.text;
        reader.heredocs.push(Heredoc { end, tabs });
        return Some(());
    }
    reader.at += if here { 3 } else { 1 };
    while matches!(peek(reader, 0), Some('>' | '&' | '|')) {
        reader.at += 1;
    }
    blanks(reader);
    word(reader, dir).map(|_| ())
}

fn heredoc_bodies(reader: &mut Reader) {
    let mut line_end = None;
    for heredoc in std::mem::take(&mut reader.heredocs) {
        while reader.at < reader.chars.len() {
            let end = match line_end.filter(|end| *end >= reader.at) {
                Some(end) => end,
                None => newline_from(reader),
            };
            line_end = Some(end);
            let mut rest = reader.at;
            while heredoc.tabs && peek_at(reader, rest, end) == Some('\t') {
                rest += 1;
            }
            let matched = heredoc.end.chars().all(|expected| {
                let found = peek_at(reader, rest, end) == Some(expected);
                rest += usize::from(found);
                found
            });
            if matched && peek_at(reader, rest, end) == Some(')') {
                reader.at = rest;
                break;
            }
            reader.at = reader.chars.len().min(end + 1);
            if matched && reader.chars[rest..end].iter().all(|c| c.is_whitespace()) {
                break;
            }
        }
    }
}

fn newline_from(reader: &Reader) -> usize {
    reader.chars[reader.at..]
        .iter()
        .position(|found| *found == '\n')
        .map_or(reader.chars.len(), |ahead| reader.at + ahead)
}

fn peek_at(reader: &Reader, at: usize, end: usize) -> Option<char> {
    (at < end).then(|| reader.chars[at])
}

fn word(reader: &mut Reader, dir: &Dir) -> Option<Word> {
    let mut word = Word {
        text: String::new(),
        known: true,
    };
    let start = reader.at;
    if peek(reader, 0) == Some('~') && (peek(reader, 1) == Some('/') || ends_word(peek(reader, 1)))
    {
        match reader.home.and_then(Path::to_str) {
            Some(home) => {
                word.text.push_str(home);
                reader.at += 1;
            }
            None => word.known = false,
        }
    }
    while let Some(found) = peek(reader, 0).filter(|found| !ends_word(Some(*found))) {
        reader.at += 1;
        match found {
            '\'' => loop {
                match take(reader)? {
                    '\'' => break,
                    inside => word.text.push(inside),
                }
            },
            '"' => double_quoted(reader, &mut word, dir)?,
            '\\' => match take(reader) {
                Some('\n') | None => {}
                Some(escaped) => word.text.push(escaped),
            },
            '$' => expansion(reader, &mut word, dir, false)?,
            '`' => backticks(reader, &mut word, dir)?,
            '*' | '?' | '[' => {
                word.known = false;
                word.text.push(found);
            }
            other => word.text.push(other),
        }
    }
    (reader.at > start).then_some(word)
}

fn double_quoted(reader: &mut Reader, word: &mut Word, dir: &Dir) -> Option<()> {
    loop {
        match take(reader)? {
            '"' => return Some(()),
            '\\' => match take(reader)? {
                '\n' => {}
                escaped @ ('$' | '`' | '"' | '\\') => word.text.push(escaped),
                other => {
                    word.text.push('\\');
                    word.text.push(other);
                }
            },
            '$' => expansion(reader, word, dir, true)?,
            '`' => backticks(reader, word, dir)?,
            other => word.text.push(other),
        }
    }
}

fn balanced(reader: &mut Reader, open: char, close: char) -> Option<()> {
    let mut depth = 0_usize;
    loop {
        let found = take(reader)?;
        if found == open {
            depth += 1;
        } else if found == close {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(());
            }
        }
    }
}

fn expansion(reader: &mut Reader, word: &mut Word, dir: &Dir, quoted: bool) -> Option<()> {
    match peek(reader, 0) {
        Some('(') if peek(reader, 1) == Some('(') => balanced(reader, '(', ')')?,
        Some('(') => {
            reader.at += 1;
            list(reader, Some(')'), dir.clone())?;
        }
        Some('{') => balanced(reader, '{', '}')?,
        Some('\'') if !quoted => {
            reader.at += 1;
            loop {
                match take(reader)? {
                    '\'' => break,
                    '\\' => {
                        take(reader)?;
                    }
                    _ => {}
                }
            }
        }
        Some(found) if found.is_ascii_alphanumeric() || "_@*#?!$-".contains(found) => {
            reader.at += 1;
            while (found.is_ascii_alphabetic() || found == '_')
                && peek(reader, 0).is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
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

fn backticks(reader: &mut Reader, word: &mut Word, dir: &Dir) -> Option<()> {
    let mut inner = String::new();
    loop {
        match take(reader)? {
            '`' => break,
            '\\' => inner.push(take(reader)?),
            other => inner.push(other),
        }
    }
    word.known = false;
    nested(&inner, reader, dir.clone())
}

fn assigned(word: &Word) -> Option<&str> {
    let (name, _) = word.text.split_once('=')?;
    let name = name.strip_suffix('+').unwrap_or(name);
    let first = name.chars().next()?;
    (!first.is_ascii_digit() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(name)
}

pub(super) fn moves_repository(name: &str) -> bool {
    matches!(name, "GIT_DIR" | "GIT_WORK_TREE")
}

fn program(word: &Word) -> &str {
    if !word.known {
        return "";
    }
    word.text.rsplit('/').next().unwrap_or_default()
}

pub(super) fn joined(dir: &Dir, to: &Word) -> Dir {
    if !to.known {
        return None;
    }
    let found = match to.text.as_str() {
        "." | "./" => dir.clone(),
        text if Path::new(text).is_absolute() => Some(PathBuf::from(text)),
        text => dir.as_ref().map(|dir| dir.join(text)),
    };
    found.filter(|found| found.as_os_str().len() <= PATH_LIMIT)
}

pub(super) fn called(word: &Word) -> String {
    if !word.known {
        return String::new();
    }
    let name = word.text.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut name = name.to_ascii_lowercase();
    if name.ends_with(".exe") {
        name.truncate(name.len() - ".exe".len());
    }
    name
}

fn posix_script(args: &[Word]) -> Option<&Word> {
    let flag = args.iter().position(|word| {
        word.text.starts_with('-') && !word.text.starts_with("--") && word.text.contains('c')
    })?;
    args.get(flag + 1).filter(|script| script.known)
}

pub(super) fn inner_shell(
    name: &str,
    args: &[Word],
    dir: &Dir,
    home: Option<&Path>,
    depth: usize,
) -> Vec<PathBuf> {
    if depth >= DEPTH_LIMIT {
        return Vec::new();
    }
    let found = match name {
        "pwsh" | "powershell" => powershell::command_line(args, dir, home, depth),
        "cmd" => powershell::cmd_line(args, dir, home, depth),
        shell if SHELLS.contains(&shell) => {
            posix_script(args).and_then(|script| read(&script.text, dir.clone(), home, depth + 1))
        }
        _ => None,
    };
    found.unwrap_or_default()
}

fn skip_options<'a>(mut words: &'a [Word], valued: &[&str]) -> &'a [Word] {
    while let Some(first) = words.first().filter(|word| word.text.starts_with('-')) {
        let skipped = 1 + usize::from(valued.contains(&first.text.as_str()));
        words = words.get(skipped..).unwrap_or_default();
    }
    words
}

fn run(reader: &mut Reader, words: &[Word], dir: &mut Dir, persists: bool) -> Option<()> {
    if words.is_empty() {
        return Some(());
    }
    let mut words = words;
    let mut local = dir.clone();
    loop {
        let Some(first) = words.first() else {
            return Some(());
        };
        if let Some(name) = assigned(first) {
            if moves_repository(name) {
                return Some(());
            }
            words = &words[1..];
            continue;
        }
        let rest = &words[1..];
        words = match program(first) {
            name if RESERVED.contains(&name) => rest,
            "time" | "exec" | "nohup" | "builtin" => skip_options(rest, &["-a"]),
            "command" => {
                if rest.first().is_some_and(|word| {
                    word.text.starts_with('-') && word.text.contains(['v', 'V'])
                }) {
                    return Some(());
                }
                skip_options(rest, &[])
            }
            "nice" => skip_options(rest, &["-n"]),
            "timeout" => skip_options(rest, &["-s", "-k", "--signal", "--kill-after"])
                .get(1..)
                .unwrap_or_default(),
            "env" => {
                let mut rest = rest;
                loop {
                    let Some(next) = rest.first() else {
                        break rest;
                    };
                    if let Some(name) = assigned(next) {
                        if moves_repository(name) {
                            return Some(());
                        }
                        rest = &rest[1..];
                        continue;
                    }
                    match next.text.as_str() {
                        "-i" | "-" | "--ignore-environment" => rest = &rest[1..],
                        "-u" | "--unset" => rest = rest.get(2..).unwrap_or_default(),
                        "-C" => {
                            local = joined(&local, rest.get(1)?);
                            rest = rest.get(2..).unwrap_or_default();
                        }
                        option if option.starts_with('-') => return Some(()),
                        _ => break rest,
                    }
                }
            }
            _ => break,
        };
    }
    let (first, args) = words.split_first()?;
    match program(first) {
        "cd" | "pushd" if persists => {
            let target = args
                .iter()
                .find(|word| !matches!(word.text.as_str(), "-L" | "-P" | "-e" | "--"));
            *dir = match target {
                None => reader.home.map(Path::to_path_buf),
                Some(word) if word.text == "-" => None,
                Some(word) => joined(&local, word),
            };
        }
        "popd" if persists => *dir = None,
        name if SHELLS.contains(&name) => {
            if let Some(script) = posix_script(args) {
                nested(&script.text, reader, local)?;
            }
        }
        "git" => reader.found.extend(git(args, local)),
        _ => reader.found.extend(inner_shell(
            &called(first),
            args,
            &local,
            reader.home,
            reader.depth,
        )),
    }
    Some(())
}

pub(super) fn git(args: &[Word], mut dir: Dir) -> Dir {
    let mut rest = args;
    loop {
        let (first, after) = rest.split_first()?;
        match first.text.as_str() {
            "-C" => {
                let (path, after) = after.split_first()?;
                dir = joined(&dir, path);
                rest = after;
            }
            "-c" => rest = after.get(1..).unwrap_or_default(),
            option if PLAIN_GIT_OPTIONS.contains(&option) || option.starts_with("--exec-path=") => {
                rest = after;
            }
            "commit" | "push" if first.known => {
                return dir.filter(|_| !rehearsal(&first.text, after));
            }
            _ => return None,
        }
    }
}

fn rehearsal(command: &str, args: &[Word]) -> bool {
    let commit = command == "commit";
    let valued: &[&str] = if commit { &COMMIT_VALUES } else { &PUSH_VALUES };
    let mut args = args.iter();
    while let Some(word) = args.next() {
        let text = word.text.as_str();
        let cluster = text.len() > 1 && text.starts_with('-') && !text.starts_with("--");
        match text {
            "--" => break,
            "-h" | "--help" | "--dry-run" => return true,
            "--short" | "--porcelain" | "--long" if commit => return true,
            "-n" if !commit => return true,
            _ => {}
        }
        if valued.contains(&text)
            || (commit && cluster && text.ends_with(['m', 'F', 'C', 'c', 't']))
        {
            args.next();
        }
    }
    false
}
