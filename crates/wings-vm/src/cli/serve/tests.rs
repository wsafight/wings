use super::*;
use std::io::Cursor;

#[test]
fn read_bounded_line_handles_multiline_eof_and_limit() {
    let mut reader = BufReader::new(Cursor::new(b"first\nsecond\nlast-no-newline".as_slice()));
    let mut line = Vec::new();

    assert!(read_bounded_line(&mut reader, &mut line, 64).unwrap());
    assert_eq!(line, b"first\n");
    assert!(read_bounded_line(&mut reader, &mut line, 64).unwrap());
    assert_eq!(line, b"second\n");
    assert!(read_bounded_line(&mut reader, &mut line, 64).unwrap());
    assert_eq!(line, b"last-no-newline");
    assert!(!read_bounded_line(&mut reader, &mut line, 64).unwrap());

    let mut oversized = BufReader::new(Cursor::new(b"0123456789abcdef\n".as_slice()));
    let err = read_bounded_line(&mut oversized, &mut line, 8).unwrap_err();
    assert_eq!(err, "input line exceeds 64 KiB");
}

#[test]
fn serve_protocol_metadata_and_rejections_match_wire_contract() {
    assert_eq!(ServeProtocol::Tcp.scheme(), "tcp");
    assert_eq!(ServeProtocol::Tcp.label(), "TCP");
    assert_eq!(ServeProtocol::Tcp.thread_name(), "wings-tcp-conn");
    assert_eq!(ServeProtocol::Http.scheme(), "http");
    assert_eq!(ServeProtocol::Http.label(), "HTTP");
    assert_eq!(ServeProtocol::Http.thread_name(), "wings-http-conn");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let mut client_tcp = TcpStream::connect(addr).unwrap();
    let (mut server_tcp, _) = listener.accept().unwrap();
    ServeProtocol::Tcp.write_rejection(&mut server_tcp, b"{\"error\":\"server_busy\"}\n");
    drop(server_tcp);
    let mut tcp_buf = String::new();
    client_tcp.read_to_string(&mut tcp_buf).unwrap();
    assert_eq!(tcp_buf, "{\"error\":\"server_busy\"}\n");

    let mut client_http = TcpStream::connect(addr).unwrap();
    let (mut server_http, _) = listener.accept().unwrap();
    ServeProtocol::Http.write_rejection(&mut server_http, b"{\"error\":\"server_busy\"}\n");
    drop(server_http);
    let mut http_buf = String::new();
    client_http.read_to_string(&mut http_buf).unwrap();
    assert!(http_buf.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
    assert!(http_buf.contains("Connection: close\r\n"));
    assert!(http_buf.ends_with("\r\n\r\n{\"error\":\"server_busy\"}\n"));
}

#[cfg(unix)]
#[test]
fn poll_wakes_immediately_on_incoming_connection_and_shutdown_pipe() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let guard = ShutdownSignalGuard::install();

    // 1. Incoming connection wakes poll immediately (well below 200ms timeout).
    let _client = TcpStream::connect(addr).unwrap();
    let started = Instant::now();
    wait_for_listener_ready(&listener, &guard);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "listener poll took {:?} despite pending connection",
        started.elapsed()
    );
    let _accepted = listener.accept().unwrap();

    // 2. Shutdown signal handler writes to self-pipe and wakes poll immediately.
    assert!(!SHUTDOWN_REQUESTED.load(Ordering::Acquire));
    handle_shutdown_signal(libc::SIGTERM);
    assert!(SHUTDOWN_REQUESTED.load(Ordering::Acquire));
    let started = Instant::now();
    wait_for_listener_ready(&listener, &guard);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "shutdown pipe poll took {:?}",
        started.elapsed()
    );
    drop(guard);
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
}

#[test]
fn connection_tracker_enforces_limit_and_wakes_drain_immediately() {
    let tracker = ConnectionTracker::new();
    let g1 = tracker.try_acquire(2).expect("first slot");
    let g2 = tracker.try_acquire(2).expect("second slot");
    assert!(tracker.try_acquire(2).is_none());

    // Dropping g1 frees one slot while tracker is still non-idle.
    drop(g1);
    assert!(!tracker.wait_until_idle(Instant::now() + Duration::from_millis(5)));

    // Releasing the last guard from another thread wakes wait_until_idle immediately.
    let t_clone = Arc::clone(&tracker);
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(10));
        drop(g2);
    });
    let started = Instant::now();
    assert!(t_clone.wait_until_idle(Instant::now() + Duration::from_secs(1)));
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "condvar drain took {:?}",
        started.elapsed()
    );
    releaser.join().unwrap();
}

#[test]
fn serve_worker_pool_reuses_threads_and_drains_cleanly() {
    let pool = ServeWorkerPool::new(4, "wings-test-pool", CONNECTION_THREAD_STACK);
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for _ in 0..24 {
        let done = Arc::clone(&completed);
        assert!(
            pool.submit(Box::new(move || {
                thread::sleep(Duration::from_millis(1));
                done.fetch_add(1, Ordering::AcqRel);
            }))
            .is_ok()
        );
    }
    pool.shutdown_and_join();
    assert_eq!(completed.load(Ordering::Acquire), 24);
    assert!(pool.spawned_workers() >= 1 && pool.spawned_workers() <= 4);
    // Submitting after shutdown is rejected cleanly.
    assert!(pool.submit(Box::new(|| {})).is_err());
}
