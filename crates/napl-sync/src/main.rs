use std::io::Write as _;

use napl_sync::app::{self, Env};
use napl_sync::filter::for_invocation;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let env = Env::from_process();
    let filter = for_invocation(&argv, &env.cwd);
    let reply = app::run(&argv, &env, Some(&*filter));
    let bytes = reply.bytes();
    let _ = if reply.to_stderr {
        std::io::stderr().write_all(&bytes)
    } else {
        std::io::stdout().write_all(&bytes)
    };
    std::process::exit(reply.exit_code);
}
