//! The packaged supervisor's independent Linux lifetime keeper.
//!
//! With no threads or other children, the keeper is the subreaper of an
//! exclusively owned generation: router, core children, and their descendants.
//! Neither setsid nor creating/entering a *child* PID namespace escapes this
//! ownership. A detached descendant is adopted as its ancestors exit; the
//! kernel's ECHILD after reaping, not a proc snapshot, proves the tree drained.

use std::fs::{self, File};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::retirement::Retirement;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(25);
const DRAIN_LIMIT: Duration = Duration::from_secs(30);

/// The keeper's inherited volume lock and this router's exact generation.
pub struct Ownership(pub(crate) Retirement);

/// Call only in the initial, single-threaded process, before Tokio (or any
/// library with background threads). `start` runs only after fork in the
/// router child; the keeper itself never starts an executor or spawns helpers.
///
/// # Safety
/// The caller must ensure no other thread or concurrent process-wide signal
/// handler exists and that the keeper owns no children on entry.
pub unsafe fn run(base: &Path, start: impl Fn(Ownership) -> i32) -> io::Result<i32> {
    let ownership = Retirement::open_managed(base)?;
    let signals = Signals::new()?;
    // SAFETY: this single-threaded process owns no prior child, and its comm
    // string is terminated. Check all facilities before authorizing launches.
    checked(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
    set_name(c"saturn-keeper")?;
    fs::read("/proc/thread-self/children")?;
    let pid_of_keeper = checked(unsafe { libc::getpid() })?;
    let own_fd = pidfd(pid_of_keeper)?;
    if !matches!(owned(&own_fd), Ok(false)) {
        return Err(io::Error::other(
            "keeper cannot verify pidfd wait ownership",
        ));
    }
    signal(&own_fd, 0)?;
    drop(own_fd);
    if !matches!(reap()?, Reap::Empty) {
        return Err(io::Error::other("keeper already has a child"));
    }

    loop {
        if signals.read(0)? {
            return Ok(0);
        }
        let generation = generation()?;
        ownership.reserve_generation(&generation)?;
        // SAFETY: the caller guaranteed there are no other threads or signal
        // callbacks. All managed processes originate in this exclusive fork.
        let pid = checked(unsafe { libc::fork() })?;
        if pid == 0 {
            let code = match prepare_router(&signals, pid_of_keeper) {
                Ok(()) => {
                    drop(signals);
                    let mut ownership = ownership;
                    ownership.managed(generation);
                    start(Ownership(ownership))
                }
                Err(error) => {
                    eprintln!("FATAL: cannot initialize canvas manager: {error}");
                    1
                }
            };
            std::process::exit(code);
        }
        let router = pidfd(pid)?;
        let (status, shutting_down) = wait_for_router(pid, &router, &signals)?;
        let shutting_down = drain(&signals)? || shutting_down;
        ownership.record_drained(&generation)?;
        if shutting_down || !libc::WIFSIGNALED(status) || libc::WTERMSIG(status) != libc::SIGKILL {
            return Ok(if shutting_down {
                0
            } else if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                128 + libc::WTERMSIG(status)
            });
        }
        eprintln!("[saturn-keeper] canvas manager killed; verified drain, restarting");
    }
}

fn prepare_router(signals: &Signals, keeper: libc::pid_t) -> io::Result<()> {
    // Stop routing immediately if the keeper itself dies. That death does
    // NOT prove extinction or permit clearing any outstanding markers. The
    // parent check handles death in the interval before prctl can arm it.
    checked(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) })?;
    if unsafe { libc::getppid() } != keeper {
        return Err(io::Error::other("canvas manager keeper died during fork"));
    }
    set_name(c"saturn-supervis")?;
    signals.for_child()
}

fn generation() -> io::Result<String> {
    use std::io::Read;
    let mut random = [0_u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(random.iter().map(|b| format!("{b:02x}")).collect())
}

fn set_name(name: &std::ffi::CStr) -> io::Result<()> {
    // SAFETY: PR_SET_NAME copies up to 16 bytes from this terminated string.
    checked(unsafe { libc::prctl(libc::PR_SET_NAME, name.as_ptr(), 0, 0, 0) }).map(|_| ())
}

fn checked(value: libc::c_int) -> io::Result<libc::c_int> {
    (value >= 0)
        .then_some(value)
        .ok_or_else(io::Error::last_os_error)
}

fn checked_fd(fd: RawFd) -> io::Result<File> {
    // SAFETY: nonnegative syscall result transfers ownership of a new fd.
    checked(fd).map(|fd| unsafe { File::from_raw_fd(fd) })
}

fn pidfd(pid: libc::pid_t) -> io::Result<File> {
    // SAFETY: pidfd_open validates the scalar PID and returns a CLOEXEC fd.
    checked_fd(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as RawFd })
}

fn owned(fd: &File) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    loop {
        // SAFETY: output is writable; P_PIDFD selects exactly the pinned
        // process. WNOWAIT preserves any exit status for the only reaper.
        let result = checked(unsafe {
            libc::waitid(
                libc::P_PIDFD,
                fd.as_raw_fd() as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT | libc::__WALL,
            )
        });
        match result {
            Ok(_) => return Ok(true),
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn signal(fd: &File, number: libc::c_int) -> io::Result<()> {
    // SAFETY: a pidfd identifies the pinned target even across PID reuse.
    match checked(unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            number,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        ) as libc::c_int
    }) {
        Ok(_) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        Err(error) => Err(error),
    }
}

enum Reap {
    Empty,
    Live,
    Exited(libc::pid_t, libc::c_int),
}

fn reap() -> io::Result<Reap> {
    let mut status = 0;
    loop {
        // SAFETY: status is writable. __WALL also includes Linux clone
        // children with a non-SIGCHLD exit signal. Only this thread reaps.
        let result =
            checked(unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL) });
        match result {
            Ok(0) => return Ok(Reap::Live),
            Ok(pid) => return Ok(Reap::Exited(pid, status)),
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return Ok(Reap::Empty),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn wait_for_router(pid: libc::pid_t, router: &File, signals: &Signals) -> io::Result<(i32, bool)> {
    let mut stopping = None;
    loop {
        let live = match reap()? {
            Reap::Exited(child, status) if child == pid => return Ok((status, stopping.is_some())),
            Reap::Exited(_, _) => false,
            Reap::Live => true,
            Reap::Empty => return Err(io::Error::other("manager exit was not witnessed")),
        };
        let stop = signals.read(if live { 200 } else { 0 })?;
        if stop && stopping.is_none() && owned(router)? {
            signal(router, libc::SIGTERM)?;
            stopping = Some(Instant::now());
        }
        if stopping.is_some_and(|since| since.elapsed() >= SHUTDOWN_GRACE) && owned(router)? {
            signal(router, libc::SIGKILL)?;
        }
    }
}

fn drain(signals: &Signals) -> io::Result<bool> {
    let deadline = Instant::now() + DRAIN_LIMIT;
    let mut stopping = false;
    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::other("canvas manager descendants did not drain"));
        }
        match reap()? {
            Reap::Empty => return Ok(signals.read(0)? || stopping),
            Reap::Exited(_, _) => continue,
            Reap::Live => {}
        }
        // Proc only supplies candidates. A concurrent adoption/exit can omit
        // or race these entries. Never conclude extinction from this list or
        // signal a numeric PID; re-check both kernel wait and owned pidfd.
        let children = fs::read_to_string("/proc/thread-self/children")?;
        for candidate in children.split_whitespace() {
            let pid = candidate.parse().map_err(io::Error::other)?;
            match pidfd(pid) {
                Ok(fd) if owned(&fd)? => signal(&fd, libc::SIGKILL)?,
                Ok(_) => {}
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => return Err(error),
            }
        }
        stopping |= signals.read(25)?;
    }
}

struct Signals {
    mask: libc::sigset_t,
    fd: File,
}

impl Signals {
    fn new() -> io::Result<Self> {
        // SAFETY: sigemptyset initializes the output sets. Install default
        // SIGCHLD handling (no SIG_IGN or SA_NOCLDWAIT) before any fork.
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        checked(unsafe { libc::sigemptyset(&mut mask) })?;
        checked(unsafe { libc::sigemptyset(&mut action.sa_mask) })?;
        action.sa_sigaction = libc::SIG_DFL;
        for number in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT] {
            checked(unsafe { libc::sigaction(number, &action, std::ptr::null_mut()) })?;
            checked(unsafe { libc::sigaddset(&mut mask, number) })?;
        }
        checked(unsafe { libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) })?;
        let fd = checked_fd(unsafe {
            libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK)
        })?;
        Ok(Self { mask, fd })
    }

    fn for_child(&self) -> io::Result<()> {
        // SAFETY: only the freshly forked router uses this method; the keeper
        // keeps all three signals blocked for its signalfd.
        checked(unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, &self.mask, std::ptr::null_mut()) })?;
        Ok(())
    }

    fn read(&self, millis: libc::c_int) -> io::Result<bool> {
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll references one valid pollfd. The descriptor reads
        // complete signalfd_siginfo records, with nonblocking reads thereafter.
        let n = match checked(unsafe { libc::poll(&mut poll, 1, millis) }) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(false),
            result => result?,
        };
        let mut stop = false;
        if n != 0 {
            loop {
                let mut info = MaybeUninit::<libc::signalfd_siginfo>::uninit();
                let size = std::mem::size_of::<libc::signalfd_siginfo>();
                let read =
                    unsafe { libc::read(self.fd.as_raw_fd(), info.as_mut_ptr().cast(), size) };
                if read == size as isize {
                    let number = unsafe { info.assume_init() }.ssi_signo as libc::c_int;
                    stop |= matches!(number, libc::SIGTERM | libc::SIGINT);
                } else if read < 0 {
                    let error = io::Error::last_os_error();
                    match error.kind() {
                        io::ErrorKind::Interrupted => continue,
                        io::ErrorKind::WouldBlock => break,
                        _ => return Err(error),
                    }
                } else {
                    return Err(io::Error::other("incomplete keeper signal record"));
                }
            }
        }
        Ok(stop)
    }
}
