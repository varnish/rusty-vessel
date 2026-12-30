// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Tripwire mechanism for server-initiated client termination.
//!
//! The server creates a pipe and sends one end to the client. When the server
//! closes its end, the client's end becomes readable, triggering a SIGIO signal.
//! The signal handler reads the disconnect reason from shared memory: if the
//! reason is `Tripwire`, the process aborts immediately. All other reasons are
//! ignored (they are delivered through the normal I/O error path).

use std::os::fd::RawFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

use crate::format::{ConnectionSlot, DISCONNECT_MESSAGE_MAX, DisconnectReason};

/// Maximum number of concurrent tripwire registrations per process.
const MAX_TRIPWIRES: usize = 16;

/// Sentinel value indicating an empty registry slot.
const EMPTY_FD: i32 = -1;

struct RegistryEntry {
    fd: AtomicI32,
    slot: AtomicPtr<ConnectionSlot>,
}

impl RegistryEntry {
    const fn empty() -> Self {
        Self {
            fd: AtomicI32::new(EMPTY_FD),
            slot: AtomicPtr::new(std::ptr::null_mut()),
        }
    }
}

static REGISTRY: [RegistryEntry; MAX_TRIPWIRES] = [const { RegistryEntry::empty() }; MAX_TRIPWIRES];

/// Install the process-wide SIGIO signal handler.
///
/// Must be called before any `register` call. Safe to call multiple times
/// (re-installs the same handler). This is a process-global side-effect.
///
/// Also unblocks SIGIO on the calling thread so the signal can be delivered.
pub fn install_sigio_handler() -> std::io::Result<()> {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

    let action = SigAction::new(
        SigHandler::Handler(sigio_handler),
        SaFlags::empty(),
        SigSet::empty(),
    );

    // Safety: our handler is async-signal-safe (no allocations, no locks,
    // only atomic reads, poll(), and a single write() syscall before abort).
    unsafe {
        sigaction(Signal::SIGIO, &action)
            .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
    }

    // Unblock SIGIO on the calling thread so the signal can be delivered.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGIO);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }

    Ok(())
}

/// Register a tripwire fd in the global registry.
///
/// Returns the registry index for later use with [`unregister`].
/// Returns an error if the registry is full.
pub(crate) fn register(fd: RawFd, slot: NonNull<ConnectionSlot>) -> std::io::Result<usize> {
    for (i, entry) in REGISTRY.iter().enumerate() {
        // Try to claim an empty slot with a CAS on the fd field.
        if entry
            .fd
            .compare_exchange(EMPTY_FD, fd, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            entry.slot.store(slot.as_ptr(), Ordering::Release);
            return Ok(i);
        }
    }

    Err(std::io::Error::other(
        "tripwire registry full (max 16 concurrent connections per process)",
    ))
}

/// Remove a tripwire from the registry.
pub(crate) fn unregister(index: usize) {
    let entry = &REGISTRY[index];
    entry.fd.store(EMPTY_FD, Ordering::Release);
    entry.slot.store(std::ptr::null_mut(), Ordering::Release);
}

// -----------------------------------------------------------------------
// Signal handler
// -----------------------------------------------------------------------

/// SIGIO signal handler. Async-signal-safe: no allocations, no locks.
///
/// Iterates all registered tripwires, polling each fd for readability.
/// If a tripwire is readable and the disconnect reason in shared memory
/// is `Tripwire`, the process is aborted. All other reasons are ignored.
extern "C" fn sigio_handler(_sig: libc::c_int) {
    for entry in &REGISTRY {
        let fd = entry.fd.load(Ordering::Acquire);
        if fd == EMPTY_FD {
            continue;
        }

        // Non-blocking poll: is this fd readable or has the write end closed?
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, 0) };
        if n <= 0 || (pfd.revents & (libc::POLLIN | libc::POLLHUP)) == 0 {
            continue;
        }

        // This tripwire fired. Read the disconnect slot.
        let slot_ptr = entry.slot.load(Ordering::Acquire);
        if slot_ptr.is_null() {
            continue;
        }

        let slot = unsafe { &*slot_ptr };
        let raw_reason = slot.disconnect.reason.load(Ordering::Acquire);

        if raw_reason == DisconnectReason::Tripwire as u8 {
            // Format into a stack buffer and write atomically to stderr.
            let mut buf = [0u8; 512];
            let len = format_abort_message(&mut buf, &slot.disconnect.message);
            unsafe {
                libc::write(libc::STDERR_FILENO, buf.as_ptr().cast(), len);
                libc::abort();
            }
        }
    }
}

/// Format the abort message into a stack buffer. Returns the number of bytes
/// written. All operations are signal-safe (no allocations).
fn format_abort_message(buf: &mut [u8; 512], message: &[u8; DISCONNECT_MESSAGE_MAX]) -> usize {
    let prefix = b"rusty-vessel: tripwire: ";

    // Find null terminator in message.
    let msg_len = message
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(message.len());

    let mut pos = 0;

    // Copy prefix
    let n = prefix.len().min(buf.len() - pos);
    buf[pos..pos + n].copy_from_slice(&prefix[..n]);
    pos += n;

    if msg_len > 0 && pos < buf.len() - 1 {
        let n = msg_len.min(buf.len() - pos - 1); // leave room for newline
        buf[pos..pos + n].copy_from_slice(&message[..n]);
        pos += n;
    }

    if pos < buf.len() {
        buf[pos] = b'\n';
        pos += 1;
    }

    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicU8;

    use rusty_fork::rusty_fork_test;

    #[test]
    fn format_abort_message_with_text() {
        let mut msg = [0u8; DISCONNECT_MESSAGE_MAX];
        let text = b"resource limit exceeded";
        msg[..text.len()].copy_from_slice(text);

        let mut buf = [0u8; 512];
        let len = format_abort_message(&mut buf, &msg);
        let output = std::str::from_utf8(&buf[..len]).unwrap();
        assert_eq!(output, "rusty-vessel: tripwire: resource limit exceeded\n");
    }

    #[test]
    fn format_abort_message_empty() {
        let msg = [0u8; DISCONNECT_MESSAGE_MAX];
        let mut buf = [0u8; 512];
        let len = format_abort_message(&mut buf, &msg);
        let output = std::str::from_utf8(&buf[..len]).unwrap();
        assert_eq!(output, "rusty-vessel: tripwire: \n");
    }

    rusty_fork_test! {
        #[test]
        fn register_unregister_roundtrip() {
            let dummy_fd: RawFd = 9999;
            let slot: ConnectionSlot = unsafe { std::mem::zeroed() };
            let slot_ptr = NonNull::from(&slot);

            let idx = register(dummy_fd, slot_ptr).unwrap();
            assert_eq!(REGISTRY[idx].fd.load(Ordering::Relaxed), dummy_fd);

            unregister(idx);
            assert_eq!(REGISTRY[idx].fd.load(Ordering::Relaxed), EMPTY_FD);
        }

        #[test]
        fn tripwire_abort_on_trip() {
            use std::os::fd::AsRawFd;

            let (reader, writer) = std::io::pipe().unwrap();
            let read_fd = reader.as_raw_fd();

            let mut slot: ConnectionSlot = unsafe { std::mem::zeroed() };
            slot.disconnect.reason = AtomicU8::new(DisconnectReason::Tripwire as u8);
            let msg = b"resource limit exceeded";
            slot.disconnect.message[..msg.len()].copy_from_slice(msg);
            let slot_ptr = NonNull::from(&slot);

            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");

            if pid == 0 {
                drop(writer);

                install_sigio_handler().unwrap();
                let _idx = register(read_fd, slot_ptr).unwrap();

                unsafe {
                    libc::fcntl(read_fd, libc::F_SETOWN, libc::getpid());
                    let flags = libc::fcntl(read_fd, libc::F_GETFL);
                    libc::fcntl(read_fd, libc::F_SETFL, flags | libc::O_ASYNC);
                }

                std::thread::sleep(std::time::Duration::from_secs(2));
                std::process::exit(42);
            }

            drop(reader);
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(writer);

            let mut status: libc::c_int = 0;
            let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
            assert_eq!(rc, pid, "waitpid failed");

            assert!(
                libc::WIFSIGNALED(status),
                "child was not killed by a signal (status=0x{:x})",
                status
            );
            assert_eq!(
                libc::WTERMSIG(status),
                libc::SIGABRT,
                "child was killed by signal {}, expected SIGABRT",
                libc::WTERMSIG(status),
            );
        }

        #[test]
        fn tripwire_ignores_non_tripwire_reason() {
            use std::os::fd::AsRawFd;

            let (reader, writer) = std::io::pipe().unwrap();
            let read_fd = reader.as_raw_fd();

            let mut slot: ConnectionSlot = unsafe { std::mem::zeroed() };
            slot.disconnect.reason = AtomicU8::new(DisconnectReason::Shutdown as u8);
            let slot_ptr = NonNull::from(&slot);

            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");

            if pid == 0 {
                drop(writer);

                install_sigio_handler().unwrap();
                let _idx = register(read_fd, slot_ptr).unwrap();

                unsafe {
                    libc::fcntl(read_fd, libc::F_SETOWN, libc::getpid());
                    let flags = libc::fcntl(read_fd, libc::F_GETFL);
                    libc::fcntl(read_fd, libc::F_SETFL, flags | libc::O_ASYNC);
                }

                std::thread::sleep(std::time::Duration::from_secs(1));
                std::process::exit(0);
            }

            drop(reader);
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(writer);

            let mut status: libc::c_int = 0;
            let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
            assert_eq!(rc, pid, "waitpid failed");

            assert!(
                libc::WIFEXITED(status),
                "child did not exit normally (status=0x{:x})",
                status
            );
            assert_eq!(
                libc::WEXITSTATUS(status),
                0,
                "child exited with code {}, expected 0",
                libc::WEXITSTATUS(status),
            );
        }
    }
}
