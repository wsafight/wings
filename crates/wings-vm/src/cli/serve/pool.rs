use super::*;

pub(super) static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static SHUTDOWN_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(unix)]
pub(super) extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe; ignoring EAGAIN/EBADF is intentional.
        let _ = unsafe { libc::write(fd, std::ptr::from_ref(&byte).cast(), 1) };
    }
}

#[cfg(unix)]
pub(super) struct ShutdownSignalGuard {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
}

#[cfg(unix)]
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
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_shutdown_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        }
        Self { read_fd, write_fd }
    }

    pub(super) fn wake_fd(&self) -> libc::c_int {
        self.read_fd
    }
}

#[cfg(unix)]
impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        SHUTDOWN_WAKE_FD.store(-1, Ordering::Release);
        if self.read_fd >= 0 {
            unsafe { libc::close(self.read_fd) };
        }
        if self.write_fd >= 0 {
            unsafe { libc::close(self.write_fd) };
        }
    }
}

#[cfg(not(unix))]
pub(super) struct ShutdownSignalGuard;

#[cfg(not(unix))]
impl ShutdownSignalGuard {
    pub(super) fn install() -> Self {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        Self
    }
}

#[cfg(any(not(unix), test))]
pub(super) struct ConnectionTracker {
    active: Mutex<usize>,
    idle: Condvar,
}

#[cfg(any(not(unix), test))]
impl ConnectionTracker {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(0),
            idle: Condvar::new(),
        })
    }

    pub(super) fn try_acquire(self: &Arc<Self>, limit: usize) -> Option<ConnectionGuard> {
        let mut count = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(ConnectionGuard(Arc::clone(self)))
    }

    pub(super) fn wait_until_idle(&self, deadline: Instant) -> bool {
        let mut count = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *count > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, _) = self
                .idle
                .wait_timeout(count, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            count = guard;
        }
        true
    }
}

#[cfg(any(not(unix), test))]
pub(super) struct ConnectionGuard(Arc<ConnectionTracker>);

#[cfg(any(not(unix), test))]
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut count = self
            .0
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.0.idle.notify_all();
        }
    }
}

#[cfg(any(not(unix), test))]
type ConnectionJob = Box<dyn FnOnce() + Send + 'static>;

#[cfg(any(not(unix), test))]
struct PoolQueue {
    jobs: VecDeque<ConnectionJob>,
    idle_workers: usize,
    spawned_workers: usize,
    closed: bool,
}

#[cfg(any(not(unix), test))]
pub(super) struct ServeWorkerPool {
    state: Arc<(Mutex<PoolQueue>, Condvar)>,
    handles: Mutex<Vec<thread::JoinHandle<()>>>,
    max_workers: usize,
    thread_name: &'static str,
    stack_size: usize,
}

#[cfg(any(not(unix), test))]
impl ServeWorkerPool {
    pub(super) fn new(max_workers: usize, thread_name: &'static str, stack_size: usize) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(PoolQueue {
                    jobs: VecDeque::new(),
                    idle_workers: 0,
                    spawned_workers: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
            handles: Mutex::new(Vec::new()),
            max_workers: max_workers.max(1),
            thread_name,
            stack_size,
        }
    }

    pub(super) fn submit(&self, job: ConnectionJob) -> Result<(), ConnectionJob> {
        let (lock, cvar) = &*self.state;
        let should_spawn = {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.closed {
                return Err(job);
            }
            queue.jobs.push_back(job);
            let spawn = queue.idle_workers == 0 && queue.spawned_workers < self.max_workers;
            if spawn {
                queue.spawned_workers += 1;
            }
            cvar.notify_one();
            spawn
        };
        if should_spawn {
            let state = Arc::clone(&self.state);
            match thread::Builder::new()
                .name(self.thread_name.into())
                .stack_size(self.stack_size)
                .spawn(move || Self::worker_loop(state))
            {
                Ok(handle) => {
                    self.handles
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(handle);
                }
                Err(_) => {
                    let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue.spawned_workers = queue.spawned_workers.saturating_sub(1);
                }
            }
        }
        Ok(())
    }

    fn worker_loop(state: Arc<(Mutex<PoolQueue>, Condvar)>) {
        let (lock, cvar) = &*state;
        loop {
            let job = {
                let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                loop {
                    if let Some(job) = queue.jobs.pop_front() {
                        break Some(job);
                    }
                    if queue.closed {
                        break None;
                    }
                    queue.idle_workers += 1;
                    queue = cvar
                        .wait(queue)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue.idle_workers = queue.idle_workers.saturating_sub(1);
                }
            };
            match job {
                Some(run) => run(),
                None => return,
            }
        }
    }

    pub(super) fn shutdown_and_join(&self) {
        let (lock, cvar) = &*self.state;
        {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.closed = true;
            cvar.notify_all();
        }
        let handles = std::mem::take(
            &mut *self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for handle in handles {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(super) fn spawned_workers(&self) -> usize {
        self.state
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .spawned_workers
    }
}

#[cfg(not(unix))]
pub(super) fn finish_graceful_drain(
    handle: &SchedulerHandle,
    tracker: &ConnectionTracker,
    pool: &ServeWorkerPool,
) {
    handle.begin_drain();
    let deadline = Instant::now() + GRACEFUL_DRAIN_TIMEOUT;
    let _ = tracker.wait_until_idle(deadline);
    pool.shutdown_and_join();
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _ = handle.drain(remaining.max(Duration::from_millis(50)));
}

#[cfg(all(unix, test))]
pub(super) fn wait_for_listener_ready(listener: &TcpListener, signal_guard: &ShutdownSignalGuard) {
    let mut pfds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: signal_guard.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let nfds: libc::nfds_t = if signal_guard.wake_fd() >= 0 { 2 } else { 1 };
    // SAFETY: `pfds` points to valid `pollfd` entries for `nfds` descriptors.
    let _ = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, ACCEPT_POLL_TIMEOUT_MS) };
}

#[cfg(not(unix))]
pub(super) fn wait_for_listener_ready(
    _listener: &TcpListener,
    _signal_guard: &ShutdownSignalGuard,
) {
    thread::sleep(ACCEPT_POLL_INTERVAL);
}
