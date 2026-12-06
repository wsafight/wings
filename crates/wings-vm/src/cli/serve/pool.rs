use super::*;

pub(super) static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe; ignoring EAGAIN/EBADF is intentional.
        let _ = unsafe { libc::write(fd, std::ptr::from_ref(&byte).cast(), 1) };
    }
}

pub(super) struct ShutdownSignalGuard {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
    prev_sigterm: Option<libc::sigaction>,
    prev_sigint: Option<libc::sigaction>,
}

impl ShutdownSignalGuard {
    pub(super) fn install() -> Self {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        let mut fds = [-1; 2];
        let (read_fd, write_fd) = if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            for &fd in &fds {
                unsafe {
                    let flags = libc::fcntl(fd, libc::F_GETFL);
                    if flags >= 0 {
                        let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    }
                    let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                    if fd_flags >= 0 {
                        let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                    }
                }
            }
            SHUTDOWN_WAKE_FD.store(fds[1], Ordering::Release);
            (fds[0], fds[1])
        } else {
            (-1, -1)
        };
        let (prev_sigterm, prev_sigint) = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_shutdown_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            let mut old_term: libc::sigaction = std::mem::zeroed();
            let prev_term = if libc::sigaction(libc::SIGTERM, &action, &mut old_term) == 0 {
                Some(old_term)
            } else {
                None
            };
            let mut old_int: libc::sigaction = std::mem::zeroed();
            let prev_int = if libc::sigaction(libc::SIGINT, &action, &mut old_int) == 0 {
                Some(old_int)
            } else {
                None
            };
            (prev_term, prev_int)
        };
        Self {
            read_fd,
            write_fd,
            prev_sigterm,
            prev_sigint,
        }
    }

    pub(super) fn wake_fd(&self) -> libc::c_int {
        self.read_fd
    }
}

impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        SHUTDOWN_WAKE_FD.store(-1, Ordering::Release);
        unsafe {
            if let Some(old) = self.prev_sigterm.as_ref() {
                let _ = libc::sigaction(libc::SIGTERM, old, std::ptr::null_mut());
            }
            if let Some(old) = self.prev_sigint.as_ref() {
                let _ = libc::sigaction(libc::SIGINT, old, std::ptr::null_mut());
            }
        }
        if self.read_fd >= 0 {
            unsafe { libc::close(self.read_fd) };
        }
        if self.write_fd >= 0 {
            unsafe { libc::close(self.write_fd) };
        }
    }
}
