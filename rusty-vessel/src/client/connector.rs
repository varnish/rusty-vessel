// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Connections to a server made by waiting for one to be there.

use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::socket::{UnixAddr, connect};

use crate::client::connection::Connection;
use crate::client::error::{ClientError, Result};

/// Pause before a new connection attempt after one failed.
const RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Socket timeout for the handshake once the server has sent its
/// greeting.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often [`Connector::connect`] calls its `wait`.
const WAIT_TICK: Duration = Duration::from_millis(100);

/// Where a [`Connector`]'s connection attempt stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectorState {
    /// No attempt under way: before the first poll, or after a
    /// connection or an error was returned.
    Idle,
    /// No socket at the path.
    NoSocket,
    /// A socket at the path that nothing listens on.
    NotListening,
    /// The server's listen queue is full.
    QueueFull,
    /// In the listen queue, waiting for the server to accept.
    Queued,
    /// The server closed the connection before the handshake completed.
    Closed,
}

impl fmt::Display for ConnectorState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ConnectorState::Idle => "no attempt under way",
            ConnectorState::NoSocket => "no socket",
            ConnectorState::NotListening => "nothing listening",
            ConnectorState::QueueFull => "listen queue full",
            ConnectorState::Queued => "waiting to be accepted",
            ConnectorState::Closed => "closed before the handshake completed",
        })
    }
}

/// Makes connections to the server at a path, waiting for one to be
/// there.
///
/// [`poll`](Self::poll) tries again while there is no socket at the
/// path, nothing listens on it, its listen queue is full, or the server
/// closes the connection before the handshake completes. In the listen
/// queue it waits for the server to accept. Any other failure is
/// returned.
pub struct Connector {
    path: PathBuf,
    client_name: String,
    state: ConnectorState,
    /// The attempt in the listen queue.
    queued: Option<UnixStream>,
    /// No new attempt before this instant.
    retry_at: Option<Instant>,
}

/// What [`wait_for_greeting`] found on a queued socket.
enum Greeting {
    /// The deadline passed with nothing to read.
    Pending,
    /// The server's greeting is there to read.
    Arrived,
    /// The connection is closed.
    Closed,
}

impl Connector {
    /// A connector to the server listening at `path`, identifying as
    /// `client_name`. It makes no attempt until polled.
    pub fn new(path: &Path, client_name: &str) -> Connector {
        Connector {
            path: path.to_path_buf(),
            client_name: client_name.to_string(),
            state: ConnectorState::Idle,
            queued: None,
            retry_at: None,
        }
    }

    /// Wait up to `timeout` for a connection, or indefinitely on `None`.
    /// `Ok(None)` means the timeout elapsed first; [`state`](Self::state)
    /// says what the connector is waiting for. Once the server has sent
    /// its greeting, the handshake completes within this call, which
    /// can then outlast `timeout`.
    pub fn poll(&mut self, timeout: Option<Duration>) -> Result<Option<Connection>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let Some(stream) = &self.queued else {
                if let Some(at) = self.retry_at
                    && !sleep_until(at, deadline)
                {
                    return Ok(None);
                }
                if let Err(e) = self.attempt() {
                    self.reset();
                    return Err(e);
                }
                continue;
            };

            let greeting = match wait_for_greeting(stream, deadline) {
                Ok(greeting) => greeting,
                Err(e) => {
                    self.reset();
                    return Err(e.into());
                }
            };
            match greeting {
                Greeting::Pending => return Ok(None),
                Greeting::Closed => self.closed(),
                Greeting::Arrived => {
                    let stream = self.queued.take().unwrap();
                    match self.handshake(stream) {
                        Ok(connection) => {
                            self.reset();
                            return Ok(Some(connection));
                        }
                        Err(ClientError::Io(e)) if server_went_away(&e) => self.closed(),
                        Err(e) => {
                            self.reset();
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    /// Where the connection attempt stands.
    pub fn state(&self) -> ConnectorState {
        self.state
    }

    /// Wait up to `timeout`, or indefinitely on `None`, for a
    /// connection, calling `wait` with the [`state`](Self::state) every
    /// 100 ms while there is none. `Ok(None)` if `wait` breaks;
    /// [`ClientError::Timeout`] if `timeout` passes first. Either way
    /// the connector keeps its attempt, which a later call continues.
    pub fn connect(
        &mut self,
        timeout: Option<Duration>,
        mut wait: impl FnMut(ConnectorState) -> ControlFlow<()>,
    ) -> Result<Option<Connection>> {
        let start = Instant::now();
        loop {
            let tick = timeout.map_or(WAIT_TICK, |timeout| {
                timeout.saturating_sub(start.elapsed()).min(WAIT_TICK)
            });
            if let Some(connection) = self.poll(Some(tick))? {
                return Ok(Some(connection));
            }
            if wait(self.state).is_break() {
                return Ok(None);
            }
            if timeout.is_some_and(|timeout| start.elapsed() >= timeout) {
                return Err(ClientError::Timeout);
            }
        }
    }

    /// Connect a non-blocking socket to the path: into the listen queue,
    /// or, failing that for a reason that can pass, set the state and
    /// when to try again.
    fn attempt(&mut self) -> Result<()> {
        let addr = UnixAddr::new(self.path.as_path()).map_err(io::Error::from)?;
        let stream = UnixStream::from(crate::util::unix_stream_socket().map_err(io::Error::from)?);
        stream.set_nonblocking(true)?;
        // The handshake's timeouts, set while the socket is fresh: macOS
        // refuses socket options on a socket whose peer has closed.
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        match connect(stream.as_raw_fd(), &addr) {
            Ok(()) => {
                self.queued = Some(stream);
                self.state = ConnectorState::Queued;
            }
            Err(e) => {
                self.state = match e {
                    Errno::ENOENT => ConnectorState::NoSocket,
                    Errno::ECONNREFUSED => ConnectorState::NotListening,
                    Errno::EAGAIN => ConnectorState::QueueFull,
                    e => return Err(io::Error::from(e).into()),
                };
                self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            }
        }
        Ok(())
    }

    /// Run the handshake on a queued socket the server has greeted on.
    fn handshake(&self, stream: UnixStream) -> Result<Connection> {
        stream.set_nonblocking(false)?;
        Connection::handshake(stream, &self.path, &self.client_name)
    }

    /// The server closed the attempt: try again after the retry interval.
    fn closed(&mut self) {
        self.queued = None;
        self.state = ConnectorState::Closed;
        self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
    }

    /// End the attempt: the next poll starts a new one at once.
    fn reset(&mut self) {
        self.queued = None;
        self.state = ConnectorState::Idle;
        self.retry_at = None;
    }
}

/// Whether `error` means the server closed the connection.
fn server_went_away(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

/// Sleep until `at`, or until `deadline` if that comes first. Returns
/// whether `at` was reached.
fn sleep_until(at: Instant, deadline: Option<Instant>) -> bool {
    let reached = deadline.is_none_or(|deadline| at <= deadline);
    let until = if reached { at } else { deadline.unwrap() };
    std::thread::sleep(until.saturating_duration_since(Instant::now()));
    reached
}

/// Wait until `deadline`, or indefinitely on `None`, for the server's
/// greeting on the non-blocking queued socket `stream`.
fn wait_for_greeting(stream: &UnixStream, deadline: Option<Instant>) -> io::Result<Greeting> {
    loop {
        let mut byte = 0u8;
        // Safety: a one-byte buffer of matching length on an fd `stream`
        // owns.
        let n = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            return Ok(Greeting::Arrived);
        }
        if n == 0 {
            return Ok(Greeting::Closed);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => {}
            _ if server_went_away(&error) => return Ok(Greeting::Closed),
            _ => return Err(error),
        }

        let timeout_ms = match deadline {
            None => -1,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(Greeting::Pending);
                }
                left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
            }
        };
        let mut pfd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Safety: one pollfd for an fd `stream` owns.
        match unsafe { libc::poll(&mut pfd, 1, timeout_ms) } {
            0 => return Ok(Greeting::Pending),
            n if n < 0 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;

    use tempfile::tempdir;

    use crate::protocol::{Handshake, QueryOptions};
    use crate::registry::RecordSpec;
    use crate::server::{Server, ServerSettings};

    const TICK: Duration = Duration::from_millis(50);
    const PATIENCE: Duration = Duration::from_secs(5);

    #[test]
    fn connect_gives_up_after_its_timeout() {
        let dir = tempdir().unwrap();
        let mut connector = Connector::new(&dir.path().join("listen"), "test-client");
        let mut seen = Vec::new();
        let start = Instant::now();
        let Err(error) = connector.connect(Some(TICK), |state| {
            seen.push(state);
            ControlFlow::Continue(())
        }) else {
            panic!("with no server the connect must time out");
        };
        assert!(matches!(error, ClientError::Timeout), "got {error}");
        assert!(start.elapsed() >= TICK);
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|&state| state == ConnectorState::NoSocket));
    }

    #[test]
    fn connect_ends_when_wait_breaks() {
        let dir = tempdir().unwrap();
        let mut connector = Connector::new(&dir.path().join("listen"), "test-client");
        let mut calls = 0;
        let connection = connector
            .connect(None, |_| {
                calls += 1;
                ControlFlow::Break(())
            })
            .unwrap();
        assert!(connection.is_none());
        assert_eq!(calls, 1);
    }

    #[test]
    fn connect_returns_the_connection() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let mut connector = Connector::new(&path, "test-client");
        let connection = connector
            .connect(Some(PATIENCE), |_| ControlFlow::Continue(()))
            .unwrap()
            .unwrap();
        assert_eq!(connection.server_info().name, "rusty-vessel-server");
    }

    #[test]
    fn waits_while_there_is_no_socket() {
        let dir = tempdir().unwrap();
        let mut connector = Connector::new(&dir.path().join("listen"), "test-client");
        assert_eq!(connector.state(), ConnectorState::Idle);
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        assert_eq!(connector.state(), ConnectorState::NoSocket);
    }

    #[test]
    fn waits_while_the_socket_is_not_listening() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let sock = crate::util::unix_stream_socket().unwrap();
        nix::sys::socket::bind(sock.as_raw_fd(), &UnixAddr::new(&path).unwrap()).unwrap();

        let mut connector = Connector::new(&path, "test-client");
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        assert_eq!(connector.state(), ConnectorState::NotListening);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn waits_while_the_listen_queue_is_full() {
        use nix::sys::socket::{Backlog, listen};

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let sock = crate::util::unix_stream_socket().unwrap();
        nix::sys::socket::bind(sock.as_raw_fd(), &UnixAddr::new(&path).unwrap()).unwrap();
        listen(&sock, Backlog::new(0).unwrap()).unwrap();

        let mut queued = Connector::new(&path, "test-client");
        assert!(queued.poll(Some(Duration::ZERO)).unwrap().is_none());
        assert_eq!(queued.state(), ConnectorState::Queued);

        let mut connector = Connector::new(&path, "test-client");
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        assert_eq!(connector.state(), ConnectorState::QueueFull);
    }

    /// A server started on the socket the connector is queued on leaves
    /// the attempt queued until it starts accepting, so the client's
    /// first query sees the record types registered before that.
    #[test]
    fn connects_once_the_server_starts_accepting() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let listener = UnixListener::bind(&path).unwrap();

        let mut connector = Connector::new(&path, "test-client");
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        assert_eq!(connector.state(), ConnectorState::Queued);

        let server =
            Server::new_from_socket(OwnedFd::from(listener), ServerSettings::default()).unwrap();
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        assert_eq!(connector.state(), ConnectorState::Queued);

        server
            .record_registry()
            .register(RecordSpec::new("status").format("%u16:code"))
            .unwrap();
        server.start_accepting();
        let mut connection = connector.poll(Some(PATIENCE)).unwrap().unwrap();
        assert_eq!(connection.server_info().name, "rusty-vessel-server");
        assert_eq!(connector.state(), ConnectorState::Idle);
        connection
            .describe_query("status[code] == 404", QueryOptions::default())
            .unwrap();
    }

    #[test]
    fn makes_a_new_connection_on_each_success() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let mut connector = Connector::new(&path, "test-client");
        let first = connector.poll(Some(PATIENCE)).unwrap().unwrap();
        let second = connector.poll(Some(PATIENCE)).unwrap().unwrap();
        assert_ne!(first.connection_id(), second.connection_id());
    }

    /// The listener closing with the attempt in its queue is retried,
    /// and the retry finds nothing listening. The close shows only once
    /// no process holds a copy of the listener, so it is polled for.
    #[test]
    fn retries_when_the_listener_closes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let listener = UnixListener::bind(&path).unwrap();

        let mut connector = Connector::new(&path, "test-client");
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        assert_eq!(connector.state(), ConnectorState::Queued);

        drop(listener);
        let deadline = Instant::now() + PATIENCE;
        let mut states = vec![connector.state()];
        while connector.state() != ConnectorState::NotListening && Instant::now() < deadline {
            assert!(connector.poll(Some(RETRY_INTERVAL / 10)).unwrap().is_none());
            if states.last() != Some(&connector.state()) {
                states.push(connector.state());
            }
        }
        assert_eq!(
            states,
            [
                ConnectorState::Queued,
                ConnectorState::Closed,
                ConnectorState::NotListening
            ]
        );
    }

    /// Accept one connection on `listener`, write `greeting` and close.
    fn greet_once(listener: UnixListener, greeting: String) {
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(greeting.as_bytes()).unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn retries_when_the_server_closes_after_its_greeting() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let listener = UnixListener::bind(&path).unwrap();

        let mut connector = Connector::new(&path, "test-client");
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        greet_once(
            listener,
            format!("{}\n", Handshake::new("test-server", None)),
        );

        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        assert_eq!(connector.state(), ConnectorState::Closed);
    }

    /// The server reads the client's handshake line and closes with
    /// nothing left unread, so the client reads end-of-file where the
    /// server's reply would be.
    #[test]
    fn retries_when_the_server_closes_without_replying() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let listener = UnixListener::bind(&path).unwrap();

        let mut connector = Connector::new(&path, "test-client");
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(stream, "{}", Handshake::new("test-server", None)).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            line
        });

        let deadline = Instant::now() + PATIENCE;
        while connector.state() == ConnectorState::Queued && Instant::now() < deadline {
            assert!(connector.poll(Some(RETRY_INTERVAL / 10)).unwrap().is_none());
        }
        assert_eq!(connector.state(), ConnectorState::Closed);
        assert_eq!(
            server.join().unwrap(),
            format!("{}\n", Handshake::new("test-client", None))
        );
    }

    #[test]
    fn returns_a_greeting_it_cannot_parse() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let listener = UnixListener::bind(&path).unwrap();

        let mut connector = Connector::new(&path, "test-client");
        assert!(connector.poll(Some(TICK)).unwrap().is_none());
        greet_once(listener, "garbage\n".to_string());

        let Err(error) = connector.poll(Some(TICK)) else {
            panic!("a greeting that does not parse should fail the poll");
        };
        assert!(matches!(error, ClientError::Handshake(_)), "got {error}");
        assert_eq!(connector.state(), ConnectorState::Idle);
    }

    #[test]
    fn returns_a_path_too_long_for_a_socket() {
        let dir = tempdir().unwrap();
        let mut connector = Connector::new(&dir.path().join("x".repeat(200)), "test-client");
        assert!(connector.poll(Some(TICK)).is_err());
        assert_eq!(connector.state(), ConnectorState::Idle);
    }
}
