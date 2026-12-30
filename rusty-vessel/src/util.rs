// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::ffi::c_void;
use std::os::fd::{AsFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::NonNull;

use nix::errno::Errno;
use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};
use nix::sys::socket::{AddressFamily, MsgFlags, SockFlag, SockType, socket};

/// A unix stream socket with close-on-exec set.
///
/// Where the platform has `SOCK_CLOEXEC` the flag is set atomically at
/// creation. Elsewhere it is set with `fcntl` right after, which leaves
/// a window in which a child spawned by another thread inherits the fd
/// until its exec closes it. The platform list mirrors nix's gate on
/// `SockFlag::SOCK_CLOEXEC`, trimmed to what this crate builds for.
pub(crate) fn unix_stream_socket() -> Result<OwnedFd, Errno> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        let fd = socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::empty(),
            None,
        )?;
        fcntl(&fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        Ok(fd)
    }
}

/// Flags for a `recvmsg` that may carry fds. Where the platform has
/// `MSG_CMSG_CLOEXEC`, received fds are close-on-exec from the moment
/// they exist; elsewhere [`adopt_received_fd`] sets the flag afterwards.
/// The platform list mirrors nix's gate on `MsgFlags::MSG_CMSG_CLOEXEC`,
/// trimmed to what this crate builds for.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) const CLOEXEC_RECV_FLAGS: MsgFlags = MsgFlags::MSG_CMSG_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
pub(crate) const CLOEXEC_RECV_FLAGS: MsgFlags = MsgFlags::empty();

/// Take ownership of an fd delivered as `SCM_RIGHTS` by a `recvmsg` with
/// [`CLOEXEC_RECV_FLAGS`], setting close-on-exec where those flags could
/// not.
///
/// # Safety
///
/// `fd` must be one the kernel just delivered and nothing else owns.
pub(crate) unsafe fn adopt_received_fd(fd: RawFd) -> OwnedFd {
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        // F_SETFD fails only for a bad fd or a bad flag, and the kernel
        // handed us this fd a moment ago.
        fcntl(&fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
            .expect("FD_CLOEXEC on a just-received fd");
    }
    fd
}

/// Current reading of the monotonic clock in nanoseconds.
pub(crate) fn monotonic_nanos() -> u64 {
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `CLOCK_MONOTONIC` is always available on these targets, so
    // the call writes a valid `timespec` and cannot fail here.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) };
    let ts = unsafe { ts.assume_init() };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub enum OwnedSharedMapMode {
    Read,
    ReadWrite,
}

#[derive(Debug)]
pub struct OwnedSharedMap {
    pub addr: NonNull<c_void>,
    pub length: usize,
}

impl OwnedSharedMap {
    pub fn new(
        fd: impl AsFd,
        offset: usize,
        size: usize,
        mode: OwnedSharedMapMode,
    ) -> Result<Self, Errno> {
        let flags = match mode {
            OwnedSharedMapMode::Read => ProtFlags::PROT_READ,
            OwnedSharedMapMode::ReadWrite => ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
        };
        Ok(Self {
            addr: unsafe {
                mmap(
                    None,
                    size.try_into().unwrap(),
                    flags,
                    MapFlags::MAP_SHARED,
                    fd,
                    offset.try_into().unwrap(),
                )?
            },
            length: size,
        })
    }
}

impl Drop for OwnedSharedMap {
    fn drop(&mut self) {
        unsafe { munmap(self.addr, self.length).unwrap() };
    }
}

unsafe impl Send for OwnedSharedMap {}
unsafe impl Sync for OwnedSharedMap {}

// ---------------------------------------------------------------------------
// SIGPIPE suppression for socket writes
//
// A write to a stream socket whose peer has closed raises SIGPIPE in the
// writing thread; its default disposition terminates the process. A Rust
// binary ignores SIGPIPE at startup and Rust code assumes it; a C host
// linking the library does not, and the disposition is the host's.
//
// Threads the library starts block SIGPIPE, so a write from Rust code on
// them, the library's own or a dependency's, returns EPIPE as it would in
// a Rust binary; see `server::spawn_server_thread`. Client calls run on
// the host's threads, so every send the library makes itself carries
// `MSG_NOSIGNAL`, and returns EPIPE there too.
// ---------------------------------------------------------------------------

/// `MsgFlags` to pass to every `sendmsg` so a broken-pipe write returns
/// `EPIPE` rather than raising `SIGPIPE`. Linux, FreeBSD and macOS all
/// honour `MSG_NOSIGNAL`; nix's `MsgFlags` just does not expose it on
/// Apple targets, so it is built from the libc constant there.
#[cfg(not(target_os = "macos"))]
pub(crate) const NOSIGNAL_SEND_FLAGS: MsgFlags = MsgFlags::MSG_NOSIGNAL;
#[cfg(target_os = "macos")]
pub(crate) const NOSIGNAL_SEND_FLAGS: MsgFlags = MsgFlags::from_bits_retain(libc::MSG_NOSIGNAL);

#[cfg(test)]
mod tests {
    use super::*;
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    #[test]
    fn unix_stream_socket_is_close_on_exec() {
        let fd = unix_stream_socket().unwrap();
        let flags = FdFlag::from_bits_retain(fcntl(&fd, FcntlArg::F_GETFD).unwrap());
        assert!(flags.contains(FdFlag::FD_CLOEXEC));
    }

    /// An fd passed over a socket and taken in through the receive
    /// helpers is close-on-exec, whichever way the platform gets there.
    #[test]
    fn received_fd_is_close_on_exec() {
        use std::io::{IoSlice, IoSliceMut};
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        use nix::sys::socket::{
            ControlMessage, ControlMessageOwned, RecvMsg, cmsg_space, recvmsg, sendmsg,
        };

        let (tx, rx) = UnixStream::pair().unwrap();
        let payload: OwnedFd = tempfile::tempfile().unwrap().into();

        let fds = [payload.as_raw_fd()];
        let iov = [IoSlice::new(b"x")];
        sendmsg::<()>(
            tx.as_raw_fd(),
            &iov,
            &[ControlMessage::ScmRights(&fds)],
            MsgFlags::empty(),
            None,
        )
        .unwrap();

        let mut buf = [0u8; 1];
        let mut iov = [IoSliceMut::new(&mut buf)];
        let mut cmsg = vec![0u8; cmsg_space::<[RawFd; 1]>()];
        let msg: RecvMsg<()> = recvmsg(
            rx.as_raw_fd(),
            &mut iov,
            Some(&mut cmsg),
            CLOEXEC_RECV_FLAGS,
        )
        .unwrap();
        let received: Vec<OwnedFd> = msg
            .cmsgs()
            .unwrap()
            .flat_map(|cmsg| match cmsg {
                ControlMessageOwned::ScmRights(fds) => fds,
                _ => vec![],
            })
            .map(|fd| unsafe { adopt_received_fd(fd) })
            .collect();
        assert_eq!(received.len(), 1);
        let flags = FdFlag::from_bits_retain(fcntl(&received[0], FcntlArg::F_GETFD).unwrap());
        assert!(flags.contains(FdFlag::FD_CLOEXEC));
    }
}
