use std::io::Write as _;

use napl_sync::app::{self, Env};

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let env = Env::from_process();
    let reply = app::run(&argv, &env, None);
    let bytes = reply.bytes();
    let _ = if reply.to_stderr {
        std::io::stderr().write_all(&bytes)
    } else {
        std::io::stdout().write_all(&bytes)
    };
    std::process::exit(reply.exit_code);
}
