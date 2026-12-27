use super::presence::{environment_pairs, is_harness_word, marker_names, Facts, MAX_ANCESTORS};

const SESSION_PROGRAMS: [&str; 7] = [
    "/usr/bin/login",
    "/usr/bin/su",
    "/usr/bin/sudo",
    "/usr/libexec/sshd-auth",
    "/usr/libexec/sshd-keygen-wrapper",
    "/usr/libexec/sshd-session",
    "/usr/sbin/sshd",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arguments<'a> {
    pub words: Vec<String>,
    pub strings: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ancestor {
    pub parent: u32,
    pub name: String,
    pub superuser: bool,
    pub executable: Option<String>,
    pub words: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    pub found: Vec<String>,
    pub complete: bool,
}

pub fn c_string(bytes: &[u8]) -> String {
    let text = bytes.split(|byte| *byte == 0).next().unwrap_or(bytes);
    String::from_utf8_lossy(text).into_owned()
}

pub fn parse_arguments(raw: &[u8]) -> Option<Arguments<'_>> {
    let (head, rest) = raw.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*head)).ok()?;
    if rest.last() != Some(&0) {
        return None;
    }
    let path_end = rest
        .iter()
        .position(|byte| *byte == 0)
        .filter(|end| *end > 0)?;
    let padded = rest.get(path_end..)?;
    let start = padded
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(padded.len());
    let strings = padded.get(start..)?;
    let wanted = count.min(2);
    let words: Vec<String> = strings
        .split_inclusive(|byte| *byte == 0)
        .take(wanted)
        .map(c_string)
        .collect();
    (words.len() == wanted).then_some(Arguments { words, strings })
}

fn is_session_program(process: &Ancestor) -> bool {
    process.superuser
        && process
            .executable
            .as_deref()
            .is_some_and(|path| SESSION_PROGRAMS.contains(&path))
}

pub fn walk_ancestors(start: u32, mut read: impl FnMut(u32) -> Option<Ancestor>) -> Chain {
    let mut found = Vec::new();
    let mut complete = true;
    let Some(own) = read(start) else {
        return Chain {
            found,
            complete: false,
        };
    };
    let mut pid = own.parent;
    for _ in 0..MAX_ANCESTORS {
        if pid <= 1 {
            return Chain { found, complete };
        }
        let Some(process) = read(pid) else {
            break;
        };
        let harness = is_harness_word(&process.name)
            || process
                .words
                .iter()
                .flatten()
                .any(|word| is_harness_word(word));
        if harness {
            found.push(format!("{}:{pid}", process.name));
        } else if process.words.is_none() && !is_session_program(&process) {
            complete = false;
        }
        if process.parent == pid {
            break;
        }
        pid = process.parent;
    }
    Chain {
        found,
        complete: false,
    }
}

pub fn darwin_facts(own: Option<&[u8]>, chain: Chain) -> Facts {
    let arguments = own.and_then(parse_arguments);
    let markers = arguments
        .as_ref()
        .map(|arguments| marker_names(&environment_pairs(arguments.strings)))
        .unwrap_or_default();
    let judged = chain.complete || !chain.found.is_empty() || !markers.is_empty();
    Facts {
        verifiable: arguments.is_some() && judged,
        markers,
        ancestors: chain.found,
    }
}
