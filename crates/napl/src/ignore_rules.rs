use std::path::Path;

use crate::disk::io;
use crate::error::Result;
use crate::git::enclosing_repository;
use crate::workspace::vanished;

pub(crate) const IGNORE_FILE: &str = ".gitignore";

#[derive(Debug, Clone)]
struct Rule {
    pattern: Vec<Vec<char>>,
    negated: bool,
    dir_only: bool,
}

#[derive(Debug, Clone)]
struct Layer {
    below: String,
    above: String,
    rules: Vec<Rule>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Ignores {
    layers: Vec<Layer>,
}

impl Ignores {
    pub(crate) fn at_root(root: &Path) -> Result<Self> {
        let mut ignores = Self::outside(root)?;
        ignores.enter(root, "")?;
        Ok(ignores)
    }

    pub(crate) fn enter(&mut self, root: &Path, dir: &str) -> Result<()> {
        let rules = read_rules(&root.join(dir))?;
        if !rules.is_empty() {
            let below = if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            };
            self.layers.push(Layer {
                below,
                above: String::new(),
                rules,
            });
        }
        Ok(())
    }

    pub(crate) fn ignored(&self, path: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for layer in &self.layers {
            let Some(rest) = path.strip_prefix(&layer.below) else {
                continue;
            };
            let relative = format!("{}{rest}", layer.above);
            let segments: Vec<Vec<char>> = relative
                .split('/')
                .map(|part| part.chars().collect())
                .collect();
            for rule in &layer.rules {
                if (is_dir || !rule.dir_only) && path_matches(&rule.pattern, &segments) {
                    ignored = !rule.negated;
                }
            }
        }
        ignored
    }

    fn outside(root: &Path) -> Result<Self> {
        let mut layers = Vec::new();
        let Ok(full) = std::fs::canonicalize(root) else {
            return Ok(Self::default());
        };
        let Some(repository) = enclosing_repository(&full) else {
            return Ok(Self::default());
        };
        let Ok(within) = full.strip_prefix(&repository) else {
            return Ok(Self::default());
        };
        let parts: Vec<String> = within
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        for depth in 0..parts.len() {
            let dir = parts[..depth]
                .iter()
                .fold(repository.clone(), |dir, part| dir.join(part));
            let rules = read_rules(&dir)?;
            if !rules.is_empty() {
                layers.push(Layer {
                    below: String::new(),
                    above: format!("{}/", parts[depth..].join("/")),
                    rules,
                });
            }
        }
        let outer = Self { layers };
        let workspace_ignored = outer.layers.iter().any(|layer| {
            let segments: Vec<Vec<char>> = layer
                .above
                .trim_end_matches('/')
                .split('/')
                .map(|part| part.chars().collect())
                .collect();
            (1..=segments.len()).any(|length| {
                layer.rules.iter().fold(false, |ignored, rule| {
                    if path_matches(&rule.pattern, &segments[..length]) {
                        !rule.negated
                    } else {
                        ignored
                    }
                })
            })
        });
        Ok(if workspace_ignored {
            Self::default()
        } else {
            outer
        })
    }
}

fn read_rules(dir: &Path) -> Result<Vec<Rule>> {
    let path = dir.join(IGNORE_FILE);
    if !std::fs::symlink_metadata(&path).is_ok_and(|found| found.is_file()) {
        return Ok(Vec::new());
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if vanished(&e) => return Ok(Vec::new()),
        Err(e) => return Err(io(&path, &e)),
    };
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(parse_rule)
        .collect())
}

fn parse_rule(line: &str) -> Option<Rule> {
    let mut text = line.trim_end_matches('\r');
    while text.ends_with(' ') && !text.ends_with("\\ ") {
        text = &text[..text.len() - 1];
    }
    if text.starts_with('#') {
        return None;
    }
    let (negated, text) = match text.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (dir_only, text) = match text.strip_suffix('/') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let anchored = text.contains('/');
    let text = text.strip_prefix('/').unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    let mut pattern: Vec<Vec<char>> = text.split('/').map(|part| part.chars().collect()).collect();
    if !anchored {
        pattern.insert(0, vec!['*', '*']);
    }
    if pattern.len() > 1 && pattern.last().is_some_and(|part| part == &['*', '*']) {
        pattern.push(vec!['*']);
    }
    Some(Rule {
        pattern,
        negated,
        dir_only,
    })
}

fn path_matches(pattern: &[Vec<char>], segments: &[Vec<char>]) -> bool {
    match pattern.split_first() {
        None => segments.is_empty(),
        Some((first, rest)) if first == &['*', '*'] => {
            if rest.iter().any(|part| part == &['*', '*']) {
                (0..=segments.len()).any(|skipped| path_matches(rest, &segments[skipped..]))
            } else {
                segments
                    .len()
                    .checked_sub(rest.len())
                    .is_some_and(|skipped| path_matches(rest, &segments[skipped..]))
            }
        }
        Some((first, rest)) => segments.split_first().is_some_and(|(segment, others)| {
            name_matches(first, segment) && path_matches(rest, others)
        }),
    }
}

fn name_matches(pattern: &[char], text: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('*', rest))
            if !rest
                .iter()
                .any(|found| matches!(found, '*' | '?' | '[' | '\\')) =>
        {
            text.ends_with(rest)
        }
        Some(('*', rest)) => (0..=text.len()).any(|taken| name_matches(rest, &text[taken..])),
        Some(('?', rest)) => !text.is_empty() && name_matches(rest, &text[1..]),
        Some(('\\', rest)) => rest.split_first().is_some_and(|(want, rest)| {
            text.first() == Some(want) && name_matches(rest, &text[1..])
        }),
        Some(('[', rest)) => match class(rest) {
            Some((negated, members, after)) => text.first().is_some_and(|found| {
                in_class(members, *found) != negated && name_matches(after, &text[1..])
            }),
            None => text.first() == Some(&'[') && name_matches(rest, &text[1..]),
        },
        Some((want, rest)) => text.first() == Some(want) && name_matches(rest, &text[1..]),
    }
}

fn class(body: &[char]) -> Option<(bool, &[char], &[char])> {
    let negated = matches!(body.first(), Some('!' | '^'));
    let start = usize::from(negated);
    let close = body
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, found)| **found == ']')?
        .0;
    Some((negated, &body[start..close], &body[close + 1..]))
}

fn in_class(members: &[char], found: char) -> bool {
    match members {
        [] => false,
        [low, '-', high, rest @ ..] => (*low..=*high).contains(&found) || in_class(rest, found),
        [only, rest @ ..] => *only == found || in_class(rest, found),
    }
}
