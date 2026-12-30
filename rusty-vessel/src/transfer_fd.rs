// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

//! TransferFd - File descriptor serialization and deserialization
//!
//! This module provides a way to serialize and deserialize file descriptors alongside
//! data structures. When serializing a structure containing `TransferFd` instances,
//! the file descriptors are automatically cloned and collected into a separate vector.
//! When deserializing, file descriptors are consumed from a provided vector and
//! reassigned to `TransferFd` instances in the same order.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};

scoped_tls::scoped_thread_local! {
    /// Scoped thread-local context for collecting file descriptors during serialization.
    /// Only accessible within `serialize_with_fds()` scope.
    static FD_SERIALIZE_CONTEXT: RefCell<Vec<OwnedFd>>
}

scoped_tls::scoped_thread_local! {
    /// Scoped thread-local context for providing file descriptors during deserialization.
    /// Only accessible within `deserialize_with_fds()` scope.
    static FD_DESERIALIZE_CONTEXT: RefCell<VecDeque<OwnedFd>>
}

/// A wrapper around a file descriptor that can be serialized and deserialized.
///
/// When serialized, the file descriptor is cloned using `try_clone_to_owned()`
/// and added to the collection. When deserialized, a file descriptor is consumed
/// from the provided vector. The serialized representation is a marker byte (`0u8`).
#[derive(Debug)]
pub struct TransferFd<F: AsFd> {
    fd: F,
}

impl<F: AsFd> TransferFd<F> {
    /// Create a new `TransferFd` wrapping the given file descriptor.
    pub fn new(fd: F) -> Self {
        Self { fd }
    }

    /// Unwrap and return the inner file descriptor.
    pub fn into_inner(self) -> F {
        self.fd
    }
}

impl<F: AsFd> AsFd for TransferFd<F> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl<F: AsFd> Serialize for TransferFd<F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Clone the file descriptor
        let cloned = self
            .fd
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| ser::Error::custom("Failed to clone fd"))?;

        // Add to the collection
        // Note: .with() will panic if called outside serialize_with_fds() scope
        FD_SERIALIZE_CONTEXT.with(|ctx| {
            ctx.borrow_mut().push(cloned);
        });

        // Serialize as u8 marker (0) to ensure proper Option handling and round-tripping
        serializer.serialize_u8(0)
    }
}

impl<'de, F: AsFd + From<OwnedFd>> Deserialize<'de> for TransferFd<F> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Deserialize as u8
        deserializer.deserialize_u8(TransferFdVisitor::<F>::new())
    }
}

struct TransferFdVisitor<F> {
    _phantom: std::marker::PhantomData<F>,
}

impl<F> TransferFdVisitor<F> {
    fn new() -> Self {
        Self {
            _phantom: std::marker::PhantomData,
        }
    }
}

impl<'de, F: AsFd + From<OwnedFd>> de::Visitor<'de> for TransferFdVisitor<F> {
    type Value = TransferFd<F>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("u8 marker for TransferFd")
    }

    fn visit_u8<E>(self, _value: u8) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        // Pop the next file descriptor from the queue
        // Note: .with() will panic if called outside deserialize_with_fds() scope
        let fd = FD_DESERIALIZE_CONTEXT.with(|queue| {
            queue.borrow_mut().pop_front().ok_or_else(|| {
                de::Error::custom("Not enough file descriptors provided for deserialization")
            })
        })?;

        Ok(TransferFd { fd: F::from(fd) })
    }
}

/// Serialize a value and collect all file descriptors.
///
/// Returns `(serializer_output, collected_fds)`.
pub fn serialize_with_fds<T, R, E, F>(value: &T, serializer: F) -> Result<(R, Vec<OwnedFd>), E>
where
    T: Serialize,
    F: FnOnce(&T) -> Result<R, E>,
{
    let fd_vec = RefCell::new(Vec::new());
    let result = FD_SERIALIZE_CONTEXT.set(&fd_vec, || serializer(value));
    result.map(|output| (output, fd_vec.into_inner()))
}

/// Deserialize a value and provide file descriptors from a queue.
///
/// File descriptors are consumed in order from the front of the queue.
/// Extra FDs remaining in the queue after deserialization are ignored.
pub fn deserialize_with_fds<T, E, F>(fds: &mut VecDeque<OwnedFd>, deserializer: F) -> Result<T, E>
where
    F: FnOnce() -> Result<T, E>,
{
    // Temporarily move the queue into an owned RefCell to avoid lifetime issues
    // with scoped_tls and RefCell's invariance
    let owned_queue = std::mem::take(fds);
    let fd_queue = RefCell::new(owned_queue);
    let result = FD_DESERIALIZE_CONTEXT.set(&fd_queue, deserializer);
    // Move the queue back to the caller's mutable reference
    *fds = fd_queue.into_inner();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;
    use std::os::unix::net::UnixStream;

    fn create_test_fd() -> OwnedFd {
        let (fd1, _fd2) = UnixStream::pair().unwrap();
        fd1.into()
    }

    #[test]
    fn test_single_sendable_fd() {
        #[derive(Serialize)]
        struct Data {
            fd: TransferFd<OwnedFd>,
        }

        let test_fd = create_test_fd();
        let data = Data {
            fd: TransferFd::new(test_fd),
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        assert!(!bytes.is_empty());
        assert_eq!(fds.len(), 1);
    }

    #[test]
    fn test_multiple_sendable_fds() {
        #[derive(Serialize)]
        struct Data {
            fd1: TransferFd<OwnedFd>,
            fd2: TransferFd<OwnedFd>,
            fd3: TransferFd<OwnedFd>,
        }

        let data = Data {
            fd1: TransferFd::new(create_test_fd()),
            fd2: TransferFd::new(create_test_fd()),
            fd3: TransferFd::new(create_test_fd()),
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        assert!(!bytes.is_empty());
        assert_eq!(fds.len(), 3);
    }

    #[test]
    fn test_vec_of_sendable_fds() {
        #[derive(Serialize)]
        struct Data {
            fds: Vec<TransferFd<OwnedFd>>,
        }

        let data = Data {
            fds: vec![
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
            ],
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        assert!(!bytes.is_empty());
        assert_eq!(fds.len(), 4);
    }

    #[test]
    fn test_nested_structure() {
        #[derive(Serialize)]
        struct Inner {
            fd: TransferFd<OwnedFd>,
        }

        #[derive(Serialize)]
        struct Outer {
            inner1: Inner,
            inner2: Inner,
            direct_fd: TransferFd<OwnedFd>,
        }

        let data = Outer {
            inner1: Inner {
                fd: TransferFd::new(create_test_fd()),
            },
            inner2: Inner {
                fd: TransferFd::new(create_test_fd()),
            },
            direct_fd: TransferFd::new(create_test_fd()),
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        assert!(!bytes.is_empty());
        assert_eq!(fds.len(), 3);
    }

    #[test]
    fn test_option_some() {
        #[derive(Serialize)]
        struct Data {
            maybe_fd: Option<TransferFd<OwnedFd>>,
        }

        let data = Data {
            maybe_fd: Some(TransferFd::new(create_test_fd())),
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        assert!(!bytes.is_empty());
        assert_eq!(fds.len(), 1);
    }

    #[test]
    fn test_option_none() {
        #[derive(Serialize)]
        struct Data {
            maybe_fd: Option<TransferFd<OwnedFd>>,
        }

        let data = Data { maybe_fd: None };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        assert!(!bytes.is_empty());
        assert_eq!(fds.len(), 0);
    }

    #[test]
    #[should_panic(
        expected = "cannot access a scoped thread local variable without calling `set` first"
    )]
    fn test_serialize_without_context_panics() {
        let fd = TransferFd::new(create_test_fd());
        // This should panic because we're not using serialize_with_fds()
        let _ = serde_cbor::to_vec(&fd);
    }

    // Deserialization tests

    #[test]
    fn test_roundtrip_single_fd() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            value: u32,
            fd: TransferFd<OwnedFd>,
        }

        let data = Data {
            value: 42,
            fd: TransferFd::new(create_test_fd()),
        };

        // Serialize
        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();
        assert_eq!(fds.len(), 1);

        // Deserialize
        let mut fd_queue = VecDeque::from(fds);
        let restored: Data =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes)).unwrap();
        assert_eq!(restored.value, 42);

        // Verify the FD works by checking it's a valid file descriptor
        use std::os::fd::AsRawFd;
        assert!(restored.fd.as_fd().as_raw_fd() >= 0);
    }

    #[test]
    fn test_roundtrip_multiple_fds() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            fd1: TransferFd<OwnedFd>,
            fd2: TransferFd<OwnedFd>,
            fd3: TransferFd<OwnedFd>,
        }

        let data = Data {
            fd1: TransferFd::new(create_test_fd()),
            fd2: TransferFd::new(create_test_fd()),
            fd3: TransferFd::new(create_test_fd()),
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();
        assert_eq!(fds.len(), 3);

        let mut fd_queue = VecDeque::from(fds);
        let restored: Data =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes)).unwrap();

        use std::os::fd::AsRawFd;
        assert!(restored.fd1.as_fd().as_raw_fd() >= 0);
        assert!(restored.fd2.as_fd().as_raw_fd() >= 0);
        assert!(restored.fd3.as_fd().as_raw_fd() >= 0);
    }

    #[test]
    fn test_roundtrip_vec_of_fds() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            fds: Vec<TransferFd<OwnedFd>>,
        }

        let data = Data {
            fds: vec![
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
                TransferFd::new(create_test_fd()),
            ],
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();
        assert_eq!(fds.len(), 4);

        let mut fd_queue = VecDeque::from(fds);
        let restored: Data =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes)).unwrap();
        assert_eq!(restored.fds.len(), 4);

        use std::os::fd::AsRawFd;
        for fd in &restored.fds {
            assert!(fd.as_fd().as_raw_fd() >= 0);
        }
    }

    #[test]
    fn test_roundtrip_nested_structure() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Inner {
            fd: TransferFd<OwnedFd>,
        }

        #[derive(Serialize, Deserialize, Debug)]
        struct Outer {
            inner1: Inner,
            inner2: Inner,
            direct_fd: TransferFd<OwnedFd>,
        }

        let data = Outer {
            inner1: Inner {
                fd: TransferFd::new(create_test_fd()),
            },
            inner2: Inner {
                fd: TransferFd::new(create_test_fd()),
            },
            direct_fd: TransferFd::new(create_test_fd()),
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();
        assert_eq!(fds.len(), 3);

        let mut fd_queue = VecDeque::from(fds);
        let restored: Outer =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes)).unwrap();

        use std::os::fd::AsRawFd;
        assert!(restored.inner1.fd.as_fd().as_raw_fd() >= 0);
        assert!(restored.inner2.fd.as_fd().as_raw_fd() >= 0);
        assert!(restored.direct_fd.as_fd().as_raw_fd() >= 0);
    }

    #[test]
    fn test_roundtrip_option_some() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            maybe_fd: Option<TransferFd<OwnedFd>>,
        }

        let data = Data {
            maybe_fd: Some(TransferFd::new(create_test_fd())),
        };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();
        assert_eq!(fds.len(), 1);

        let mut fd_queue = VecDeque::from(fds);
        let restored: Data =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes)).unwrap();
        assert!(restored.maybe_fd.is_some());

        use std::os::fd::AsRawFd;
        assert!(restored.maybe_fd.unwrap().as_fd().as_raw_fd() >= 0);
    }

    #[test]
    fn test_roundtrip_option_none() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            maybe_fd: Option<TransferFd<OwnedFd>>,
        }

        let data = Data { maybe_fd: None };

        let (bytes, fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();
        assert_eq!(fds.len(), 0);

        let mut fd_queue = VecDeque::from(fds);
        let restored: Data =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes)).unwrap();
        assert!(restored.maybe_fd.is_none());
    }

    #[test]
    fn test_deserialize_not_enough_fds() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            fd1: TransferFd<OwnedFd>,
            fd2: TransferFd<OwnedFd>,
        }

        let data = Data {
            fd1: TransferFd::new(create_test_fd()),
            fd2: TransferFd::new(create_test_fd()),
        };

        let (bytes, _fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        // Try to deserialize with only one FD (need 2)
        let mut fd_queue = VecDeque::from(vec![create_test_fd()]);
        let result: Result<Data, _> =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes));
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Not enough file descriptors")
        );
    }

    #[test]
    fn test_deserialize_extra_fds_ignored() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            fd: TransferFd<OwnedFd>,
        }

        let data = Data {
            fd: TransferFd::new(create_test_fd()),
        };

        let (bytes, _fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        // Provide more FDs than needed - extras should be ignored
        let fds = vec![create_test_fd(), create_test_fd(), create_test_fd()];
        let mut fd_queue = VecDeque::from(fds);
        let result: Result<Data, _> =
            deserialize_with_fds(&mut fd_queue, || serde_cbor::from_slice(&bytes));
        assert!(result.is_ok());
    }

    #[test]
    #[should_panic(
        expected = "cannot access a scoped thread local variable without calling `set` first"
    )]
    fn test_deserialize_without_context_panics() {
        #[derive(Serialize, Deserialize, Debug)]
        struct Data {
            fd: TransferFd<OwnedFd>,
        }

        let data = Data {
            fd: TransferFd::new(create_test_fd()),
        };

        let (bytes, _fds) = serialize_with_fds(&data, serde_cbor::to_vec).unwrap();

        // This should panic because we're not using deserialize_with_fds()
        let _: Data = serde_cbor::from_slice(&bytes).unwrap();
    }
}
