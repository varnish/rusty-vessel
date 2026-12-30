// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use nix::sys::socket::{ControlMessage, MsgFlags, recvmsg, sendmsg};
use nix::sys::socket::{Shutdown, shutdown};

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;
use tokio_util::bytes::Bytes;
use tokio_util::codec::{Framed, LengthDelimitedCodec};

use futures::{SinkExt, StreamExt};
use serde;

use crate::protocol::{BINCODE_CONFIG, CLIENT_MESSAGE_CONFIG, MAX_FDS_PER_MESSAGE};
use crate::server::ConnectionError;
use crate::transfer_fd;

const MAX_MESSAGE_SIZE: usize = 4 * 1024;

pin_project_lite::pin_project! {
    /// Low-level async stream with file descriptor passing support.
    ///
    /// This provides AsyncRead/AsyncWrite over Unix domain sockets with automatic
    /// file descriptor passing via SCM_RIGHTS control messages.
    ///
    /// # Low-Level FD Handling
    ///
    /// - **Incoming queue**: File descriptors received during reads are queued internally
    /// - **Outgoing queue**: File descriptors are queued and sent with the next write
    ///
    /// # Behavior
    ///
    /// - Integrates with tokio's async reactor via `AsyncFd`
    /// - Uses `recvmsg`/`sendmsg` syscalls for FD passing
    /// - File descriptors are cloned when queued for sending
    /// - Reading fails if too many FDs are received (ancillary data truncation)
    ///
    /// This is typically wrapped in `AsyncMessageStream` for message-oriented communication.
    pub struct AsyncFdStream {
        #[pin]
        fd: AsyncFd<OwnedFd>,
        fd_outgoing: VecDeque<OwnedFd>,
    }
}

impl AsyncFdStream {
    /// Create a new AsyncFdStream from a UnixStream
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        // Convert tokio UnixStream to std UnixStream, then to OwnedFd
        let owned_fd: OwnedFd = stream.into_std()?.into();

        Ok(Self {
            fd: AsyncFd::new(owned_fd)?,
            fd_outgoing: VecDeque::new(),
        })
    }

    /// Push a file descriptor to the outgoing queue (for tests)
    ///
    /// The file descriptor is cloned and queued for sending with the next write operation.
    /// Returns `ErrorKind::InvalidInput` if adding this FD would exceed `MAX_FDS_PER_MESSAGE`.
    #[cfg(test)]
    pub fn push_outgoing(&mut self, fd: impl std::os::unix::io::AsFd) -> io::Result<()> {
        if self.fd_outgoing.len() >= MAX_FDS_PER_MESSAGE {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.fd_outgoing.push_back(fd.as_fd().try_clone_to_owned()?);
        Ok(())
    }

    /// Push multiple file descriptors to the outgoing queue (internal use)
    ///
    /// The file descriptors are queued for sending with the next write operation.
    /// Returns `ErrorKind::InvalidInput` if adding these FDs would exceed `MAX_FDS_PER_MESSAGE`.
    fn push_multiple_outgoing(&mut self, fds: Vec<OwnedFd>) -> io::Result<()> {
        if self.fd_outgoing.len() + fds.len() > MAX_FDS_PER_MESSAGE {
            return Err(io::ErrorKind::InvalidInput.into());
        }

        self.fd_outgoing.extend(fds);
        Ok(())
    }

    /// Get the number of file descriptors in the outgoing queue (for tests)
    #[cfg(test)]
    pub fn outgoing_len(&self) -> usize {
        self.fd_outgoing.len()
    }

    /// Check if the outgoing file descriptors queue is empty (for tests)
    #[cfg(test)]
    pub fn outgoing_is_empty(&self) -> bool {
        self.fd_outgoing.is_empty()
    }
}

/// AsyncRead implementation for the server's side of a connection.
///
/// Nothing in the protocol passes a file descriptor from a client to
/// the server, so no control buffer is offered to `recvmsg` and the
/// kernel never installs one for us. A control message arriving anyway
/// shows up as `MSG_CTRUNC` and is rejected with
/// `ErrorKind::InvalidData`. That covers Linux and FreeBSD; XNU installs
/// passed fds whether or not the receiver asked, so on macOS a peer
/// sending rights here leaks them in this process.
impl AsyncRead for AsyncFdStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            // Project to get pinned access to fd and mutable access to other fields
            let this = self.as_mut().project();
            let raw_fd = this.fd.get_ref().as_raw_fd();

            let mut guard = ready!(this.fd.poll_read_ready(cx))?;

            let bytes_read = {
                let mut iov = [IoSliceMut::new(buf.initialize_unfilled())];

                match recvmsg::<()>(raw_fd, &mut iov, None, MsgFlags::empty()) {
                    Ok(msg) => {
                        // A control message we offered no room for: a
                        // client has passed something the protocol never
                        // asks it to.
                        if msg.flags.contains(MsgFlags::MSG_CTRUNC) {
                            return Poll::Ready(Err(io::ErrorKind::InvalidData.into()));
                        }
                        msg.bytes
                    }
                    Err(nix::errno::Errno::EAGAIN) => {
                        // Clear readiness and retry
                        guard.clear_ready();
                        continue;
                    }
                    Err(e) => return Poll::Ready(Err(e.into())),
                }
            };

            buf.advance(bytes_read);
            return Poll::Ready(Ok(()));
        }
    }
}

/// AsyncWrite implementation that sends both data and file descriptors.
///
/// File descriptors in the outgoing queue will be sent as ancillary data
/// with the next write operation, then the outgoing queue is cleared. If the queue
/// is empty, data is sent normally without ancillary data. Writes are performed
/// using `sendmsg()` which supports vectored I/O natively.
impl AsyncWrite for AsyncFdStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        loop {
            // Project to get pinned access to fd and mutable access to fd_outgoing
            let this = self.as_mut().project();
            let mut guard = ready!(this.fd.poll_write_ready(cx))?;
            let fd = this.fd.get_ref().as_raw_fd();

            // Check if we have FDs to send
            if !this.fd_outgoing.is_empty() {
                // Collect raw FDs for sendmsg
                let raw_fds: Vec<RawFd> =
                    this.fd_outgoing.iter().map(|fd| fd.as_raw_fd()).collect();

                let cmsg = [ControlMessage::ScmRights(&raw_fds)];

                match sendmsg::<()>(fd, bufs, &cmsg, crate::util::NOSIGNAL_SEND_FLAGS, None) {
                    Ok(n) => {
                        // Successfully sent, clear the outgoing queue
                        this.fd_outgoing.clear();
                        return Poll::Ready(Ok(n));
                    }
                    Err(nix::errno::Errno::EAGAIN) => {
                        // Clear readiness and retry
                        guard.clear_ready();
                        continue;
                    }
                    Err(e) => return Poll::Ready(Err(e.into())),
                }
            } else {
                // No FDs to send, just send data
                match sendmsg::<()>(fd, bufs, &[], crate::util::NOSIGNAL_SEND_FLAGS, None) {
                    Ok(n) => return Poll::Ready(Ok(n)),
                    Err(nix::errno::Errno::EAGAIN) => {
                        // Clear readiness and retry
                        guard.clear_ready();
                        continue;
                    }
                    Err(e) => return Poll::Ready(Err(e.into())),
                }
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // We write directly via sendmsg(), so there's no buffering to flush
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Shutdown the socket for writing
        match shutdown(self.fd.get_ref().as_raw_fd(), Shutdown::Write) {
            Ok(()) => Poll::Ready(Ok(())),
            Err(e) => Poll::Ready(Err(e.into())),
        }
    }
}

/// High-level message stream with automatic framing and file descriptor passing.
///
/// This wraps `Framed<AsyncFdStream, LengthDelimitedCodec>` to provide message-oriented
/// communication with length-delimited framing. The Framed wrapper is created once and
/// reused for all messages, avoiding repeated allocation.
///
/// # Usage
///
/// - `send_message<T>()`: Serialize and send a message with automatic FD passing
/// - `recv_message<T>()`: Receive and deserialize a message with automatic FD extraction
///
/// # Wire Protocol
///
/// - Length-delimited (4-byte big-endian prefix)
/// - Bincode serialization
/// - File descriptors sent as SCM_RIGHTS ancillary data
pub struct AsyncMessageStream {
    framed: Framed<AsyncFdStream, LengthDelimitedCodec>,
}

impl AsyncMessageStream {
    /// Create a new AsyncMessageStream from an existing AsyncFdStream
    pub fn from_fd_stream(fd_stream: AsyncFdStream) -> Self {
        let framed = Framed::new(
            fd_stream,
            LengthDelimitedCodec::builder()
                .max_frame_length(MAX_MESSAGE_SIZE)
                .new_codec(),
        );
        Self { framed }
    }

    /// Send a message with automatic serialization and FD passing
    pub async fn send_message<T>(&mut self, message: &T) -> Result<(), ConnectionError>
    where
        T: serde::Serialize,
    {
        // Serialize message with file descriptors
        let (bytes, fds) = transfer_fd::serialize_with_fds(message, |value| {
            bincode::serde::encode_to_vec(value, BINCODE_CONFIG)
                .map_err(crate::protocol::ProtocolError::from)
        })?;

        if bytes.len() > MAX_MESSAGE_SIZE {
            return Err(ConnectionError::Protocol(
                crate::protocol::ProtocolError::MessageTooLarge,
            ));
        }

        // Queue file descriptors for sending
        if !fds.is_empty() {
            self.framed.get_mut().push_multiple_outgoing(fds)?;
        }

        // Send the message
        self.framed.send(Bytes::from(bytes)).await?;

        Ok(())
    }

    /// Receive and deserialize a message with automatic FD extraction
    ///
    /// Returns:
    /// - `Some(Ok(T))` - Successfully received and deserialized a message
    /// - `Some(Err(e))` - Error occurred during receive or deserialization
    /// - `None` - Clean EOF (stream closed gracefully)
    pub async fn recv_message<T>(&mut self) -> Option<Result<T, ConnectionError>>
    where
        T: for<'de> serde::Deserialize<'de>,
    {
        // Receive the frame
        let frame = match self.framed.next().await {
            Some(Ok(frame)) => frame,
            Some(Err(e)) => return Some(Err(e.into())),
            None => return None, // Clean EOF
        };

        // Deserialize with file descriptors
        let message: T =
            // No fds are ever received on this side; a type that wants
            // one fails to deserialize.
            match transfer_fd::deserialize_with_fds(&mut VecDeque::new(), || {
                bincode::serde::decode_from_slice(&frame, CLIENT_MESSAGE_CONFIG)
                    .map(|(value, _size)| value)
                    .map_err(crate::protocol::ProtocolError::from)
            }) {
                Ok(msg) => msg,
                Err(e) => return Some(Err(e.into())),
            };

        Some(Ok(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg(target_os = "linux")]
    async fn write_all_with_fds(
        stream: &UnixStream,
        message: &[u8],
        send_fds: &[impl AsRawFd],
    ) -> io::Result<()> {
        let send_fds: Vec<RawFd> = send_fds.iter().map(|fd| fd.as_raw_fd()).collect();
        let mut cmsg = &[ControlMessage::ScmRights(&send_fds)][..];

        let mut iov = &mut [IoSlice::new(message)][..];

        let fd = stream.as_raw_fd();

        while !iov.is_empty() {
            stream.writable().await?;

            match sendmsg::<()>(fd, iov, cmsg, MsgFlags::empty(), None) {
                Ok(n) => {
                    IoSlice::advance_slices(&mut iov, n);
                    cmsg = &[]; // Only the first message has the ancillary data
                }
                Err(nix::errno::Errno::EAGAIN) => {
                    // Socket not ready, loop back to wait for writability
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }

        Ok(())
    }

    /// Receive one message on the peer's raw socket, adopting any fds
    /// it carried, the way a client does.
    async fn read_with_fds(stream: &UnixStream, buf: &mut [u8]) -> io::Result<Vec<OwnedFd>> {
        use nix::sys::socket::{ControlMessageOwned, RecvMsg, cmsg_space};

        let mut cmsg = vec![0u8; cmsg_space::<[RawFd; MAX_FDS_PER_MESSAGE]>()];
        let want = buf.len();
        loop {
            stream.readable().await?;
            let mut iov = [IoSliceMut::new(buf)];
            let msg: RecvMsg<()> = match recvmsg(
                stream.as_raw_fd(),
                &mut iov,
                Some(&mut cmsg),
                crate::util::CLOEXEC_RECV_FLAGS,
            ) {
                Ok(msg) => msg,
                Err(nix::errno::Errno::EAGAIN) => continue,
                Err(e) => return Err(e.into()),
            };
            assert_eq!(msg.bytes, want);
            return Ok(msg
                .cmsgs()?
                .flat_map(|cmsg| match cmsg {
                    ControlMessageOwned::ScmRights(fds) => fds,
                    _ => vec![],
                })
                .map(|fd| unsafe { crate::util::adopt_received_fd(fd) })
                .collect());
        }
    }

    /// The server offers no control buffer, so a client passing an fd
    /// is reported as truncation and rejected. Linux only: FreeBSD
    /// discards the fds silently and XNU installs them regardless.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn passed_fds_are_a_protocol_violation() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let mut stream = AsyncFdStream::new(client).unwrap();

        let file = tempfile::tempfile().unwrap();
        write_all_with_fds(&server, b"rights", &[file.as_raw_fd()])
            .await
            .unwrap();

        let mut buf = [0u8; 6];
        let err = stream.read_exact(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn test_send_file_descriptors() {
        use io::Read;
        use std::io::{Seek, Write};

        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let mut client_stream = AsyncFdStream::new(client).unwrap();

        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"test content").unwrap();
        file.seek(io::SeekFrom::Start(0)).unwrap();

        client_stream.push_outgoing(&file).unwrap();
        assert_eq!(client_stream.outgoing_len(), 1);

        // The fd goes out with this write and the queue empties.
        client_stream.write_all(b"hello").await.unwrap();
        assert!(client_stream.outgoing_is_empty());

        let mut buf = [0u8; 5];
        let received = read_with_fds(&server, &mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        assert_eq!(received.len(), 1);

        let mut received_file = std::fs::File::from(received.into_iter().next().unwrap());
        let mut content = String::new();
        received_file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "test content");
    }

    #[tokio::test]
    async fn test_send_multiple_file_descriptors() {
        use io::Read;
        use std::io::{Seek, Write};

        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let mut client_stream = AsyncFdStream::new(client).unwrap();

        let mut files: Vec<std::fs::File> = (0..3).map(|_| tempfile::tempfile().unwrap()).collect();
        for (file, content) in files.iter_mut().zip(["file1", "file2", "file3"]) {
            file.write_all(content.as_bytes()).unwrap();
            client_stream.push_outgoing(file).unwrap();
        }
        assert_eq!(client_stream.outgoing_len(), 3);

        client_stream.write_all(b"data").await.unwrap();
        assert!(client_stream.outgoing_is_empty());

        let mut buf = [0u8; 4];
        let received = read_with_fds(&server, &mut buf).await.unwrap();
        assert_eq!(&buf, b"data");
        assert_eq!(received.len(), 3);

        for (fd, expected) in received.into_iter().zip(["file1", "file2", "file3"]) {
            let mut file = std::fs::File::from(fd);
            file.seek(io::SeekFrom::Start(0)).unwrap();
            let mut content = String::new();
            file.read_to_string(&mut content).unwrap();
            assert_eq!(content, expected);
        }
    }

    #[tokio::test]
    async fn test_basic_read_write() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let mut stream = AsyncFdStream::new(client).unwrap();

        // Write some data from the server side
        let mut server = server;
        server.write_all(b"hello").await.unwrap();

        // Read it from the wrapped stream
        let mut buf = [0u8; 5];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[tokio::test]
    async fn test_write_operations() {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let mut stream = AsyncFdStream::new(client).unwrap();

        // Write some data through the wrapper
        stream.write_all(b"test").await.unwrap();
        stream.flush().await.unwrap();

        // Read it from the server side
        let mut server = server;
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"test");
    }

    #[tokio::test]
    async fn test_outgoing_queue_limit() {
        let (client, _server) = tokio::net::UnixStream::pair().unwrap();
        let mut stream = AsyncFdStream::new(client).unwrap();

        // Create temp files
        let files: Vec<_> = (0..MAX_FDS_PER_MESSAGE + 1)
            .map(|_| tempfile::tempfile().unwrap())
            .collect();

        // Should be able to add up to MAX_FDS_PER_MESSAGE
        for file in files.iter().take(MAX_FDS_PER_MESSAGE) {
            stream.push_outgoing(file).unwrap();
        }

        assert_eq!(stream.outgoing_len(), MAX_FDS_PER_MESSAGE);

        // Adding one more should fail
        let result = stream.push_outgoing(&files[MAX_FDS_PER_MESSAGE]);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(stream.outgoing_len(), MAX_FDS_PER_MESSAGE);
    }

    #[tokio::test]
    async fn test_push_multiple_outgoing() {
        let (client, _server) = tokio::net::UnixStream::pair().unwrap();
        let mut stream = AsyncFdStream::new(client).unwrap();

        // Create temp files
        let files: Vec<OwnedFd> = (0..3)
            .map(|_| tempfile::tempfile().unwrap().into())
            .collect();

        // Push multiple FDs at once
        stream.push_multiple_outgoing(files).unwrap();
        assert_eq!(stream.outgoing_len(), 3);
    }

    #[tokio::test]
    async fn test_push_multiple_outgoing_exceeds_limit() {
        let (client, _server) = tokio::net::UnixStream::pair().unwrap();
        let mut stream = AsyncFdStream::new(client).unwrap();

        // Create more FDs than the limit
        let files: Vec<OwnedFd> = (0..MAX_FDS_PER_MESSAGE + 1)
            .map(|_| tempfile::tempfile().unwrap().into())
            .collect();

        // Should fail with InvalidInput
        let result = stream.push_multiple_outgoing(files);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(stream.outgoing_len(), 0);
    }

    #[tokio::test]
    async fn test_push_multiple_outgoing_partial_exceeds_limit() {
        let (client, _server) = tokio::net::UnixStream::pair().unwrap();
        let mut stream = AsyncFdStream::new(client).unwrap();

        // Add 3 FDs first
        let file1 = tempfile::tempfile().unwrap();
        let file2 = tempfile::tempfile().unwrap();
        let file3 = tempfile::tempfile().unwrap();
        stream.push_outgoing(&file1).unwrap();
        stream.push_outgoing(&file2).unwrap();
        stream.push_outgoing(&file3).unwrap();
        assert_eq!(stream.outgoing_len(), 3);

        // Try to add 3 more (would exceed limit of 5)
        let more_files: Vec<OwnedFd> = (0..3)
            .map(|_| tempfile::tempfile().unwrap().into())
            .collect();

        let result = stream.push_multiple_outgoing(more_files);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // Original 3 should still be there
        assert_eq!(stream.outgoing_len(), 3);
    }
}
