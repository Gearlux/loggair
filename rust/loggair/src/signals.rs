//! Runtime POSIX signal handlers (`reload_signal` and `debug_signal`).
//!
//! Raw POSIX signal handlers interrupt arbitrary instructions on the thread they hit,
//! so acquiring any non-reentrant logging or allocator lock inside the handler risks
//! self-deadlock. Instead, the raw handler only writes 1 byte (`signum`) to a
//! non-blocking POSIX self-pipe (`libc::write` is async-signal-safe), and a background
//! watcher thread spawns a short-lived worker thread (`loggair-signal-{reload|debug}`)
//! that waits on locks like any ordinary thread.
//!
//! Original `sigaction` dispositions are saved on first install and restored by
//! [`crate::reset_logging`].

use std::time::Duration;

#[cfg(unix)]
mod imp {
    use std::collections::HashMap;
    use std::mem::MaybeUninit;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::{Condvar, LazyLock, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use crate::settings::resolve_signal_number;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SignalMode {
        Reload,
        Debug,
    }

    static PIPE_READ_FD: AtomicI32 = AtomicI32::new(-1);
    static PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    struct SignalBookkeeping {
        watcher_started: bool,
        modes: HashMap<i32, SignalMode>,
        originals: HashMap<i32, libc::sigaction>,
        completed_count: u64,
        last_thread: Option<JoinHandle<()>>,
    }

    static BOOKKEEPING: LazyLock<(Mutex<SignalBookkeeping>, Condvar)> = LazyLock::new(|| {
        (
            Mutex::new(SignalBookkeeping {
                watcher_started: false,
                modes: HashMap::new(),
                originals: HashMap::new(),
                completed_count: 0,
                last_thread: None,
            }),
            Condvar::new(),
        )
    });

    static ACTION_LOCK: Mutex<()> = Mutex::new(());

    extern "C" fn raw_signal_handler(signum: libc::c_int) {
        let fd = PIPE_WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = [signum as u8];
            // SAFETY: `libc::write` on a valid non-blocking pipe fd with a 1-byte stack
            // buffer is POSIX async-signal-safe (`signal-safety(7)`).
            unsafe {
                let _ = libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1);
            }
        }
    }

    fn ensure_watcher_started(bk: &mut SignalBookkeeping) {
        if bk.watcher_started {
            return;
        }
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        // Make write end non-blocking so the signal handler can never block even under a storm.
        // SAFETY: `fds[1]` was just returned by `pipe()`.
        unsafe {
            let flags = libc::fcntl(fds[1], libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let _ = libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            let _ = libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        }
        PIPE_READ_FD.store(fds[0], Ordering::SeqCst);
        PIPE_WRITE_FD.store(fds[1], Ordering::SeqCst);
        bk.watcher_started = true;

        let read_fd = fds[0];
        let _ = thread::Builder::new()
            .name("loggair-signal-watcher".to_string())
            .spawn(move || watcher_loop(read_fd));
    }

    fn watcher_loop(read_fd: libc::c_int) {
        let mut buf = [0u8; 1];
        loop {
            // SAFETY: `read_fd` stays open for the lifetime of the process watcher thread.
            let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast::<libc::c_void>(), 1) };
            if n <= 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let signum = i32::from(buf[0]);
            let mode_opt = {
                let (lock, _) = &*BOOKKEEPING;
                let bk = lock.lock().unwrap_or_else(|e| e.into_inner());
                bk.modes.get(&signum).copied()
            };
            let Some(mode) = mode_opt else {
                continue;
            };
            let thread_name = match mode {
                SignalMode::Reload => "loggair-signal-reload",
                SignalMode::Debug => "loggair-signal-debug",
            };
            if let Ok(handle) =
                thread::Builder::new()
                    .name(thread_name.to_string())
                    .spawn(move || {
                        let _serial = ACTION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                        match mode {
                            SignalMode::Reload => crate::core::apply_reload_signal(),
                            SignalMode::Debug => crate::core::apply_debug_toggle_signal(),
                        }
                        let (lock, cvar) = &*BOOKKEEPING;
                        let mut bk = lock.lock().unwrap_or_else(|e| e.into_inner());
                        bk.completed_count += 1;
                        cvar.notify_all();
                    })
            {
                let (lock, _) = &*BOOKKEEPING;
                let mut bk = lock.lock().unwrap_or_else(|e| e.into_inner());
                bk.last_thread = Some(handle);
            }
        }
    }

    pub fn install_signal_handlers(reload_sig: Option<&str>, debug_sig: Option<&str>) {
        // Avoid re-installing from inside the signal worker thread itself.
        if let Some(name) = thread::current().name() {
            if name.starts_with("loggair-signal-") {
                return;
            }
        }

        let pairs = [
            (reload_sig, SignalMode::Reload),
            (debug_sig, SignalMode::Debug),
        ];

        let (lock, _) = &*BOOKKEEPING;
        let mut bk = lock.lock().unwrap_or_else(|e| e.into_inner());

        for (spec_opt, mode) in pairs {
            let Some(spec) = spec_opt else {
                continue;
            };
            let Ok(signum) = resolve_signal_number(spec) else {
                continue;
            };
            ensure_watcher_started(&mut bk);
            bk.modes.insert(signum, mode);

            // SAFETY: Zero-initializing `sigaction` and populating `sa_sigaction` + `sa_mask` + `SA_RESTART`.
            unsafe {
                let mut action: libc::sigaction = MaybeUninit::zeroed().assume_init();
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_flags = libc::SA_RESTART;
                action.sa_sigaction = raw_signal_handler as *const () as usize;

                let mut prev: libc::sigaction = MaybeUninit::zeroed().assume_init();
                if libc::sigaction(signum, &action, &mut prev) == 0 {
                    bk.originals.entry(signum).or_insert(prev);
                }
            }
        }
    }

    pub fn teardown_signal_handlers() {
        let (lock, _) = &*BOOKKEEPING;
        let mut bk = lock.lock().unwrap_or_else(|e| e.into_inner());
        bk.modes.clear();
        let originals = std::mem::take(&mut bk.originals);
        let last_thread = bk.last_thread.take();
        drop(bk);

        if let Some(handle) = last_thread {
            let _ = handle.join();
        }

        for (signum, orig) in originals {
            // SAFETY: Restoring previously saved `libc::sigaction` returned by `sigaction()`.
            unsafe {
                let _ = libc::sigaction(signum, &orig, std::ptr::null_mut());
            }
        }
    }

    pub fn signal_completed_count() -> u64 {
        let (lock, _) = &*BOOKKEEPING;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .completed_count
    }

    pub fn wait_for_signal_count_past(previous: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*BOOKKEEPING;
        let mut bk = lock.lock().unwrap_or_else(|e| e.into_inner());
        while bk.completed_count <= previous {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next_bk, res) = cvar
                .wait_timeout(bk, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            bk = next_bk;
            if res.timed_out() {
                break;
            }
        }
        let done = bk.completed_count > previous;
        let handle = bk.last_thread.take();
        drop(bk);
        if let Some(h) = handle {
            let _ = h.join();
        }
        done
    }
}

#[cfg(unix)]
pub(crate) use imp::{install_signal_handlers, teardown_signal_handlers};

/// Current count of completed runtime signal actions (deterministic test synchronization).
#[cfg(unix)]
pub fn signal_completed_count() -> u64 {
    imp::signal_completed_count()
}

/// Wait up to `timeout` for a signal worker action after `previous` count to finish and join.
#[cfg(unix)]
pub fn wait_for_signal_count_past(previous: u64, timeout: Duration) -> bool {
    imp::wait_for_signal_count_past(previous, timeout)
}

#[cfg(not(unix))]
pub(crate) fn install_signal_handlers(_reload_sig: Option<&str>, _debug_sig: Option<&str>) {}

#[cfg(not(unix))]
pub(crate) fn teardown_signal_handlers() {}

#[cfg(not(unix))]
pub fn signal_completed_count() -> u64 {
    0
}

#[cfg(not(unix))]
pub fn wait_for_signal_count_past(_previous: u64, _timeout: Duration) -> bool {
    false
}
