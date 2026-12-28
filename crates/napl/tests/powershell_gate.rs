mod common;
#[cfg(unix)]
#[path = "common/repo.rs"]
mod repo;

#[cfg(unix)]
mod gate {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use serde_json::{json, Value};

    use crate::common::{scratch, write, Scratch};
    use crate::repo::{run, workspace, NAPL};

    const APOSTROPHE: &str = "git commit -m @'\nIt's done\n'@";
    const NAMED: [&str; 3] = [
        r"cd .\sub; git commit -m x",
        r"git -C .\sub commit -m x",
        APOSTROPHE,
    ];

    struct Gated {
        _scratch: Scratch,
        ws: PathBuf,
        away: PathBuf,
    }

    fn hook_as(ws: &Path, harness: &str, event: &str, payload: &Value) -> Option<Value> {
        let output = run(
            ws,
            NAPL,
            &["hook", harness, event],
            &[],
            &payload.to_string(),
        );
        assert!(output.status.success());
        (!output.stdout.is_empty()).then(|| serde_json::from_slice(&output.stdout).unwrap())
    }

    fn hook(ws: &Path, event: &str, extra: Value) -> Option<Value> {
        let mut payload = json!({"session_id": "s1", "cwd": ws});
        for (key, value) in extra.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        hook_as(ws, "claude-code", event, &payload)
    }

    fn call(ws: &Path, tool: &str, command: &str) -> Option<Value> {
        hook(
            ws,
            "pre-tool",
            json!({"tool_name": tool, "tool_input": {"command": command}}),
        )
    }

    fn denied(reply: Option<Value>) -> bool {
        reply.is_some_and(|reply| reply["hookSpecificOutput"]["permissionDecision"] == "deny")
    }

    fn gated(label: &str) -> Gated {
        let scratch = scratch(label);
        let ws = workspace(&scratch.root.join("main"), "");
        let away = scratch.root.join("elsewhere");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::create_dir_all(&away).unwrap();
        hook(
            &ws,
            "prompt",
            json!({"prompt": "Offer gift wrapping at checkout"}),
        );
        hook(&ws, "stop", json!({}));
        hook(&ws, "stop", json!({"stop_hook_active": true}));
        hook(&ws, "prompt", json!({"prompt": "Commit the work"}));
        write(
            &ws.join(".napl/policy.json"),
            r#"{"v":1,"preToolGate":"commit"}"#,
        );
        Gated {
            _scratch: scratch,
            ws,
            away,
        }
    }

    fn gaps(ws: &Path) -> usize {
        let output = run(ws, NAPL, &["status"], &[], "");
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        status["captureGaps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|gap| gap["reason"] == "hook-response-failed")
            .count()
    }

    #[test]
    fn m3_the_three_commands_are_gated_as_their_sh_counterparts_are() {
        let store = gated("powershell-named");
        let allowed: Vec<&str> = NAMED
            .into_iter()
            .filter(|command| !denied(call(&store.ws, "PowerShell", command)))
            .collect();
        assert_eq!(allowed, Vec::<&str>::new(), "allowed");
        assert!(gaps(&store.ws) == 0);
    }

    #[test]
    fn m3_spellings_that_commit_or_push_here_are_denied() {
        let store = gated("powershell-deny");
        let commands = [
            r"& git commit -m x",
            r"Set-Location .\sub; git commit -m x",
            r"set-location -Path '.\sub'; git push",
            r"SL -LiteralPath:.\sub && git commit -m x",
            r"chdir sub; git push origin main",
            r"pushd .\sub; git push; popd",
            r"Push-Location -Path .\sub -PassThru | Out-Null; git push",
            r"git add -A; if ($?) { git commit -m 'don''t stop' }",
            r"git add . && git commit -m x",
            r"git status || git push",
            r"if ($LASTEXITCODE -eq 0) { git push } else { exit 1 }",
            r"try { git push } finally { Write-Host done }",
            r"foreach ($n in 1..2) { git commit --allow-empty -m x }",
            "<# release\n notes #> git push # trailing",
            r#"git commit -m "a ""quoted"" word""#,
            "git commit `\n  -m x",
            "git `\r\ncommit",
            "g`it com`mit -m x",
            r"$out = git push 2>&1; $out",
            r"$null = git push *> $null",
            r#"& "C:\Program Files\Git\bin\git.exe" commit -m x"#,
            r"git.exe push",
            "git commit -m @\"\nRelease $version's notes\n\"@",
            "$msg = @'\nIt's \"done\"\n'@\ngit commit -m $msg",
            "@'\nIt's done\n'@ | git commit -F -",
            r#""fix: it`"s" | git commit -F -"#,
            r"git commit -m $message",
            r#"git commit -am "Release $(Get-Date)""#,
            r"git commit -m (Get-Date -Format s)",
            r"git commit -m ‘It’’s done’",
            r#"git -c user.name="A B" commit -m x"#,
            r#"git commit --% -m "a b" c"#,
            r"(git commit -m x) | Out-String",
            r"$env:GIT_AUTHOR_NAME = 'x'; git commit -m x",
            r"cd sub; cd..; git push",
            "Get-Date |\n  Out-Null\ngit push",
            r"git push &",
            r"git commit -n -m x",
            "if ($?)\n# then\n<# and #>\n{\n    git push\n}",
            "if ($x) { git status }\nelse\n{ git push }",
            "do { git fetch } while ($x)\ngit push",
            "$note = { write me@'host' }; git push",
            "$data = @{ body=@'\nIt's long\n'@ }\ngit push",
            r"cd ..\main\sub; git push",
            r"git -C ..\main commit -m x",
            r"Set-Location .\sub -ErrorAction Stop; git push",
            r"cd -Path:sub -ea:SilentlyContinue -PassThru; git push",
        ];
        let allowed: Vec<&str> = commands
            .into_iter()
            .filter(|command| !denied(call(&store.ws, "PowerShell", command)))
            .collect();
        assert_eq!(allowed, Vec::<&str>::new(), "allowed");
        let home = run(
            &store.ws,
            NAPL,
            &["hook", "claude-code", "pre-tool"],
            &[("HOME", store.ws.to_str().unwrap())],
            &json!({"session_id": "s1", "cwd": &store.ws, "tool_name": "PowerShell", "tool_input": {"command": r"cd ..; cd ~\sub; git push"}})
                .to_string(),
        );
        assert!(denied(Some(serde_json::from_slice(&home.stdout).unwrap())));
        assert!(denied(hook(
            &store.ws,
            "pre-tool",
            json!({"tool_name": "PowerShell", "tool_input": {"command": "git commit", "workdir": "sub"}}),
        )));
        assert!(gaps(&store.ws) == 0);
    }

    #[test]
    fn m3_what_does_not_commit_here_or_cannot_be_read_is_allowed() {
        let store = gated("powershell-allow");
        let away = store.away.to_str().unwrap();
        let commands = [
            r"git commit --dry-run".to_string(),
            r"git push -n".to_string(),
            r"git commit -m x --porcelain".to_string(),
            r"git push --help".to_string(),
            r"git status; git log -1".to_string(),
            r"& $git commit -m x".to_string(),
            r"git -C $repo commit -m x".to_string(),
            r"cd $dir; git push".to_string(),
            r"cd $HOME\repo; git push".to_string(),
            r"cd -; git push".to_string(),
            r"cd (Split-Path $PSScriptRoot); git push".to_string(),
            r"Set-Location -Path $root; git commit".to_string(),
            r"git $verb".to_string(),
            r"git @options".to_string(),
            r"$env:GIT_DIR = 'C:\other\.git'; git commit -m x".to_string(),
            r"& { git commit -m x }".to_string(),
            r"Invoke-Command -ScriptBlock { git push }".to_string(),
            r"$save = { git commit -m x }".to_string(),
            r"function Save { git commit -m x }".to_string(),
            r"1..3 | ForEach-Object { git push }".to_string(),
            r"$items | foreach { git push }".to_string(),
            r"switch ($x) { 'a' { git commit -m x } }".to_string(),
            r"Start-Job -ScriptBlock { git push }".to_string(),
            r#"Write-Output "$(git commit -m x)""#.to_string(),
            r"$(git commit -m x)".to_string(),
            r"@(git push)".to_string(),
            r"Write-Host 'git commit'".to_string(),
            r#""git commit -m x""#.to_string(),
            r"'git' commit -m x".to_string(),
            r#"echo "; git commit" # git push"#.to_string(),
            r"<# git commit #> Get-Date".to_string(),
            r#"Invoke-Expression "git commit -m x""#.to_string(),
            r"iex 'git push'".to_string(),
            "$note = @'\ngit commit\n'@".to_string(),
            "Set-Content notes.txt @'\ngit push\n'@".to_string(),
            r"g commit -m x".to_string(),
            r"git --% commit -m x".to_string(),
            r#"git log --grep="git commit""#.to_string(),
            r"git `$(x) commit".to_string(),
            r"Get-ChildItem C:\git\ commit".to_string(),
            format!("cd '{away}'; git commit -m x"),
            format!("git -C \"{away}\" push"),
            format!("Set-Location '{away}'\ngit push"),
            r"cd ..; git commit -m x".to_string(),
            r"Set-Location -Path .. -ErrorAction Stop; git push".to_string(),
            r"pushd ..\elsewhere; git push".to_string(),
            r"cd..; git push".to_string(),
            r"(cd ..); git push".to_string(),
            r"if ($true) { cd .. }; git push".to_string(),
            r"git -C ..\elsewhere commit -m x".to_string(),
            r"git commit -m 'unterminated".to_string(),
            "git commit -m @'\nnever closed".to_string(),
            "git commit -m @' not a here-string '@".to_string(),
            "git push <# never closed".to_string(),
            "git push; )".to_string(),
            "git push; echo <".to_string(),
        ];
        let blocked: Vec<String> = commands
            .into_iter()
            .filter(|command| call(&store.ws, "PowerShell", command).is_some())
            .collect();
        assert_eq!(blocked, Vec::<String>::new(), "blocked");
        assert!(gaps(&store.ws) == 0);
    }

    #[test]
    fn m3_commands_of_every_other_tool_are_read_as_before() {
        let store = gated("powershell-others");
        for tool in ["Bash", "Shell", "local_shell", "exec_command"] {
            assert!(
                call(&store.ws, tool, r"cd .\sub; git commit -m x").is_none(),
                "{tool}"
            );
            assert!(call(&store.ws, tool, APOSTROPHE).is_none(), "{tool}");
            assert!(
                denied(call(&store.ws, tool, r"cd su\b; git commit -m x")),
                "{tool}"
            );
        }
        assert!(call(&store.ws, "PowerShell", r"cd su\b; git commit -m x").is_none());
        assert!(denied(call(&store.ws, "powershell", NAMED[0])));
        let copilot = hook_as(
            &store.ws,
            "copilot",
            "pre-tool",
            &json!({"toolName": "powershell", "toolArgs": json!({"command": NAMED[0]}).to_string(), "sessionId": "p1", "cwd": &store.ws}),
        )
        .unwrap();
        assert_eq!(copilot["permissionDecision"], "deny");
        assert!(call(&store.ws, "Write", NAMED[0]).is_none());
    }

    #[test]
    fn m3_a_large_unclosed_or_deeply_nested_command_ends_quickly_and_allows() {
        let store = gated("powershell-large");
        let sized = |unit: &str| unit.repeat(100_000 / unit.len() + 1);
        let commands = [
            sized("git status; "),
            format!("{}git commit -m x", sized("cd a; ")),
            sized("("),
            sized("$("),
            sized("@("),
            sized("{"),
            sized("if ($a) { "),
            sized("\"$("),
            sized("`"),
            sized("$a "),
            format!("git commit -m '{}", sized("x")),
            format!("git commit -m \"{}", sized("x")),
            format!("git commit -m @'\n{}", sized("x\n")),
            format!("git push <#{}", sized("x")),
            format!("git push; {}", sized("${")),
        ];
        for command in commands {
            let started = std::time::SystemTime::now();
            assert!(
                call(&store.ws, "PowerShell", &command).is_none(),
                "{}",
                &command[..24]
            );
            assert!(started.elapsed().unwrap() < Duration::from_secs(20));
        }
        let many = sized("git commit; ");
        assert!(denied(call(&store.ws, "PowerShell", &many)));
        assert!(gaps(&store.ws) == 0);
    }
}
