//! Keep worker-controlled processes from creating or mutating mount aliases.

use std::io;

#[cfg(all(
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
const MOUNT_SYSCALLS: [libc::c_long; 11] = [
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_open_tree,
    libc::SYS_move_mount,
    libc::SYS_fsopen,
    libc::SYS_fsconfig,
    libc::SYS_fsmount,
    libc::SYS_fspick,
    libc::SYS_mount_setattr,
    467, // open_tree_attr, not in the pinned libc yet.
];

#[cfg(all(
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
const FILTER_SIZE: usize = 6 + 2 * MOUNT_SYSCALLS.len() + 1;

#[cfg(all(
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn filter() -> [libc::sock_filter; FILTER_SIZE] {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc000_00b7;
    const fn rule(code: u32, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        }
    }
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let eq = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let deny = rule(ret, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
    let kill = rule(ret, 0, 0, libc::SECCOMP_RET_KILL_PROCESS);
    let mut rules = [deny; FILTER_SIZE];
    rules[0] = rule(load, 0, 0, 4); // seccomp_data.arch
    rules[1] = rule(eq, 1, 0, ARCH);
    rules[2] = kill;
    // The x32 ABI shares the audit arch but uses tagged syscall numbers.
    rules[3] = rule(load, 0, 0, 0); // seccomp_data.nr
    rules[4] = rule(
        libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K,
        0,
        1,
        0x4000_0000,
    );
    rules[5] = kill;
    for (index, number) in MOUNT_SYSCALLS.into_iter().enumerate() {
        rules[6 + index * 2] = rule(eq, 0, 1, number as u32);
    }
    rules[FILTER_SIZE - 1] = rule(ret, 0, 0, libc::SECCOMP_RET_ALLOW);
    rules
}

// Called in pre_exec: no allocation, locks or worker-controlled code.
pub(super) fn install() -> io::Result<()> {
    #[cfg(all(
        target_pointer_width = "64",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let mut rules = filter();
        let program = libc::sock_fprog {
            len: rules.len() as u16,
            filter: rules.as_mut_ptr(),
        };
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
            || unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) }
                != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(all(
        target_pointer_width = "64",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

#[cfg(all(
    test,
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests {
    use super::{install, io, MOUNT_SYSCALLS};
    use std::os::unix::process::CommandExt;

    #[test]
    fn worker_filter_denies_mounts_and_keeps_ordinary_exec() {
        let mut command = std::process::Command::new("/bin/true");
        // Invalid pointers/descriptors cannot create mounts without the filter.
        unsafe {
            command.pre_exec(|| {
                install()?;
                for syscall in MOUNT_SYSCALLS {
                    if libc::syscall(syscall, usize::MAX, 0usize, 0usize, 0usize, 0usize, 0usize)
                        != -1
                        || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM)
                    {
                        return Err(io::Error::from_raw_os_error(libc::EINVAL));
                    }
                }
                Ok(())
            });
        }
        assert!(command.status().unwrap().success());
    }
}
