use crate::hook::platform::is_executable;
use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Hook {
    pub argv: Vec<String>,
    pub program: PathBuf,
    pub reference_stub: bool,
}

impl Hook {
    pub fn invocation(&self, harness: &str, event: &str) -> Vec<String> {
        let mut argv = self.argv.clone();
        argv.push(harness.to_string());
        argv.push(event.to_string());
        argv
    }

    pub fn describe(&self) -> String {
        self.argv.join(" ")
    }
}

pub fn split_command(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => match chars.next() {
                Some(next @ ('"' | '\\')) => current.push(next),
                Some(next) => {
                    current.push('\\');
                    current.push(next);
                }
                None => return Err("trailing backslash".to_string()),
            },
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (None, '\\') => match chars.next() {
                Some(next) => {
                    current.push(next);
                    started = true;
                }
                None => return Err("trailing backslash".to_string()),
            },
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".to_string());
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

pub fn find_program(program: &str, path_var: Option<&str>) -> Option<PathBuf> {
    if program.contains('/') || program.contains(std::path::MAIN_SEPARATOR) {
        let candidate = Path::new(program);
        return is_executable(candidate).then(|| candidate.to_path_buf());
    }
    let path_var = path_var?;
    env::split_paths(path_var)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

pub fn resolve(command: &str) -> Result<Hook, String> {
    let mut argv = split_command(command)?;
    let Some(program) = argv.first() else {
        return Err("the hook command is empty".to_string());
    };
    let path_var = env::var("PATH").ok();
    match find_program(program, path_var.as_deref()) {
        Some(found) => {
            let absolute = std::path::absolute(&found).unwrap_or(found);
            argv[0] = absolute.to_string_lossy().into_owned();
            Ok(Hook {
                argv,
                program: absolute,
                reference_stub: false,
            })
        }
        None => Err(format!("`{program}` is not an executable file or on PATH")),
    }
}

pub fn from_options(command: Option<&str>, use_stub: bool) -> Result<Hook, String> {
    match (command, use_stub) {
        (Some(text), false) => resolve(text),
        (None, true) => reference_stub(),
        (None, false) => Err("--hook-cmd is absent".to_string()),
        (Some(_), true) => Err("--hook-cmd and --reference-stub are exclusive".to_string()),
    }
}

fn reference_stub() -> Result<Hook, String> {
    let exe = env::current_exe().map_err(|error| format!("cannot locate this binary: {error}"))?;
    Ok(Hook {
        argv: vec![
            exe.to_string_lossy().into_owned(),
            "hook".to_string(),
            "stub".to_string(),
        ],
        program: exe,
        reference_stub: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        split_command(text).unwrap()
    }

    #[test]
    fn plain_words_split_on_whitespace() {
        assert_eq!(words("napl hook  --fast"), vec!["napl", "hook", "--fast"]);
    }

    #[test]
    fn quotes_group_words_and_keep_inner_spaces() {
        assert_eq!(
            words(r#"sh -c 'cat > /dev/null; exit 1' "a b""#),
            vec!["sh", "-c", "cat > /dev/null; exit 1", "a b"]
        );
    }

    #[test]
    fn an_empty_quoted_word_is_kept() {
        assert_eq!(words("run '' x"), vec!["run", "", "x"]);
    }

    #[test]
    fn backslash_escapes_a_space_and_a_double_quote_inside_quotes() {
        assert_eq!(words(r"a\ b c"), vec!["a b", "c"]);
        assert_eq!(words(r#""say \"hi\"""#), vec![r#"say "hi""#]);
    }

    #[test]
    fn an_unterminated_quote_is_an_error() {
        assert!(split_command("sh -c 'oops").is_err());
        assert!(split_command("oops\\").is_err());
    }

    #[test]
    fn an_empty_command_has_no_program() {
        assert!(resolve("   ").is_err());
        assert!(resolve("").is_err());
    }

    #[test]
    fn a_missing_program_is_reported_by_name() {
        let message = resolve("/definitely/not/here --flag").unwrap_err();
        assert!(message.contains("/definitely/not/here"), "{message}");
        assert!(resolve("napl-bench-no-such-program-xyz").is_err());
    }

    #[test]
    fn sh_resolves_through_path() {
        let hook = resolve("sh -c true").unwrap();
        assert!(hook.program.is_absolute());
        assert!(!hook.reference_stub);
        let invocation = hook.invocation("codex", "stop");
        assert_eq!(invocation[0], hook.program.to_string_lossy());
        assert_eq!(&invocation[1..], ["-c", "true", "codex", "stop"]);
    }

    #[test]
    fn a_missing_hook_command_is_sut_absent_material() {
        assert!(from_options(None, false).is_err());
        assert!(from_options(Some("sh"), true).is_err());
        assert!(from_options(Some("/definitely/not/here"), false).is_err());
        assert!(from_options(Some("sh -c true"), false).is_ok());
    }

    #[test]
    fn the_reference_stub_is_this_binary_with_the_stub_subcommand() {
        let hook = from_options(None, true).unwrap();
        assert!(hook.reference_stub);
        assert_eq!(&hook.argv[1..], ["hook", "stub"]);
    }

    #[test]
    fn a_directory_is_not_a_program() {
        assert!(find_program("/", None).is_none());
        assert!(find_program("ls", None).is_none());
    }
}
