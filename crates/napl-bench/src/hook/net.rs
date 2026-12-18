use crate::hook::command::{find_program, Hook};
use crate::hook::corpus::Corpus;
use crate::hook::layout::Dirs;
use crate::hook::runner::{invoke, Spec};
use std::env;
use std::fs;
use std::path::Path;
use std::time::Duration;

const TRACE_TIMEOUT: Duration = Duration::from_secs(30);
pub const CONTROL_UNFLAGGED: &str = "net-assert-control-unflagged";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Strace,
    SandboxExec,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Strace => "strace",
            Method::SandboxExec => "sandbox-exec",
        }
    }

    pub fn for_host() -> Option<Method> {
        match env::consts::OS {
            "linux" => Some(Method::Strace),
            "macos" => Some(Method::SandboxExec),
            _ => None,
        }
    }

    pub fn parse(text: &str) -> Option<Method> {
        match text {
            "strace" => Some(Method::Strace),
            "sandbox-exec" => Some(Method::SandboxExec),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass {
        invocations: usize,
        observed: usize,
    },
    Fail {
        violations: Vec<String>,
        invocations: usize,
    },
    CannotDecide {
        reason: String,
    },
}

impl Outcome {
    pub fn marker(&self) -> Option<String> {
        match self {
            Outcome::CannotDecide { reason } if reason == CONTROL_UNFLAGGED => {
                Some(format!("CANNOT-DECIDE: {reason}"))
            }
            Outcome::CannotDecide { reason } => Some(format!("CANNOT-DECIDE: s12.5: {reason}")),
            _ => None,
        }
    }
}

pub struct Tools {
    pub strace: String,
    pub sandbox_exec: String,
}

pub const SANDBOX_PROFILE: &str = "(version 1)(allow default)(deny network*)";

const TRANSMIT_CALLS: [&str; 4] = ["send(", "sendto(", "sendmsg(", "sendmmsg("];

const OBSERVED_CALLS: [&str; 5] = ["socket(", "connect(", "bind(", "accept(", "listen("];

pub fn scan_strace(log: &str) -> (usize, Vec<String>) {
    let mut observed = 0;
    let mut violations = Vec::new();
    for line in log.lines() {
        let call = line.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ');
        let transmits = TRANSMIT_CALLS.iter().any(|name| call.starts_with(name));
        let is_call = transmits || OBSERVED_CALLS.iter().any(|name| call.starts_with(name));
        if !is_call {
            continue;
        }
        observed += 1;
        let inet = call.contains("AF_INET");
        let any_connect = call.starts_with("connect(");
        if inet || any_connect || transmits {
            violations.push(call.chars().take(160).collect());
        }
    }
    (observed, violations)
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

fn locate(tool: &str) -> Option<String> {
    let path_var = env::var("PATH").ok();
    find_program(tool, path_var.as_deref()).map(|found| found.to_string_lossy().into_owned())
}

fn control_exe(probe: &str) -> Result<Vec<String>, String> {
    let exe =
        env::current_exe().map_err(|error| format!("infra: cannot locate this binary: {error}"))?;
    Ok(vec![
        exe.to_string_lossy().into_owned(),
        "hook".to_string(),
        probe.to_string(),
    ])
}

fn control_flagged(log: Option<&str>) -> bool {
    log.is_some_and(|text| !scan_strace(text).1.is_empty())
}

fn run_under_strace(
    strace: &str,
    log: &Path,
    argv: &[String],
    stdin: &[u8],
    dirs: &Dirs,
    env: &[(String, String)],
) -> Option<String> {
    let mut full = vec![
        strace.to_string(),
        "-f".to_string(),
        "-e".to_string(),
        "trace=network".to_string(),
        "-o".to_string(),
        log.to_string_lossy().into_owned(),
    ];
    full.extend_from_slice(argv);
    let result = invoke(&Spec {
        argv: &full,
        cwd: &dirs.workspace,
        env,
        stdin,
        timeout: TRACE_TIMEOUT,
    });
    if result.spawn_error.is_some() || result.timed_out {
        return None;
    }
    fs::read_to_string(log).ok()
}

fn strace_pass(tools: &Tools, hook: &Hook, corpus: &Corpus, dirs: &Dirs) -> Outcome {
    let strace = match locate(&tools.strace) {
        Some(found) => found,
        None => {
            return Outcome::CannotDecide {
                reason: "tool-absent:strace".to_string(),
            }
        }
    };
    let log = dirs.root.join("strace.log");
    let probe = invoke(&Spec {
        argv: &[
            strace.clone(),
            "-f".into(),
            "-e".into(),
            "trace=network".into(),
            "-o".into(),
            log.to_string_lossy().into_owned(),
            "true".into(),
        ],
        cwd: &dirs.workspace,
        env: &[],
        stdin: b"",
        timeout: TRACE_TIMEOUT,
    });
    if !probe.succeeded() {
        return Outcome::CannotDecide {
            reason: format!(
                "infra: strace cannot trace on this host: {}",
                first_line(&probe.stderr_text())
            ),
        };
    }
    let control = match control_exe("probe-resolve") {
        Ok(argv) => argv,
        Err(reason) => return Outcome::CannotDecide { reason },
    };
    let traced = run_under_strace(&strace, &log, &control, b"", dirs, &[]);
    if !control_flagged(traced.as_deref()) {
        return Outcome::CannotDecide {
            reason: CONTROL_UNFLAGGED.to_string(),
        };
    }
    let mut invocations = 0;
    let mut observed = 0;
    let mut violations = Vec::new();
    for set in &corpus.sets {
        for payload in &set.payloads {
            let argv = hook.invocation(&set.harness, &payload.event);
            let env = dirs.env(&set.harness, &payload.event);
            match run_under_strace(&strace, &log, &argv, &payload.bytes, dirs, &env) {
                Some(text) => {
                    let (seen, found) = scan_strace(&text);
                    observed += seen;
                    violations.extend(
                        found
                            .into_iter()
                            .map(|line| format!("{}/{}: {line}", set.harness, payload.event)),
                    );
                }
                None => {
                    return Outcome::CannotDecide {
                        reason: format!("infra: could not trace {}/{}", set.harness, payload.event),
                    }
                }
            }
            invocations += 1;
        }
    }
    let _ = fs::remove_file(&log);
    if violations.is_empty() {
        Outcome::Pass {
            invocations,
            observed,
        }
    } else {
        Outcome::Fail {
            violations,
            invocations,
        }
    }
}

fn sandbox_pass(tools: &Tools, hook: &Hook, corpus: &Corpus, dirs: &Dirs) -> Outcome {
    let sandbox = match locate(&tools.sandbox_exec) {
        Some(found) => found,
        None => {
            return Outcome::CannotDecide {
                reason: "tool-absent:sandbox-exec".to_string(),
            }
        }
    };
    let wrap = |argv: &[String]| {
        let mut full = vec![
            sandbox.clone(),
            "-p".to_string(),
            SANDBOX_PROFILE.to_string(),
        ];
        full.extend_from_slice(argv);
        full
    };
    let control = match control_exe("probe-socket") {
        Ok(argv) => argv,
        Err(reason) => return Outcome::CannotDecide { reason },
    };
    let denied = invoke(&Spec {
        argv: &wrap(&control),
        cwd: &dirs.workspace,
        env: &[],
        stdin: b"",
        timeout: TRACE_TIMEOUT,
    });
    if denied.spawn_error.is_some() || denied.exit_code.is_none_or(|code| code == 0) {
        return Outcome::CannotDecide {
            reason: "infra: the sandbox did not deny the control socket, so a clean run would prove nothing".to_string(),
        };
    }
    let mut invocations = 0;
    let mut violations = Vec::new();
    for set in &corpus.sets {
        for payload in &set.payloads {
            let env = dirs.env(&set.harness, &payload.event);
            let argv = wrap(&hook.invocation(&set.harness, &payload.event));
            let result = invoke(&Spec {
                argv: &argv,
                cwd: &dirs.workspace,
                env: &env,
                stdin: &payload.bytes,
                timeout: TRACE_TIMEOUT,
            });
            invocations += 1;
            if result.exit_code != Some(0) {
                violations.push(format!(
                    "{}/{}: exit {:?} under (deny network*)",
                    set.harness, payload.event, result.exit_code
                ));
            }
        }
    }
    if violations.is_empty() {
        Outcome::Pass {
            invocations,
            observed: 0,
        }
    } else {
        Outcome::Fail {
            violations,
            invocations,
        }
    }
}

pub fn assert_no_network(
    method: Option<Method>,
    tools: &Tools,
    hook: &Hook,
    corpus: &Corpus,
    dirs: &Dirs,
) -> Outcome {
    match method {
        Some(Method::Strace) => strace_pass(tools, hook, corpus, dirs),
        Some(Method::SandboxExec) => sandbox_pass(tools, hook, corpus, dirs),
        None => Outcome::CannotDecide {
            reason: format!("unsupported-os:{}", env::consts::OS),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tcp_socket_is_a_violation() {
        let log = "1234 socket(AF_INET, SOCK_STREAM|SOCK_CLOEXEC, IPPROTO_IP) = 3\n1234 +++ exited with 0 +++\n";
        let (observed, violations) = scan_strace(log);
        assert_eq!(observed, 1);
        assert_eq!(violations.len(), 1);
    }

    #[test]
    fn an_ipv6_socket_and_a_connect_to_an_inet_address_are_violations() {
        let log = "7 socket(AF_INET6, SOCK_DGRAM, IPPROTO_UDP) = 4\n7 connect(4, {sa_family=AF_INET6, sin6_port=htons(53)}, 28) = 0\n";
        assert_eq!(scan_strace(log).1.len(), 2);
    }

    #[test]
    fn a_unix_socket_alone_is_not_a_violation() {
        let log = "9 socket(AF_UNIX, SOCK_STREAM|SOCK_CLOEXEC, 0) = 3\n";
        let (observed, violations) = scan_strace(log);
        assert_eq!(observed, 1);
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn a_unix_connect_is_a_violation_with_no_path_exemption() {
        let log = "9 socket(AF_UNIX, SOCK_STREAM|SOCK_CLOEXEC, 0) = 3\n9 connect(3, {sa_family=AF_UNIX, sun_path=\"/run/systemd/resolve/io.systemd.Resolve\"}, 42) = 0\n";
        let (observed, violations) = scan_strace(log);
        assert_eq!(observed, 2);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].starts_with("connect(3"), "{violations:?}");
        let dev_log = "9 connect(3, {sa_family=AF_UNIX, sun_path=\"/dev/log\"}, 110) = 0\n";
        assert_eq!(scan_strace(dev_log).1.len(), 1);
    }

    #[test]
    fn a_send_on_a_socket_the_launcher_leaked_in_is_a_violation_without_any_socket_or_connect_line()
    {
        let log = "1234 sendto(9, \"x\", 1, 0, NULL, 0) = 1\n1234 +++ exited with 0 +++\n";
        let (observed, violations) = scan_strace(log);
        assert_eq!(observed, 1);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].starts_with("sendto(9"), "{violations:?}");
    }

    #[test]
    fn a_unix_datagram_sent_to_an_address_is_a_violation_without_a_connect() {
        let log = "7 socket(AF_UNIX, SOCK_DGRAM|SOCK_CLOEXEC, 0) = 3\n7 sendto(3, \"x\", 1, 0, {sa_family=AF_UNIX, sun_path=\"dg.sock\"}, 9) = 1\n";
        let (observed, violations) = scan_strace(log);
        assert_eq!(observed, 2);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].starts_with("sendto(3"), "{violations:?}");
    }

    #[test]
    fn every_transmit_call_is_a_violation_whatever_its_address_or_family() {
        for call in [
            "send(4, \"x\", 1, 0) = 1",
            "sendto(4, \"x\", 1, 0, NULL, 0) = 1",
            "sendmsg(4, {msg_name=NULL, msg_namelen=0, msg_iov=[{iov_base=\"x\", iov_len=1}], msg_iovlen=1, msg_controllen=0, msg_flags=0}, 0) = 1",
            "sendmsg(4, {msg_name={sa_family=AF_UNIX, sun_path=\"dg.sock\"}, msg_namelen=9, msg_iov=[{iov_base=\"x\", iov_len=1}], msg_iovlen=1, msg_controllen=0, msg_flags=0}, 0) = 1",
            "sendmmsg(4, [{msg_hdr={msg_name=NULL, msg_namelen=0}, msg_len=1}], 1, 0) = 1",
        ] {
            let log = format!("21 {call}\n");
            let (observed, violations) = scan_strace(&log);
            assert_eq!((observed, violations.len()), (1, 1), "{call}");
        }
    }

    #[test]
    fn a_receive_or_a_plain_write_is_not_a_transmit() {
        let log = "5 recvfrom(3, \"x\", 1, 0, NULL, NULL) = 1\n5 write(3, \"x\", 1) = 1\n5 sendfile(3, 4, NULL, 10) = 10\n";
        assert_eq!(scan_strace(log), (0, vec![]));
    }

    #[test]
    fn a_failed_connect_is_still_a_violation() {
        let log = "4 connect(3, {sa_family=AF_UNIX, sun_path=\"/var/run/nscd/socket\"}, 110) = -1 ENOENT (No such file or directory)\n";
        assert_eq!(scan_strace(log).1.len(), 1);
    }

    #[test]
    fn the_control_is_flagged_only_when_the_trace_has_a_violation() {
        assert!(!control_flagged(None));
        assert!(!control_flagged(Some("")));
        assert!(!control_flagged(Some("5 +++ exited with 0 +++\n")));
        assert!(!control_flagged(Some(
            "5 socket(AF_UNIX, SOCK_DGRAM, 0) = 3\n"
        )));
        assert!(control_flagged(Some(
            "5 sendto(9, \"x\", 1, 0, NULL, 0) = 1\n"
        )));
        assert!(control_flagged(Some(
            "5 connect(3, {sa_family=AF_UNIX, sun_path=\"/run/systemd/resolve/io.systemd.Resolve\"}, 42) = 0\n"
        )));
        assert!(control_flagged(Some(
            "5 socket(AF_INET, SOCK_DGRAM, IPPROTO_IP) = 3\n"
        )));
    }

    #[test]
    fn the_unflagged_control_marker_is_the_documented_line() {
        let outcome = Outcome::CannotDecide {
            reason: CONTROL_UNFLAGGED.to_string(),
        };
        assert_eq!(
            outcome.marker().as_deref(),
            Some("CANNOT-DECIDE: net-assert-control-unflagged")
        );
    }

    #[test]
    fn a_connect_of_another_family_is_a_violation_even_without_the_family_text() {
        let log = "3 connect(5, {sa_family=AF_NETLINK, nl_pid=0}, 12) = 0\n";
        assert_eq!(scan_strace(log).1.len(), 1);
    }

    #[test]
    fn an_empty_trace_has_no_calls_and_no_violations() {
        assert_eq!(scan_strace(""), (0, vec![]));
        assert_eq!(scan_strace("5 +++ exited with 0 +++\n"), (0, vec![]));
    }

    #[test]
    fn socketpair_is_not_counted_as_a_socket_call() {
        assert_eq!(
            scan_strace("5 socketpair(AF_UNIX, SOCK_STREAM, 0, [3, 4]) = 0\n"),
            (0, vec![])
        );
    }

    #[test]
    fn the_absent_strace_marker_is_the_documented_line() {
        let outcome = Outcome::CannotDecide {
            reason: "tool-absent:strace".to_string(),
        };
        assert_eq!(
            outcome.marker().as_deref(),
            Some("CANNOT-DECIDE: s12.5: tool-absent:strace")
        );
    }

    #[test]
    fn the_host_method_follows_the_os() {
        assert_eq!(Method::parse("strace"), Some(Method::Strace));
        assert_eq!(Method::parse("sandbox-exec"), Some(Method::SandboxExec));
        assert_eq!(Method::parse("dtrace"), None);
        if env::consts::OS == "linux" {
            assert_eq!(Method::for_host(), Some(Method::Strace));
        }
    }

    #[test]
    fn the_sandbox_profile_denies_network() {
        assert!(SANDBOX_PROFILE.contains("(deny network*)"));
    }
}
