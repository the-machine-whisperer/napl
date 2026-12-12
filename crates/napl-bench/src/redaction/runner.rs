use super::protocol::{parse_response, request_line};
use super::rules::Hit;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Absent(String),
    Protocol(String),
    Infra(String),
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn spawn(program: &str, arguments: &[&str]) -> Result<Child, Failure> {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
                Failure::Absent(format!("cannot start `{program}`: {error}"))
            }
            _ => Failure::Infra(format!("cannot start `{program}`: {error}")),
        })
}

fn collect_hits(lines: &[String], texts: &[String]) -> Result<Vec<Vec<Hit>>, Failure> {
    let mut slots: Vec<Option<Vec<Hit>>> = vec![None; texts.len()];
    for (index, line) in lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
    {
        let (id, hits) = parse_response(line, texts)
            .map_err(|reason| Failure::Protocol(format!("output line {}: {reason}", index + 1)))?;
        if slots[id].replace(hits).is_some() {
            return Err(Failure::Protocol(format!("output answers id {id} twice")));
        }
    }
    let missing = slots.iter().filter(|slot| slot.is_none()).count();
    if missing > 0 {
        return Err(Failure::Protocol(format!(
            "output answers {} of {} requests",
            texts.len() - missing,
            texts.len()
        )));
    }
    Ok(slots.into_iter().flatten().collect())
}

pub fn run_rules(
    command: &str,
    texts: &[String],
    timeout: Duration,
) -> Result<Vec<Vec<Hit>>, Failure> {
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else {
        return Err(Failure::Absent("the rules command is empty".to_string()));
    };
    let arguments: Vec<&str> = words.collect();
    let mut child = spawn(program, &arguments)?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        stop(&mut child);
        return Err(Failure::Infra("the rules process has no pipes".to_string()));
    };
    let payload: String = texts
        .iter()
        .enumerate()
        .map(|(id, text)| format!("{}\n", request_line(id, text)))
        .collect();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(payload.as_bytes());
    });
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let lines: io::Result<Vec<String>> = BufReader::new(stdout).lines().collect();
        let _ = sender.send(lines);
    });
    let lines = match receiver.recv_timeout(timeout) {
        Ok(Ok(lines)) => lines,
        Ok(Err(error)) => {
            stop(&mut child);
            return Err(Failure::Protocol(format!(
                "output is not readable text: {error}"
            )));
        }
        Err(_) => {
            stop(&mut child);
            return Err(Failure::Protocol(format!(
                "no complete answer within {} s",
                timeout.as_secs()
            )));
        }
    };
    let status = child
        .wait()
        .map_err(|error| Failure::Infra(format!("cannot wait for `{program}`: {error}")))?;
    let _ = writer.join();
    if !status.success() {
        return Err(Failure::Protocol(format!(
            "`{program}` exited with {status}"
        )));
    }
    collect_hits(&lines, texts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redaction::corpus::Tier;

    const WAIT: Duration = Duration::from_secs(20);

    fn texts(count: usize) -> Vec<String> {
        (0..count)
            .map(|index| format!("text number {index}"))
            .collect()
    }

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|line| (*line).to_string()).collect()
    }

    #[test]
    fn a_command_that_does_not_exist_is_absent() {
        let outcome = run_rules("napl-bench-no-such-rules-binary", &texts(2), WAIT);
        assert!(matches!(outcome, Err(Failure::Absent(_))), "{outcome:?}");
    }

    #[test]
    fn an_empty_command_is_absent() {
        assert!(matches!(
            run_rules("   ", &texts(1), WAIT),
            Err(Failure::Absent(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_prints_nothing_is_a_protocol_failure() {
        let outcome = run_rules("true", &texts(3), WAIT);
        assert!(
            matches!(outcome, Err(Failure::Protocol(ref reason)) if reason.contains("0 of 3")),
            "{outcome:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_exits_nonzero_is_a_protocol_failure() {
        let outcome = run_rules("false", &texts(1), WAIT);
        assert!(matches!(outcome, Err(Failure::Protocol(_))), "{outcome:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_echoes_the_requests_is_a_protocol_failure() {
        let outcome = run_rules("cat", &texts(2), WAIT);
        assert!(matches!(outcome, Err(Failure::Protocol(_))), "{outcome:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_never_answers_times_out() {
        let outcome = run_rules("sleep 30", &texts(1), Duration::from_millis(300));
        assert!(
            matches!(outcome, Err(Failure::Protocol(ref reason)) if reason.contains("within")),
            "{outcome:?}"
        );
    }

    #[test]
    fn answers_are_collected_by_id_in_any_order() {
        let answers = lines(&[
            r#"{"id": 1, "hits": []}"#,
            "",
            r#"{"id": 0, "hits": [{"tier": "pii", "rule": "r", "start": 0, "end": 4}]}"#,
        ]);
        let collected = collect_hits(&answers, &texts(2)).unwrap();
        assert_eq!(collected[0].len(), 1);
        assert_eq!(collected[0][0].tier, Tier::Pii);
        assert!(collected[1].is_empty());
    }

    #[test]
    fn a_duplicate_or_missing_answer_is_a_protocol_failure() {
        let twice = lines(&[r#"{"id": 0, "hits": []}"#, r#"{"id": 0, "hits": []}"#]);
        assert!(matches!(
            collect_hits(&twice, &texts(1)),
            Err(Failure::Protocol(_))
        ));
        let short = lines(&[r#"{"id": 0, "hits": []}"#]);
        assert!(matches!(
            collect_hits(&short, &texts(2)),
            Err(Failure::Protocol(_))
        ));
    }
}
