use std::io::{Read, Write as _};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Finished {
    pub code: Option<i32>,
    pub output: String,
}

fn open_pair() -> (OwnedFd, OwnedFd) {
    unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0);
        assert_eq!(libc::grantpt(master), 0);
        assert_eq!(libc::unlockpt(master), 0);
        let mut name = [0; 128];
        assert_eq!(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), 0);
        let slave = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        assert!(slave >= 0);
        assert_eq!(libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK), 0);
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    }
}

pub fn run(
    binary: &str,
    args: &[&str],
    cwd: &Path,
    envs: &[(&str, &str)],
    input: &str,
) -> Finished {
    let (master, slave) = open_pair();
    let slave = std::fs::File::from(slave);
    let mut command = Command::new(binary);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(envs.iter().copied())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    let mut master = std::fs::File::from(master);
    master.write_all(input.as_bytes()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut collected: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let status = loop {
        while let Ok(read) = master.read(&mut chunk) {
            if read == 0 {
                break;
            }
            collected.extend_from_slice(&chunk[..read]);
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the child did not exit");
        std::thread::sleep(Duration::from_millis(10));
    };
    while let Ok(read) = master.read(&mut chunk) {
        if read == 0 {
            break;
        }
        collected.extend_from_slice(&chunk[..read]);
    }
    Finished {
        code: status.code(),
        output: String::from_utf8_lossy(&collected).into_owned(),
    }
}
