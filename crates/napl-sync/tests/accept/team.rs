use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use napl_store::store_hash::{object_name, ObjectKind};
use napl_store::store_io::read_object;

use crate::rig::Rig;
use crate::support::Fake;
use crate::{ensure, failed, Check};

const PROJECT: &str = "demo";
const BRANCH_REF: &str = "branches/main";

pub struct Team {
    fake: Fake,
    teammate: PathBuf,
}

fn copy_all(from: &Path, to: &Path) -> Check {
    std::fs::create_dir_all(to).map_err(|err| failed(format!("{}: {err}", to.display())))?;
    for entry in std::fs::read_dir(from)
        .map_err(|err| failed(format!("{}: {err}", from.display())))?
        .flatten()
    {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_all(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)
                .map_err(|err| failed(format!("{}: {err}", target.display())))?;
        }
    }
    Ok(())
}

fn head(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(".napl/store/HEAD"))
        .ok()
        .map(|text| text.trim().to_string())
}

impl Team {
    pub fn join(rig: &mut Rig, scratch: &Path) -> Check<Team> {
        let fake = Fake::start();
        fake.state().polls = 1;
        rig.env("XDG_CONFIG_HOME", &scratch.join("config").to_string_lossy());
        rig.env("NAPL_SYNC_CREDENTIALS", "file");
        for args in [
            ["login", "--server", fake.url.as_str()],
            ["link", "--project", PROJECT],
        ] {
            let (code, body) = rig.sync(&args)?;
            ensure(code == 0, || {
                format!("napl-sync {args:?} exited {code}: {body}")
            })?;
        }
        rig.commit_all("link")?;
        let teammate = scratch.join("teammate");
        copy_all(&rig.dir, &teammate)?;
        Ok(Team { fake, teammate })
    }

    pub fn verify(self, rig: &mut Rig, prompts: &[String], code: &BTreeSet<String>) -> Check {
        let (status, pushed) = rig.sync(&["push"])?;
        ensure(status == 0, || format!("push exited {status}: {pushed}"))?;
        ensure(
            matches!(pushed["outcome"].as_str(), Some("pushed" | "up-to-date")),
            || format!("push: {pushed}"),
        )?;
        let local = head(&rig.dir).ok_or_else(|| failed("no store HEAD after the scenario"))?;
        ensure(
            self.fake.state().refs.get(BRANCH_REF) == Some(&local),
            || {
                format!(
                    "{BRANCH_REF} is {:?}, local HEAD is {local}",
                    self.fake.state().refs.get(BRANCH_REF)
                )
            },
        )?;
        let prompt_files = rig.git_ok(&["ls-files", "*.napl"])?;
        for file in prompt_files.lines() {
            let name = object_name(ObjectKind::Blob, rig.read(file).as_bytes());
            ensure(self.fake.state().objects.contains_key(&name), || {
                format!("the hosted copy lacks the committed text of {file}")
            })?;
        }
        for prompt in prompts {
            ensure(!self.fake.sent_bytes(prompt), || {
                format!("a raw prompt left the machine: {prompt:?}")
            })?;
        }
        for line in code {
            ensure(!self.fake.sent_bytes(line), || {
                format!("code left the machine: {line:?}")
            })?;
        }
        let mine = rig.dir.clone();
        rig.dir = self.teammate.clone();
        let pulled = rig.sync(&["pull"]);
        rig.dir = mine;
        let (status, body) = pulled?;
        ensure(status == 0, || {
            format!("teammate pull exited {status}: {body}")
        })?;
        let held = read_object(&self.teammate.join(".napl/store"), &local)
            .map_err(|err| failed(format!("teammate store: {err}")))?;
        ensure(held.is_some(), || {
            format!("the teammate did not receive {local}: {body}")
        })?;
        ensure(head(&self.teammate) != Some(local.clone()), || {
            "pull moved the teammate's HEAD".to_string()
        })?;
        Ok(())
    }
}
