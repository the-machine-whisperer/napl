use std::path::Path;

use crate::objects::sha256_hex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Systemd,
    Launchd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub install_path: String,
    pub content: String,
}

pub fn native() -> Format {
    if cfg!(target_os = "macos") {
        Format::Launchd
    } else {
        Format::Systemd
    }
}

fn suffix(workspace: &Path) -> String {
    sha256_hex(workspace.to_string_lossy().as_bytes())[..8].to_string()
}

fn systemd_value(text: &str) -> String {
    text.replace('%', "%%")
}

fn systemd_argument(text: &str) -> String {
    let escaped = systemd_value(text)
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn systemd(exe: &str, workspace: &str, interval: u64, id: &str) -> Unit {
    let content = format!(
        "[Unit]\nDescription=napl sync for {}\nAfter=network-online.target\n\n[Service]\nType=simple\nWorkingDirectory={}\nExecStart={} run --interval {interval}\nRestart=on-failure\nRestartSec=10\nRestartPreventExitStatus=2 30 31\n\n[Install]\nWantedBy=default.target\n",
        systemd_value(workspace),
        systemd_value(workspace),
        systemd_argument(exe),
    );
    Unit {
        install_path: format!("~/.config/systemd/user/napl-sync-{id}.service"),
        content,
    }
}

fn launchd(exe: &str, workspace: &str, interval: u64, id: &str) -> Unit {
    let label = format!("dev.napl.sync.{id}");
    let content = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{label}</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>{}</string>\n    <string>run</string>\n    <string>--interval</string>\n    <string>{interval}</string>\n  </array>\n  <key>WorkingDirectory</key>\n  <string>{}</string>\n  <key>RunAtLoad</key>\n  <true/>\n  <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n</dict>\n</plist>\n",
        xml(exe),
        xml(workspace),
    );
    Unit {
        install_path: format!("~/Library/LaunchAgents/{label}.plist"),
        content,
    }
}

pub fn unit(format: Format, exe: &Path, workspace: &Path, interval: u64) -> Unit {
    let id = suffix(workspace);
    let (exe, workspace) = (exe.to_string_lossy(), workspace.to_string_lossy());
    match format {
        Format::Systemd => systemd(&exe, &workspace, interval, &id),
        Format::Launchd => launchd(&exe, &workspace, interval, &id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_escaped_for_each_manager() {
        let exe = Path::new("/opt/a b/napl-sync");
        let workspace = Path::new("/w/100% & <x>");
        let systemd = unit(Format::Systemd, exe, workspace, 30).content;
        assert!(systemd.contains("ExecStart=\"/opt/a b/napl-sync\" run --interval 30\n"));
        assert!(systemd.contains("WorkingDirectory=/w/100%% & <x>\n"));
        let plist = unit(Format::Launchd, exe, workspace, 30).content;
        assert!(plist.contains("<string>/w/100% &amp; &lt;x&gt;</string>"));
    }
}
