use std::mem::{size_of, MaybeUninit};
use std::ptr;

use super::darwin::{c_string, darwin_facts, parse_arguments, walk_ancestors, Ancestor};
use super::presence::Facts;

fn argument_limit() -> Option<usize> {
    let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut limit: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>();
    let status = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            ptr::from_mut(&mut limit).cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    usize::try_from(limit).ok().filter(|_| status == 0)
}

fn argument_bytes(pid: u32) -> Option<Vec<u8>> {
    let mut name = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        libc::c_int::try_from(pid).ok()?,
    ];
    let mut buffer = vec![0u8; argument_limit()?];
    let mut size = buffer.len();
    let status = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size >= buffer.len() {
        return None;
    }
    buffer.truncate(size);
    Some(buffer)
}

fn short_info(pid: libc::c_int) -> Option<libc::proc_bsdshortinfo> {
    let mut info = MaybeUninit::<libc::proc_bsdshortinfo>::uninit();
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdshortinfo>()).ok()?;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    (written == size).then(|| unsafe { info.assume_init() })
}

fn executable(pid: libc::c_int) -> Option<String> {
    let mut buffer = vec![0u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(buffer.len()).ok()?;
    let written = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size) };
    (written > 0).then(|| c_string(&buffer))
}

fn ancestor(pid: u32) -> Option<Ancestor> {
    let id = libc::c_int::try_from(pid).ok()?;
    let info = short_info(id)?;
    let words =
        argument_bytes(pid).and_then(|raw| parse_arguments(&raw).map(|arguments| arguments.words));
    Some(Ancestor {
        parent: info.pbsi_ppid,
        name: c_string(&info.pbsi_comm.map(|byte| byte.to_ne_bytes()[0])),
        superuser: info.pbsi_uid == 0,
        executable: executable(id),
        words,
    })
}

pub(super) fn process_facts() -> Facts {
    let own = std::process::id();
    darwin_facts(
        argument_bytes(own).as_deref(),
        walk_ancestors(own, ancestor),
    )
}
