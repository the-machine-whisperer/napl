mod common;
#[cfg(unix)]
#[path = "common/repo.rs"]
mod repo;

#[cfg(unix)]
mod reads {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use napl::event_store::{powershell, shell};
    use serde_json::{json, Value};

    use crate::common::{scratch, write, Scratch};
    use crate::repo::{run, workspace, NAPL};

    type Read = fn(&str, &Path, Option<&Path>) -> Vec<PathBuf>;

    const BOTH: [(&str, Read); 2] = [
        ("sh", shell::gated_directories),
        ("powershell", powershell::gated_directories),
    ];
    const SH: [(&str, Read); 1] = [("sh", shell::gated_directories)];
    const POWERSHELL: [(&str, Read); 1] = [("powershell", powershell::gated_directories)];
    const GENEROUS: Duration = Duration::from_secs(10);

    fn tree(label: &str) -> (Scratch, PathBuf) {
        let scratch = scratch(label);
        let here = scratch.root.join("main");
        std::fs::create_dir_all(here.join("sub/deep")).unwrap();
        (scratch, here)
    }

    fn set(dirs: impl IntoIterator<Item = PathBuf>) -> BTreeSet<PathBuf> {
        dirs.into_iter().collect()
    }

    fn wrong(
        here: &Path,
        readers: &[(&str, Read)],
        table: &[(&str, &[&str])],
    ) -> Vec<(String, String, BTreeSet<PathBuf>)> {
        let mut wrong = Vec::new();
        for (command, dirs) in table {
            let expected = set(dirs.iter().map(|dir| here.join(dir)));
            for (name, read) in readers {
                let found = set(read(command, here, Some(here)));
                if found != expected {
                    wrong.push((name.to_string(), command.to_string(), found));
                }
            }
        }
        wrong
    }

    #[test]
    fn l4_both_readers_find_the_commit_inside_a_shell() {
        let (_scratch, here) = tree("reads-both");
        let table: &[(&str, &[&str])] = &[
            ("sh -c 'git commit -m x'", &["."]),
            ("bash -c 'git push'", &["."]),
            ("zsh -c 'cd sub && git commit -m x'", &["sub"]),
            ("dash -ec 'git push'", &["."]),
            ("bash -lc 'git commit -m x'", &["."]),
            ("bash -o pipefail -c 'git push'", &["."]),
            ("bash.exe -c 'git push'", &["."]),
            ("/usr/bin/bash -lc 'git push'", &["."]),
            (
                r"& 'C:\Program Files\Git\bin\bash.exe' -c 'git push'",
                &["."],
            ),
            ("cd sub && bash -c 'git push'", &["sub"]),
            ("bash -c 'cd sub'; git push", &["."]),
            ("pwsh -c 'git commit -m x'", &["."]),
            ("powershell -Command 'git push'", &["."]),
            (
                r#"powershell -NoProfile -ExecutionPolicy Bypass -Command "cd sub; git commit -m x""#,
                &["sub"],
            ),
            ("pwsh.exe -nop -c 'git push'", &["."]),
            (
                "/opt/microsoft/powershell/7/pwsh -NonInteractive -C 'git push'",
                &["."],
            ),
            (
                r"& 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' /c 'git push'",
                &["."],
            ),
            ("pwsh -com 'git push'", &["."]),
            ("pwsh -w Hidden -ep Bypass -c 'git push'", &["."]),
            ("pwsh -wd sub -c 'git push'", &["sub"]),
            (
                r"pwsh -WorkingDirectory 'sub\deep' -Command git commit -m x",
                &["sub/deep"],
            ),
            ("pwsh -cwa 'git push' extra", &["."]),
            (r#"pwsh -c "git commit -m 'a b'""#, &["."]),
            (r#"cmd /c "git commit -m x""#, &["."]),
            (r#"cmd /k "cd sub && git push""#, &["sub"]),
            (
                r#"cmd.exe /d /s /c "cd /d sub & git commit -m x""#,
                &["sub"],
            ),
            (r"CMD.EXE /C 'git.exe push'", &["."]),
            ("cmd //c 'git push'", &["."]),
            (r#"cmd /c git commit -m "a b""#, &["."]),
            (r"cmd /c 'cd sub\deep && git push'", &["sub/deep"]),
            ("cmd /c 'cd sub | git push'", &["."]),
            ("cmd /c '(cd sub) & git push'", &["sub"]),
            (r"cmd /c 'cd sub & cd.. & git push'", &["sub/.."]),
            ("cmd /c 'pushd sub && git push && popd'", &["sub"]),
            ("cmd /c 'call git -C sub push 2>&1'", &["sub"]),
            (
                r#"cmd /c '"C:\Program Files\Git\bin\git.exe" push > out.txt'"#,
                &["."],
            ),
            (r#"cmd /c 'git commit -m "%MESSAGE%"'"#, &["."]),
            (r#"cmd /c 'bash -c "git push"'"#, &["."]),
            ("cmd /c cmd /c git push", &["."]),
            (r#"bash -c "pwsh -c 'cmd /c git push'""#, &["."]),
            (r#"pwsh -c "bash -lc 'cd sub; git commit -m x'""#, &["sub"]),
            ("pwsh -c pwsh -c git push", &["."]),
        ];
        assert_eq!(wrong(&here, &BOTH, table), Vec::new());
    }

    #[test]
    fn l4_each_reader_finds_it_in_its_own_spellings() {
        let (_scratch, here) = tree("reads-own");
        let sh: &[(&str, &[&str])] = &[
            (r#"sh -c 'zsh -c "dash -c \"git push\""'"#, &["."]),
            (r#"bash -c "cd sub && git commit -m \"x\"""#, &["sub"]),
            ("env -C sub pwsh -c 'git push'", &["sub"]),
            ("FOO=1 timeout 5 cmd /c git push", &["."]),
            (
                r#"pwsh -c "git commit -m \"$MESSAGE\""; git -C sub push"#,
                &["sub"],
            ),
        ];
        let ps: &[(&str, &[&str])] = &[
            ("& sh -c 'git push'", &["."]),
            (r#"bash -c "git commit -m `"x`"""#, &["."]),
            (r"Set-Location .\sub; cmd /c 'git push'", &["sub"]),
            ("bash -c 'unterminated\"'; git commit -m x", &["."]),
            ("pwsh -c 'git push <#'; git -C sub push", &["sub"]),
        ];
        assert_eq!(wrong(&here, &SH, sh), Vec::new());
        assert_eq!(wrong(&here, &POWERSHELL, ps), Vec::new());
    }

    #[test]
    fn l4_what_cannot_be_read_and_what_does_not_commit_is_allowed() {
        let (_scratch, here) = tree("reads-allow");
        let commands = [
            "pwsh -c $script",
            r#"bash -c "$SCRIPT""#,
            r#"powershell -Command "git commit -m $message""#,
            "pwsh -EncodedCommand ZwBpAHQAIABwAHUAcwBoAA==",
            "pwsh -e ZwBpAHQA",
            "powershell -ec ZwBpAHQA",
            "powershell -enc ZwBpAHQA",
            "pwsh -File commit.ps1 -c 'git push'",
            "pwsh -f commit.ps1",
            "pwsh commit.ps1 -c 'git push'",
            "pwsh /tmp/commit.ps1 -c 'git push'",
            "pwsh -c -",
            "pwsh -c 'git push --dry-run'",
            "bash -c 'echo git commit'",
            "bash commit.sh",
            "sh -c",
            "cmd git push",
            "cmd /c %COMMAND%",
            "cmd /c 'echo git push'",
            "cmd /c 'echo a ^& git push'",
            "cmd /c 'rem nothing & git push'",
            "cmd /c ':: nothing & git push'",
            r#"cmd /c 'echo "a & git push"'"#,
            "cmd /c 'cd %ELSEWHERE% && git push'",
            "cmd /c 'cd .. && git push'",
            "cmd /c 'set GIT_DIR=x&& git push'",
            "cmd /c 'if exist a (git push)'",
            "cmd /c 'git status'",
        ];
        let table: Vec<(&str, &[&str])> = commands
            .into_iter()
            .map(|command| (command, [].as_slice()))
            .filter(|(command, _)| !command.contains("cd .."))
            .collect();
        assert_eq!(wrong(&here, &BOTH, &table), Vec::new());
        let above = set(shell::gated_directories(
            "cmd /c 'cd .. && git push'",
            &here,
            None,
        ));
        assert_eq!(above, set([here.join("..")]));
    }

    #[test]
    fn l4_shells_nest_up_to_the_depth_limit() {
        let (_scratch, here) = tree("reads-depth");
        for shell in ["pwsh -c ", "cmd /c ", "powershell -Command "] {
            for (name, read) in BOTH {
                let near = format!("{}git push", shell.repeat(15));
                assert_eq!(
                    read(&near, &here, None),
                    vec![here.clone()],
                    "{name} {shell}"
                );
                for tail in ["git push", "git commit -m 'a b'"] {
                    let far = format!("{}{tail}", shell.repeat(16));
                    assert_eq!(
                        read(&far, &here, None),
                        Vec::<PathBuf>::new(),
                        "{name} {far}"
                    );
                }
            }
        }
    }

    fn sized(unit: &str, size: usize) -> String {
        unit.repeat(size / unit.len())
    }

    fn timed(here: &Path, readers: &[(&str, Read)], label: &str, script: &str, dirs: &[&str]) {
        let expected = set(dirs.iter().map(|dir| here.join(dir)));
        for (name, read) in readers {
            let started = Instant::now();
            let found = set(read(script, here, Some(here)));
            let taken = started.elapsed();
            assert_eq!(found, expected, "{name}: {label}");
            assert!(taken < GENEROUS, "{name}: {label} took {taken:?}");
        }
    }

    #[test]
    fn l5_blocks_in_braces_after_a_condition_are_read_in_linear_time() {
        let (_scratch, here) = tree("reads-blocks");
        let script = format!("{}git push", sized("if ($a) { ", 200_000));
        timed(&here, &SH, "if ($a) {", &script, &["."]);
    }

    #[test]
    fn l5_reserved_words_before_many_subshells_are_read_in_linear_time() {
        let (_scratch, here) = tree("reads-reserved");
        let script = format!("git push; {}{}", sized("! ", 50_000), sized("() ", 50_000));
        timed(&here, &SH, "! then ()", &script, &["."]);
    }

    #[test]
    fn l5_here_documents_with_an_empty_end_are_read_in_linear_time() {
        let (_scratch, here) = tree("reads-heredoc-empty");
        let script = format!(
            "echo $(cat {}\n){}\ngit push",
            sized("<<'' ", 100_000),
            sized("x", 100_000)
        );
        timed(&here, &SH, "<<''", &script, &["."]);
    }

    #[test]
    fn l5_here_documents_that_end_before_a_bracket_are_read_in_linear_time() {
        let (_scratch, here) = tree("reads-heredoc-bracket");
        let script = format!(
            "echo $(cat {}\n{}\ngit push",
            "<<')' ".repeat(30_000),
            ")".repeat(30_001)
        );
        timed(&here, &SH, "<<')'", &script, &["."]);
    }

    #[test]
    fn l5_long_directories_and_nested_shells_are_read_in_time() {
        let (_scratch, here) = tree("reads-long");
        let dot = format!("{}{}", sized("cd .; ", 50_000), sized("git push;", 50_000));
        timed(&here, &BOTH, "cd . then push", &dot, &["."]);
        let chain = format!("git {}push; git push", sized("-C sub ", 100_000));
        timed(&here, &BOTH, "git -C chain", &chain, &["."]);
        let gone = format!(
            "{}{}git -C {} push",
            sized("cd a; ", 50_000),
            sized("a; ", 50_000),
            here.display()
        );
        timed(&here, &BOTH, "cd chain", &gone, &["."]);
        for shell in ["pwsh -c ", "cmd /c ", "bash -c ", "powershell -Command "] {
            let chain = format!("git push; {}", sized(shell, 100_000));
            timed(&here, &BOTH, shell, &chain, &["."]);
        }
        for shell in ["cmd /c ", "pwsh -c "] {
            let ending = format!("git push; {}'a b'", sized(shell, 100_000));
            timed(&here, &BOTH, shell, &ending, &["."]);
        }
    }

    #[test]
    fn l5_every_construct_repeated_closed_and_left_open_is_read_in_time() {
        let (_scratch, here) = tree("reads-constructs");
        let closed = [
            "git status; ",
            "if ($a) { git status }\n",
            "(a); ",
            "$(a) ",
            "${a} ",
            "'a' ",
            "\"a$b\" ",
            "`a` ",
            "# a\n",
            "a >b 2>&1\n",
            "bash -c 'git status'; ",
            "pwsh -c 'git status'; ",
            "cmd /c 'git status'; ",
        ];
        for unit in closed {
            let script = format!("{}\ngit push", sized(unit, 100_000));
            timed(&here, &BOTH, unit, &script, &["."]);
        }
        timed(
            &here,
            &SH,
            "here-documents",
            &format!("{}\ngit push", sized("cat <<a\nb\na\n", 100_000)),
            &["."],
        );
        let open = ["(", "$(", "${ ", "@( ", "\"$(", "a)"];
        for unit in open {
            let script = format!("git push\n{}", sized(unit, 100_000));
            timed(&here, &BOTH, unit, &script, &[]);
        }
        for start in ["'", "\"", "<# ", "@'\n"] {
            let script = format!("git push\n{start}{}", sized("a ", 100_000));
            timed(&here, &POWERSHELL, start, &script, &[]);
        }
    }

    struct Gated {
        _scratch: Scratch,
        ws: PathBuf,
    }

    fn hook(ws: &Path, event: &str, extra: Value) -> Option<Value> {
        let mut payload = json!({"session_id": "s1", "cwd": ws});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        let output = run(
            ws,
            NAPL,
            &["hook", "claude-code", event],
            &[],
            &payload.to_string(),
        );
        assert!(output.status.success());
        (!output.stdout.is_empty()).then(|| serde_json::from_slice(&output.stdout).unwrap())
    }

    fn gated(label: &str, open_prompt: bool) -> Gated {
        let scratch = scratch(label);
        let ws = workspace(&scratch.root.join("main"), "");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        if open_prompt {
            hook(&ws, "prompt", json!({"prompt": "Offer gift wrapping"}));
            hook(&ws, "stop", json!({}));
            hook(&ws, "stop", json!({"stop_hook_active": true}));
        }
        hook(&ws, "prompt", json!({"prompt": "Commit the work"}));
        write(
            &ws.join(".napl/policy.json"),
            r#"{"v":1,"preToolGate":"commit"}"#,
        );
        Gated {
            _scratch: scratch,
            ws,
        }
    }

    fn denied(ws: &Path, tool: &str, command: &str) -> bool {
        hook(
            ws,
            "pre-tool",
            json!({"tool_name": tool, "tool_input": {"command": command}}),
        )
        .is_some_and(|reply| reply["hookSpecificOutput"]["permissionDecision"] == "deny")
    }

    #[test]
    fn l4_the_hook_blocks_a_commit_inside_a_shell_only_with_an_open_prompt() {
        let commands = [
            (
                "PowerShell",
                r#"pwsh -NoProfile -c "cd .\sub; git commit -m x""#,
            ),
            ("PowerShell", "bash -c 'cd sub && git push'"),
            ("Bash", "pwsh -c 'git commit -m x'"),
            ("Bash", "cmd /c 'git push'"),
        ];
        let open = gated("reads-hook-open", true);
        let decided = gated("reads-hook-decided", false);
        for (tool, command) in commands {
            assert!(denied(&open.ws, tool, command), "{tool}: {command}");
            assert!(!denied(&decided.ws, tool, command), "{tool}: {command}");
        }
    }
}
