// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! Synchronous I/O primitives for Unix domain sockets with file descriptor passing

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use nix::errno::Errno;
use nix::sys::socket::{
    ControlMessage, ControlMessageOwned, MsgFlags, RecvMsg, cmsg_space, recvmsg, send, sendmsg,
};

use serde;

use crate::client::error::Result;
use crate::protocol::*;
use crate::transfer_fd;

/// Maximum control message buffer size for receiving FDs
const CMSG_BUFFER_SIZE: usize = cmsg_space::<[RawFd; MAX_FDS_PER_MESSAGE]>();

/// Size of the big-endian length prefix in front of each message
const LENGTH_PREFIX_SIZE: usize = size_of::<u32>();

/// Synchronous message stream with file descriptor passing support
pub struct MessageStream {
    socket: FdStream,
    send_buffer: Vec<u8>,
    max_message_size: usize,
}

impl MessageStream {
    /// Create a new MessageStream from a UnixStream, limiting messages to
    /// the control-channel cap.
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        Self::with_max_message_size(stream, MAX_MESSAGE_SIZE)
    }

    /// Create a new MessageStream that rejects messages longer than
    /// `max_message_size`.
    pub fn with_max_message_size(stream: UnixStream, max_message_size: usize) -> io::Result<Self> {
        Ok(Self {
            socket: FdStream::new(stream),
            send_buffer: Vec::new(),
            max_message_size,
        })
    }

    /// Get a reference to the underlying UnixStream
    pub fn get_ref(&self) -> &UnixStream {
        &self.socket.stream
    }

    /// Send a length-delimited message BINCODE encoded message
    pub fn send_message<T>(&mut self, message: &T) -> Result<()>
    where
        T: serde::Serialize,
    {
        // Serialize message with file descriptors into the send buffer,
        // after room for the length prefix
        let frame = &mut self.send_buffer;
        frame.clear();
        frame.resize(LENGTH_PREFIX_SIZE, 0);
        let (len, fds) = transfer_fd::serialize_with_fds(message, |value| {
            bincode::serde::encode_into_std_write(value, frame, BINCODE_CONFIG)
                .map_err(ProtocolError::from)
        })?;

        if len > self.max_message_size {
            return Err(ProtocolError::MessageTooLarge.into());
        }

        // Queue file descriptors for sending
        if !fds.is_empty() {
            self.socket.push_multiple_outgoing(fds)?;
        }

        // Fill in the length prefix
        frame[..LENGTH_PREFIX_SIZE].copy_from_slice(&(len as u32).to_be_bytes());

        // Send prefix and message data in one write
        self.socket.write_all(frame)?;
        self.socket.flush()?;

        Ok(())
    }

    /// Receive and deserialize a length-delimited BINCODE encoded message
    pub fn recv_message<T>(&mut self) -> Result<T>
    where
        T: for<'de> serde::Deserialize<'de>,
    {
        // Read length prefix
        let mut len_bytes = [0u8; LENGTH_PREFIX_SIZE];
        self.socket.read_exact(&mut len_bytes)?;
        let len = u32::from_be_bytes(len_bytes) as usize;

        if len > self.max_message_size {
            return Err(ProtocolError::MessageTooLarge.into());
        }

        // Read message data
        let mut data = vec![0u8; len];
        self.socket.read_exact(&mut data)?;

        // Deserialize with file descriptors
        let message: T = transfer_fd::deserialize_with_fds(&mut self.socket.incoming_fds, || {
            bincode::serde::decode_from_slice(&data, BINCODE_CONFIG)
                .map(|(value, _size)| value)
                .map_err(ProtocolError::from)
        })?;

        Ok(message)
    }
}

/// Send all of `buf` on `stream`, a blocking socket, with
/// [`NOSIGNAL_SEND_FLAGS`](crate::util::NOSIGNAL_SEND_FLAGS).
pub(crate) fn send_all(stream: &UnixStream, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match send(stream.as_raw_fd(), buf, crate::util::NOSIGNAL_SEND_FLAGS) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Unix stream socket that passes file descriptors along with its data
struct FdStream {
    stream: UnixStream,
    incoming_fds: VecDeque<OwnedFd>,
    outgoing_fds: Vec<OwnedFd>,
    cmsg_buffer: [u8; CMSG_BUFFER_SIZE],
}

impl FdStream {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            incoming_fds: VecDeque::new(),
            outgoing_fds: Vec::new(),
            cmsg_buffer: [0; _],
        }
    }

    /// Queue multiple file descriptors to be sent with the next write
    fn push_multiple_outgoing(&mut self, fds: Vec<OwnedFd>) -> io::Result<()> {
        if self.outgoing_fds.len() + fds.len() > MAX_FDS_PER_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many file descriptors queued",
            ));
        }
        self.outgoing_fds.extend(fds);
        Ok(())
    }

    /// Send data on the socket, including any queued file descriptors
    fn send_with_fds(&mut self, buf: &[u8]) -> io::Result<usize> {
        let fd = self.stream.as_raw_fd();
        let iov = [io::IoSlice::new(buf)];

        let result = if self.outgoing_fds.is_empty() {
            // No FDs to send, use regular sendmsg
            sendmsg::<()>(fd, &iov, &[], crate::util::NOSIGNAL_SEND_FLAGS, None)
        } else {
            // Send with file descriptors
            let fds: Vec<RawFd> = self.outgoing_fds.iter().map(|f| f.as_raw_fd()).collect();
            let cmsg = ControlMessage::ScmRights(&fds);
            sendmsg::<()>(fd, &iov, &[cmsg], crate::util::NOSIGNAL_SEND_FLAGS, None)
        };

        // Clear outgoing FDs after send attempt
        self.outgoing_fds.clear();

        result.map_err(io::Error::from)
    }

    /// Receive data from the socket, extracting any file descriptors
    fn recv_with_fds(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let fd = self.stream.as_raw_fd();
        let mut iov = [io::IoSliceMut::new(buf)];

        let msg: RecvMsg<()> = recvmsg(
            fd,
            &mut iov,
            Some(&mut self.cmsg_buffer),
            crate::util::CLOEXEC_RECV_FLAGS,
        )
        .map_err(io::Error::from)?;

        // Extract any received file descriptors
        if let Ok(cmsgs) = msg.cmsgs() {
            for cmsg in cmsgs {
                if let ControlMessageOwned::ScmRights(fds) = cmsg {
                    for fd in fds {
                        // SAFETY: the kernel just delivered this fd and nothing else owns it.
                        self.incoming_fds
                            .push_back(unsafe { crate::util::adopt_received_fd(fd) });
                    }
                }
            }
        }

        assert!(
            !msg.flags.contains(MsgFlags::MSG_CTRUNC),
            "control message truncated"
        );

        Ok(msg.bytes)
    }
}

impl Read for FdStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.recv_with_fds(buf)
    }
}

impl Write for FdStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.send_with_fds(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::error::ClientError;
    use crate::transfer_fd::TransferFd;
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, recv, socketpair};
    use serde::{Deserialize, Serialize};
    use std::io::{Read, Seek, Write};
    use std::os::unix::net::UnixStream as StdUnixStream;

    fn create_test_fd() -> OwnedFd {
        tempfile::tempfile().unwrap().into()
    }

    #[test]
    fn test_basic_read_write() {
        let (client, server) = StdUnixStream::pair().unwrap();
        let mut client_stream = FdStream::new(client);
        let mut server = server;

        // Write from client
        client_stream.write_all(b"hello").unwrap();
        client_stream.flush().unwrap();

        // Read from server
        let mut buf = [0u8; 5];
        server.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[test]
    fn test_send_single_fd() {
        let (client, server) = StdUnixStream::pair().unwrap();
        let mut client_stream = FdStream::new(client);

        // Create a test file descriptor
        let test_fd = create_test_fd();

        // Queue the FD
        client_stream.push_multiple_outgoing(vec![test_fd]).unwrap();

        // Send some data (this will send the FD too)
        client_stream.write_all(b"data").unwrap();
        client_stream.flush().unwrap();

        // Receive on server side
        let mut server_stream = FdStream::new(server);
        let mut buf = [0u8; 4];
        server_stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"data");

        // Verify the FD was received
        assert_eq!(server_stream.incoming_fds.len(), 1);
    }

    #[test]
    fn test_send_receive_message_without_fds() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct TestMessage {
            value: u32,
            text: String,
        }

        let (client, server) = StdUnixStream::pair().unwrap();
        let mut client_stream = MessageStream::new(client).unwrap();
        let mut server_stream = MessageStream::new(server).unwrap();

        let msg = TestMessage {
            value: 42,
            text: "hello".to_string(),
        };

        // Send from client
        client_stream.send_message(&msg).unwrap();

        // Receive on server
        let received: TestMessage = server_stream.recv_message().unwrap();
        assert_eq!(received, msg);
    }

    #[test]
    fn test_message_goes_out_in_one_send() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct TestMessage {
            value: u32,
            text: String,
        }

        // Each send on a datagram socket arrives as one datagram.
        let (client, server) = socketpair(
            AddressFamily::Unix,
            SockType::Datagram,
            None,
            SockFlag::empty(),
        )
        .unwrap();
        let mut client_stream = MessageStream::new(StdUnixStream::from(client)).unwrap();

        // The second message is shorter than the first, so it is built in
        // a send buffer that held a longer frame.
        for text in ["hello world", "hi"] {
            let msg = TestMessage {
                value: 42,
                text: text.to_string(),
            };
            client_stream.send_message(&msg).unwrap();

            let mut buf = [0u8; 64];
            let n = recv(server.as_raw_fd(), &mut buf, MsgFlags::empty()).unwrap();
            let (prefix, body) = buf[..n].split_at(LENGTH_PREFIX_SIZE);
            assert_eq!(
                u32::from_be_bytes(prefix.try_into().unwrap()) as usize,
                body.len()
            );
            let (received, _): (TestMessage, _) =
                bincode::serde::decode_from_slice(body, BINCODE_CONFIG).unwrap();
            assert_eq!(received, msg);
        }
    }

    #[test]
    fn test_send_receive_message_with_fds() {
        #[derive(Serialize, Deserialize, Debug)]
        struct TestMessage {
            value: u32,
            fd: TransferFd<OwnedFd>,
        }

        let (client, server) = StdUnixStream::pair().unwrap();
        let mut client_stream = MessageStream::new(client).unwrap();
        let mut server_stream = MessageStream::new(server).unwrap();

        let test_fd = create_test_fd();
        let msg = TestMessage {
            value: 99,
            fd: TransferFd::new(test_fd),
        };

        // Send from client
        client_stream.send_message(&msg).unwrap();

        // Receive on server
        let received: TestMessage = server_stream.recv_message().unwrap();
        assert_eq!(received.value, 99);

        // Verify the FD is valid
        use std::os::fd::{AsFd, AsRawFd};
        assert!(received.fd.as_fd().as_raw_fd() >= 0);
    }

    #[test]
    fn test_send_receive_multiple_fds_in_message() {
        #[derive(Serialize, Deserialize, Debug)]
        struct TestMessage {
            fds: Vec<TransferFd<OwnedFd>>,
        }

        let (client, server) = StdUnixStream::pair().unwrap();
        let mut client_stream = MessageStream::new(client).unwrap();
        let mut server_stream = MessageStream::new(server).unwrap();

        let msg = TestMessage {
            fds: vec![
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
            ],
        };

        // Send from client
        client_stream.send_message(&msg).unwrap();

        // Receive on server
        let received: TestMessage = server_stream.recv_message().unwrap();
        assert_eq!(received.fds.len(), 3);

        // Verify all FDs are valid
        use std::os::fd::{AsFd, AsRawFd};
        for fd in &received.fds {
            assert!(fd.as_fd().as_raw_fd() >= 0);
        }
    }

    #[test]
    fn test_bidirectional_communication() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Request {
            id: u32,
        }

        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Response {
            id: u32,
            result: String,
        }

        let (stream1, stream2) = StdUnixStream::pair().unwrap();
        let mut client = MessageStream::new(stream1).unwrap();
        let mut server = MessageStream::new(stream2).unwrap();

        // Client sends request
        let request = Request { id: 1 };
        client.send_message(&request).unwrap();

        // Server receives and responds
        let received_request: Request = server.recv_message().unwrap();
        assert_eq!(received_request, request);

        let response = Response {
            id: received_request.id,
            result: "success".to_string(),
        };
        server.send_message(&response).unwrap();

        // Client receives response
        let received_response: Response = client.recv_message().unwrap();
        assert_eq!(received_response, response);
    }

    #[test]
    fn test_message_too_large_error() {
        let (client, _server) = StdUnixStream::pair().unwrap();
        let mut client_stream = MessageStream::new(client).unwrap();

        // Create a message larger than MAX_MESSAGE_SIZE
        let large_data = vec![0u8; MAX_MESSAGE_SIZE + 1];

        #[derive(Serialize)]
        struct LargeMessage {
            data: Vec<u8>,
        }

        let msg = LargeMessage { data: large_data };

        // Should fail with MessageTooLarge
        let result = client_stream.send_message(&msg);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ClientError::Protocol(ProtocolError::MessageTooLarge)
        ));
    }

    #[test]
    fn test_multiple_messages_in_sequence() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct TestMessage {
            seq: u32,
        }

        let (client, server) = StdUnixStream::pair().unwrap();
        let mut client_stream = MessageStream::new(client).unwrap();
        let mut server_stream = MessageStream::new(server).unwrap();

        // Send multiple messages
        for i in 0..5 {
            let msg = TestMessage { seq: i };
            client_stream.send_message(&msg).unwrap();
        }

        // Receive all messages
        for i in 0..5 {
            let received: TestMessage = server_stream.recv_message().unwrap();
            assert_eq!(received.seq, i);
        }
    }

    #[test]
    fn test_fd_content_preservation() {
        use std::fs::File;

        #[derive(Serialize, Deserialize)]
        struct TestMessage {
            fd: TransferFd<OwnedFd>,
        }

        let (client, server) = StdUnixStream::pair().unwrap();
        let mut client_stream = MessageStream::new(client).unwrap();
        let mut server_stream = MessageStream::new(server).unwrap();

        // Create a file with specific content
        let mut temp_file = tempfile::tempfile().unwrap();
        temp_file.write_all(b"test content").unwrap();
        temp_file.seek(io::SeekFrom::Start(0)).unwrap();

        let fd: OwnedFd = temp_file.into();
        let msg = TestMessage {
            fd: TransferFd::new(fd),
        };

        // Send the message
        client_stream.send_message(&msg).unwrap();

        // Receive and verify
        let received: TestMessage = server_stream.recv_message().unwrap();
        let mut received_file = File::from(received.fd.into_inner());
        received_file.seek(io::SeekFrom::Start(0)).unwrap();

        let mut content = String::new();
        received_file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "test content");
    }
}
