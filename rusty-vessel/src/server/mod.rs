// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Author: Martin Blix Grydeland <martin@varnish-software.com>

mod connection;
mod counters;
pub mod history;
mod io;
pub mod query;

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;

use log::{debug, error, warn};

use tokio::net::{UnixListener, UnixStream};
use tokio::runtime::Runtime;
use tokio::task::JoinSet;

use tokio_util::sync::CancellationToken;

use nix::errno::Errno;
use nix::fcntl::OFlag;
#[cfg(target_os = "linux")]
use nix::fcntl::open;
#[cfg(target_os = "linux")]
use nix::sys::memfd::{MFdFlags, memfd_create};
#[cfg(any(not(target_os = "linux"), test))]
use nix::sys::mman::{shm_open, shm_unlink};
use nix::sys::signal::{SigSet, Signal};
use nix::sys::socket::{AddressFamily, Backlog, SockaddrLike, UnixAddr, bind, getsockname, listen};
#[cfg(not(target_os = "macos"))]
use nix::sys::socket::{getsockopt, sockopt};
#[cfg(target_os = "linux")]
use nix::sys::stat::fchmod;
use nix::sys::stat::{Mode, SFlag, fstat, stat};
use nix::unistd::{SysconfVar, ftruncate, sysconf, unlink};

use anyhow::{Context, Result, anyhow, bail};

use std::sync::Mutex;
use std::time::Duration;

use crate::channel::ChannelRegistry;
use crate::counters::{CounterArea, CounterSet};
use crate::format::{
    ConnectionSlot, DISCONNECT_MESSAGE_MAX, DisconnectReason, DisconnectStatus, NodeHeader,
};
use crate::node::Chain;
use crate::node::local::{LocalStore, LocalStoreHandle, LocalTreeRef, RecordStatsSink};
use crate::protocol;
use crate::registry;
use crate::util::{OwnedSharedMap, OwnedSharedMapMode};

use connection::Connection;
pub use connection::ConnectionError;
pub use counters::ServerCounters;

pub use crate::protocol::ServerId;

/// The shared memory the node store lives in, as created: the server's
/// read-write mapping, and the read-only descriptor every client
/// receives. The two part ways through [`SharedMemory::into_parts`], the
/// mapping to the store that owns it and the descriptor to the server.
///
/// Clients must never be able to write the segment, on any platform.
/// The descriptor handed to them is opened read-only, so it cannot back
/// a writable mapping, and the object's mode denies every other user
/// any open at all. Linux gets there with a memfd
/// ([`SharedMemory::new_memfd`]), everything else with a POSIX shared memory
/// object ([`SharedMemory::new_shm`]).
#[derive(Debug)]
struct SharedMemory {
    fd: OwnedFd,
    map: OwnedSharedMap,
}

/// The system's page size, for rounding the shared segment.
fn page_size() -> usize {
    let page = sysconf(SysconfVar::PAGE_SIZE)
        .expect("sysconf(_SC_PAGE_SIZE) failed")
        .expect("_SC_PAGE_SIZE has no value");
    usize::try_from(page)
        .ok()
        .filter(|page| *page > 0)
        .expect("page size is positive")
}

impl SharedMemory {
    /// Create the segment: a memfd on Linux, a POSIX shm object elsewhere.
    fn new(name: &str, map_size: usize) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            Self::new_memfd(name, map_size)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            Self::new_shm(map_size)
        }
    }

    /// Split into the descriptor for clients and the server's mapping.
    fn into_parts(self) -> (OwnedFd, OwnedSharedMap) {
        (self.fd, self.map)
    }
}

#[cfg(target_os = "linux")]
impl SharedMemory {
    /// The segment as a memfd. The read-only reopen goes through
    /// `/proc/self/fd`, so `/proc` must be mounted for the server to
    /// start.
    fn new_memfd(name: &str, map_size: usize) -> Result<Self> {
        let map_size = map_size.next_multiple_of(page_size());
        let rw = memfd_create(name, MFdFlags::MFD_CLOEXEC)?;

        ftruncate(&rw, map_size as _)?;

        // Create our read/write mapping. It outlives the descriptor.
        let map = OwnedSharedMap::new(&rw, 0, map_size, OwnedSharedMapMode::ReadWrite)?;

        // Owner read-only from here on: the reopen yields a read-only
        // descriptor for clients, and no writable one can be opened.
        fchmod(&rw, Mode::S_IRUSR)?;
        let fd = open(
            format!("/proc/self/fd/{}", rw.as_raw_fd()).as_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .context("reopening the shared segment read-only via /proc/self/fd")?;
        // Trust the path only as far as the inode it produced: without
        // procfs at /proc, that path could name anything.
        let (want, got) = (fstat(&rw)?, fstat(&fd)?);
        if (want.st_dev, want.st_ino) != (got.st_dev, got.st_ino) {
            bail!("/proc/self/fd did not reopen the shared segment");
        }

        Ok(SharedMemory { fd, map })
    }
}

/// A POSIX shared memory name, unlinked when dropped unless the owner
/// has already done so.
#[cfg(any(not(target_os = "linux"), test))]
struct ShmName(String);

#[cfg(any(not(target_os = "linux"), test))]
impl ShmName {
    fn unlink(self) -> Result<()> {
        let name = std::mem::take(&mut std::mem::ManuallyDrop::new(self).0);
        shm_unlink(name.as_str())?;
        Ok(())
    }
}

#[cfg(any(not(target_os = "linux"), test))]
impl Drop for ShmName {
    fn drop(&mut self) {
        let _ = shm_unlink(self.0.as_str());
    }
}

#[cfg(any(not(target_os = "linux"), test))]
impl SharedMemory {
    /// The segment as a POSIX shared memory object, for platforms with
    /// no memfd (macOS) or no way to reopen one read-only (FreeBSD).
    ///
    /// The object is created owner-only. The server maps it read-write,
    /// reopens the name read-only for clients and unlinks it, after which
    /// no further descriptor to it can be opened by anyone. The mode has
    /// to include owner write because FreeBSD's `shm_unlink` demands
    /// write permission on the object itself; on Linux, where this path
    /// only runs under test, that leaves a same-uid `/proc/self/fd`
    /// reopen writable. `shm_open` descriptors are
    /// close-on-exec on Linux, FreeBSD and macOS alike, and macOS allows
    /// exactly one `ftruncate` per object, which is all this needs.
    /// Compiled on Linux under test so the path is exercised in CI, where
    /// `/dev/shm` stands in.
    fn new_shm(map_size: usize) -> Result<Self> {
        let map_size = map_size.next_multiple_of(page_size());
        // Unique, and within macOS's 31-character limit on shm names.
        let name = ShmName(format!(
            "/rusty-vessel-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let rw = shm_open(
            name.0.as_str(),
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?;

        ftruncate(&rw, map_size as _)?;

        // Create our read/write mapping. It outlives the descriptor.
        let map = OwnedSharedMap::new(&rw, 0, map_size, OwnedSharedMapMode::ReadWrite)?;

        let fd = shm_open(name.0.as_str(), OFlag::O_RDONLY, Mode::empty())
            .context("reopening the shared segment read-only by name")?;
        // The name is ours by O_EXCL, but trust only the inode: a same-uid
        // process could have replaced the name in between.
        let (want, got) = (fstat(&rw)?, fstat(&fd)?);
        if (want.st_dev, want.st_ino) != (got.st_dev, got.st_ino) {
            bail!("reopening the shared segment by name yielded a different object");
        }
        name.unlink()?;

        Ok(SharedMemory { fd, map })
    }
}

pub struct ConnectionInfo {
    pub handshake: Arc<protocol::Handshake>,
    pub cancel: CancellationToken,
    pub tripwire: connection::Tripwire,
}

#[derive(Debug, Clone)]
pub struct ConnectionSnapshot {
    pub connection_id: u64,
    pub version_major: u32,
    pub version_minor: u32,
    pub library_version: String,
    pub peer_name: String,
    pub peer_info: Option<String>,
}

type ConnectionList = Arc<RwLock<BTreeMap<u64, ConnectionInfo>>>;

struct ConnectionRegistration {
    connections: ConnectionList,
    connection_id: u64,
    counters: Arc<ServerCounters>,
}

impl ConnectionRegistration {
    fn new(
        connections: ConnectionList,
        connection_id: u64,
        handshake: Arc<protocol::Handshake>,
        cancel: CancellationToken,
        tripwire: connection::Tripwire,
        counters: Arc<ServerCounters>,
    ) -> Self {
        counters.g_conn().inc();
        connections.write().unwrap().insert(
            connection_id,
            ConnectionInfo {
                handshake,
                cancel,
                tripwire,
            },
        );
        Self {
            connections,
            connection_id,
            counters,
        }
    }
}
impl Drop for ConnectionRegistration {
    fn drop(&mut self) {
        self.connections
            .write()
            .unwrap()
            .remove(&self.connection_id)
            .unwrap();
        self.counters.g_conn().dec();
    }
}

#[derive(Debug, Clone)]
pub struct ServerSettings {
    /// Which application's log the server carries, sent to clients in
    /// the handshake: one to 64 printable ASCII characters, no space.
    /// [`Server::new`] and [`Server::new_from_socket`] refuse another.
    pub name: String,
    /// Free text sent to clients after the name in the handshake, which
    /// the library does not interpret: one to 256 printable ASCII
    /// characters or spaces, neither the first nor the last a space.
    /// [`Server::new`] and [`Server::new_from_socket`] refuse another.
    pub info: Option<String>,
    pub buffer_size: usize,
    /// Largest amount of a node a single record may consume - its
    /// payload, its marker, and the rounding to 8 together - clamped
    /// down to what `buffer_size` leaves for one record. A limit falling
    /// between two multiples of 8 buys the lower one.
    ///
    /// A record with variable-length fields that would exceed it has
    /// them truncated to fit and flagged as truncated; one without is
    /// rejected with
    /// [`NodeError::Oversized`](crate::node::local::NodeError::Oversized)
    /// and never emitted.
    ///
    /// Truncation is invisible to queries: a cut `%s` field matches
    /// `eq` and `~` against the bytes that survived.
    ///
    /// Record type registration is exempt - a schema's size follows from
    /// its documentation, not from what an operator meant to bound here.
    pub max_record_size: usize,
    /// Size in bytes of the shared memory segment, one per server,
    /// created at start and handed to every client; rounded up to a
    /// page and sliced into `buffer_size` nodes.
    pub map_size: usize,
    pub handshake_timeout: f64,
    pub handshake_max_length: usize,
    /// Maximum per-query buffer capacity (matches); also the default if no client hint.
    pub query_buffer_capacity: u32,
    /// Retention window depth in ticks for past-replay; 0 disables
    /// retention. The nominal window is `history_depth *
    /// history_tick_interval`, best-effort under memory pressure.
    pub history_depth: u32,
    /// Interval of the server's internal retention tick task. `None`
    /// leaves the retention clock externally driven via
    /// [`History::tick`](history::History::tick), and the retention
    /// window is then unknowable server-side (not advertised).
    pub history_tick_interval: Option<Duration>,
    /// Install the last-resort pressure hook: when node allocation
    /// finds the pool exhausted, release the oldest retained entries
    /// and retry, so a live write never fails while the retention
    /// lanes hold releasable nodes.
    pub history_emergency_release: bool,
    /// Entries released per pressure round by the emergency hook. The
    /// allocator retries while rounds keep releasing, so each NoSpace
    /// event sheds the minimum history; larger slabs trade lock
    /// round-trips for coarser shedding. `0` makes the hook a no-op -
    /// prefer `history_emergency_release: false` to disable it.
    pub history_release_slab: u32,
    /// Per-lane retention floor: tick expiry never shrinks a lane
    /// below this many entries, so a quiet server keeps its newest
    /// transactions past the nominal window (age expires nothing when
    /// there is nothing newer). Memory pressure ignores the floor -
    /// live traffic always wins over the past. `0` keeps the window
    /// purely time-based.
    pub history_min_retain: u32,
    /// Memory to place the [`ServerCounters`] table in, for embedders
    /// that publish the counters themselves. `None` gives the server a
    /// private table. Must be at least `ServerCounters::SIZE` bytes,
    /// 8-byte aligned, and outlive the server; see [`CounterArea::new`]
    /// for the full contract.
    pub counter_area: Option<CounterArea>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        ServerSettings {
            name: "rusty-vessel-server".to_string(),
            info: None,
            buffer_size: 4096,
            max_record_size: usize::MAX,
            map_size: 1024 * 1024 * 128,
            handshake_timeout: 5.0,
            handshake_max_length: 1024,
            query_buffer_capacity: 1024,
            history_depth: 12,
            history_tick_interval: Some(Duration::from_secs(5)),
            history_emergency_release: true,
            history_release_slab: 16,
            history_min_retain: 1024,
            counter_area: None,
        }
    }
}

/// Longest name a server may have, in bytes.
const MAX_NAME_LENGTH: usize = 64;

/// Longest info a server may have, in bytes.
const MAX_INFO_LENGTH: usize = 256;

// The longest greeting, its version numbers ten digits each, fits what a
// client reads.
const _: () = assert!(
    protocol::PROTOCOL_MARKER.len()
        + "/4294967295.4294967295/4294967295 ".len()
        + crate::VERSION.len()
        + " ".len()
        + MAX_NAME_LENGTH
        + " ".len()
        + MAX_INFO_LENGTH
        + "\n".len()
        <= protocol::MAX_HANDSHAKE_LINE_LENGTH
);

impl ServerSettings {
    /// Whether `name` is one a server may have as its
    /// [`name`](Self::name).
    pub fn is_valid_name(name: &str) -> bool {
        (1..=MAX_NAME_LENGTH).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_graphic())
    }

    /// Whether `info` is one a server may have as its
    /// [`info`](Self::info).
    pub fn is_valid_info(info: &str) -> bool {
        (1..=MAX_INFO_LENGTH).contains(&info.len())
            && !info.starts_with(' ')
            && !info.ends_with(' ')
            && info.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
    }

    /// Refuse a name or an info the server may not have.
    fn check_greeting(&self) -> Result<()> {
        if !Self::is_valid_name(&self.name) {
            bail!("Bad server name: {:?}", self.name);
        }
        if let Some(info) = &self.info
            && !Self::is_valid_info(info)
        {
            bail!("Bad server info: {info:?}");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SlotPool - per-connection shared memory status slots
// ---------------------------------------------------------------------------

const SLOT_COOLDOWN: Duration = Duration::from_secs(5);

/// How often the sampled occupancy gauges are refreshed.
const COUNTER_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Back-off after a failed accept before listening again.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);

/// Sentinel `connection_id` for the server-wide status slot, which is allocated
/// like a connection slot but never belongs to a connection. Real ids start at
/// 0, so `u64::MAX` never collides.
const SERVER_STATUS_CONNECTION_ID: u64 = u64::MAX;

struct SlotPool {
    store: LocalStoreHandle,
    slot_size: usize,
    slots_per_node: usize,
    nodes: Vec<LocalTreeRef>,
    next_slot_in_node: usize,
    fresh: Vec<usize>,
    cooling: Vec<usize>,
    available: Vec<usize>,
}

impl SlotPool {
    fn new(store: LocalStoreHandle) -> Self {
        let slot_size = size_of::<ConnectionSlot>();
        let payload = store.node_size_bytes() - size_of::<NodeHeader>();
        let slots_per_node = payload / slot_size;
        assert!(slots_per_node > 0, "node too small for connection slots");

        Self {
            store,
            slot_size,
            slots_per_node,
            nodes: Vec::new(),
            next_slot_in_node: 0,
            fresh: Vec::new(),
            cooling: Vec::new(),
            available: Vec::new(),
        }
    }

    /// Allocate a status slot. Returns the byte offset from shared memory base.
    fn allocate(&mut self, connection_id: u64) -> anyhow::Result<usize> {
        // Try reusing an available slot first
        if let Some(offset) = self.available.pop() {
            self.init_slot(offset, connection_id);
            return Ok(offset);
        }

        // Need a fresh slot from the current node (or allocate a new node)
        if self.nodes.is_empty() || self.next_slot_in_node >= self.slots_per_node {
            let xid = crate::format::Xid::new(1).unwrap(); // internal xid
            let node = self
                .store
                .new_node(xid, 0)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            self.nodes.push(node.into_tree_node());
            self.next_slot_in_node = 0;
        }

        let node = self.nodes.last().unwrap();
        let node_base = (node.idx().get() as usize - 1) * self.store.node_size_bytes();
        let offset = node_base + size_of::<NodeHeader>() + self.next_slot_in_node * self.slot_size;
        self.next_slot_in_node += 1;

        self.init_slot(offset, connection_id);

        Ok(offset)
    }

    /// Return a slot to the fresh list for eventual reuse.
    fn free(&mut self, offset: usize) {
        self.fresh.push(offset);
    }

    /// Rotate the reuse buffers. Called on a timer.
    fn tick(&mut self) {
        self.available.append(&mut self.cooling);
        self.cooling.append(&mut self.fresh);
    }

    fn slot_ptr(&self, offset: usize) -> *mut ConnectionSlot {
        unsafe { self.store.block_ptr().as_ptr().add(offset) as *mut ConnectionSlot }
    }

    /// Initialize a slot to its default state.
    fn init_slot(&self, offset: usize, connection_id: u64) {
        unsafe {
            self.slot_ptr(offset).write(ConnectionSlot {
                connection_id,
                disconnect: DisconnectStatus {
                    reason: AtomicU8::new(DisconnectReason::NotSet as u8),
                    message: [0u8; DISCONNECT_MESSAGE_MAX],
                },
            });
        }
    }
}

// ---------------------------------------------------------------------------
// ServerContext
// ---------------------------------------------------------------------------

struct ServerContext {
    settings: ServerSettings,
    server_id: ServerId,
    slots: Mutex<SlotPool>,
    channel_registry: Arc<ChannelRegistry<Chain>>,
    record_registry: Arc<registry::RecordTypeRegistry>,
    query_registry: Arc<query::QueryRegistry>,
    /// Owns the shared segment's mapping, so every node reference held
    /// anywhere keeps the segment mapped through its store handle.
    store: LocalStoreHandle,
    /// Byte offset from shared memory base to the server-wide status slot.
    server_status_offset: usize,
    /// The read-only descriptor to the shared segment, handed to clients.
    shared_fd: OwnedFd,
    /// The length of the segment, which clients map in full.
    shared_length: usize,
    handshake: String,
    next_connection_id: AtomicU64,
    connections: ConnectionList,
    counters: Arc<ServerCounters>,
    /// Cancelled when the server shuts down; each connection's token is
    /// a child of it.
    shutdown: CancellationToken,
}

impl ServerContext {
    /// Refresh the gauges that mirror node-store and retention occupancy.
    fn sample_counters(&self) {
        let counters = &self.counters;
        counters
            .g_nodes_in_use()
            .set(self.store.nodes_in_use() as u64);
        counters.g_node_capacity().set(self.store.capacity() as u64);
        let (singles, trees) = self.query_registry.history().counts();
        counters.g_history_singles().set(singles as u64);
        counters.g_history_trees().set(trees as u64);
    }
}

impl std::fmt::Debug for ServerContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerContext")
            .field("settings", &self.settings)
            .field("shared_fd", &self.shared_fd)
            .field("shared_length", &self.shared_length)
            .field("handshake", &self.handshake)
            .finish_non_exhaustive()
    }
}

/// A Rusty Vessel server on a listening socket. It accepts connections
/// once [`start_accepting`](Self::start_accepting) is called.
#[derive(Debug)]
pub struct Server {
    ctx: Arc<ServerContext>,
    thread: Option<JoinHandle<()>>,
    lock_file: Option<File>,
    listen_path: Option<PathBuf>,
    lock_path: Option<PathBuf>,
    shutdown: CancellationToken,
    /// Cancelled by `start_accepting`; the accept loop waits for it.
    accepting: CancellationToken,
}

impl Server {
    pub fn new(
        listen_path: &Path,
        lock_path: Option<&Path>,
        settings: ServerSettings,
    ) -> Result<Server> {
        settings.check_greeting()?;
        let lock_path = if let Some(path) = lock_path {
            path.to_path_buf()
        } else {
            // No specific lock path given. Construct the lockpath from
            // the listen_path by adding ".lock" to the listen_path
            // filename.
            listen_path
                .file_name()
                .and_then(|filename| {
                    Some(
                        listen_path
                            .parent()?
                            .join(format!("{}.lock", filename.to_string_lossy())),
                    )
                })
                .ok_or(anyhow!("Bad listen file name: {}", listen_path.display()))?
        };

        let lock_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&lock_path)
            .with_context(|| format!("Failed to open lock file: {}", lock_path.display()))?;
        lock_file
            .try_lock()
            .with_context(|| format!("Failed to acquire lock on file: {}", lock_path.display()))?;

        // Now that we have the lock, we will delete the listen path if it
        // exists (bind requires the file to not exist when called).
        stat(listen_path)
            .and_then(|st| {
                let t = st.st_mode & SFlag::S_IFMT.bits();
                if t == SFlag::S_IFREG.bits() || t == SFlag::S_IFSOCK.bits() {
                    unlink(listen_path)
                } else {
                    Err(Errno::EBADF)
                }
            })
            .or_else(|e| match e {
                Errno::ENOENT => Ok(()),
                _ => Err(e),
            })
            .with_context(|| {
                format!("Failed to delete existing file: {}", listen_path.display())
            })?;

        let listen_sock = crate::util::unix_stream_socket()?;

        let sockaddr = UnixAddr::new(listen_path)
            .with_context(|| format!("Bad listen file path: {}", listen_path.display()))?;
        bind(listen_sock.as_raw_fd(), &sockaddr)
            .with_context(|| "Failed to bind listen socket address")?;
        listen(&listen_sock, Backlog::MAXCONN).with_context(|| "Failed to listen on socket")?;

        let mut server = Self::new_internal(listen_sock, Some(lock_file), settings)?;
        server.listen_path = Some(listen_path.to_path_buf());
        server.lock_path = Some(lock_path);
        Ok(server)
    }

    /// Serve on `listen_sock`, a Unix stream socket the caller has bound
    /// and called `listen` on. A socket not listening is refused, except
    /// on macOS, which cannot tell.
    pub fn new_from_socket(listen_sock: OwnedFd, settings: ServerSettings) -> Result<Server> {
        settings.check_greeting()?;
        let name = getsockname::<UnixAddr>(listen_sock.as_raw_fd())?;
        let Some(AddressFamily::Unix) = name.family() else {
            bail!("Listen socket is not a unix socket");
        };
        // macOS has no SO_ACCEPTCONN to read: getsockopt fails with
        // ENOPROTOOPT.
        #[cfg(not(target_os = "macos"))]
        if !getsockopt(&listen_sock, sockopt::AcceptConn)? {
            bail!("Listen socket is not listening");
        }

        // Caller owns the listen path; leave listen_path/lock_path None.
        Self::new_internal(listen_sock, None, settings)
    }

    /// Start accepting connections. Clients that connect before this
    /// wait in the listen queue. Record types and channels registered
    /// before this are there for every client's first request.
    pub fn start_accepting(&self) {
        self.accepting.cancel();
    }

    pub fn ping(&self) -> &'static str {
        "pong"
    }

    pub fn server_id(&self) -> ServerId {
        self.ctx.server_id
    }

    pub fn channel_registry(&self) -> &Arc<ChannelRegistry<Chain>> {
        &self.ctx.channel_registry
    }

    pub fn record_registry(&self) -> &registry::RecordTypeRegistry {
        &self.ctx.record_registry
    }

    /// The node store over the shared segment. A clone of the handle
    /// keeps the segment mapped, so channels and transactions built on
    /// it may outlive the server.
    pub fn store(&self) -> &LocalStoreHandle {
        &self.ctx.store
    }

    /// The retention lanes backing past-replay. Embedders driving the
    /// clock themselves (`history_tick_interval: None`) call
    /// [`History::tick`](history::History::tick) /
    /// [`History::advance`](history::History::advance) on this handle.
    pub fn history(&self) -> &Arc<history::History> {
        self.ctx.query_registry.history()
    }

    pub fn query_registry(&self) -> &Arc<query::QueryRegistry> {
        &self.ctx.query_registry
    }

    /// The server's statistics counters, in the table
    /// [`ServerSettings::counter_area`] selected.
    pub fn counters(&self) -> &Arc<ServerCounters> {
        &self.ctx.counters
    }

    /// The same counters behind the generic read-side trait, for
    /// embedders that publish several sets uniformly.
    pub fn counter_set(&self) -> Arc<dyn CounterSet> {
        Arc::clone(&self.ctx.counters) as Arc<dyn CounterSet>
    }

    /// Advance the retention clock one tick, counting the releases.
    /// Prefer this over [`History::tick`](history::History::tick) on
    /// [`Self::history`] so the expiry counter stays accurate.
    pub fn history_tick(&self) -> usize {
        let released = self.history().tick();
        self.ctx.counters.c_history_expired().add(released as u64);
        released
    }

    /// Advance the retention clock `n` ticks at once, counting the releases.
    pub fn history_advance(&self, n: usize) -> usize {
        let released = self.history().advance(n);
        self.ctx.counters.c_history_expired().add(released as u64);
        released
    }

    pub fn connections(&self) -> Vec<ConnectionSnapshot> {
        self.ctx
            .connections
            .read()
            .unwrap()
            .iter()
            .map(|(id, info)| ConnectionSnapshot {
                connection_id: *id,
                version_major: info.handshake.version_major,
                version_minor: info.handshake.version_minor,
                library_version: info.handshake.library_version.clone(),
                peer_name: info.handshake.name.clone(),
                peer_info: info.handshake.info.clone(),
            })
            .collect()
    }

    pub fn connection_count(&self) -> usize {
        self.ctx.connections.read().unwrap().len()
    }

    /// Shut down the named connection; its client sees
    /// [`DisconnectReason::ConnectionShutdown`]. Returns `false` if no
    /// connection matches `connection_id`.
    pub fn shutdown_connection(&self, connection_id: u64) -> bool {
        if let Some(info) = self.ctx.connections.read().unwrap().get(&connection_id) {
            info.cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Trip a connection: write `Tripwire` to the disconnect slot, close the
    /// pipe (delivering SIGIO if the client opted in), and cancel the
    /// connection task.
    pub fn trip_connection(&self, connection_id: u64, message: Option<&str>) -> bool {
        if let Some(info) = self
            .ctx
            .connections
            .write()
            .unwrap()
            .get_mut(&connection_id)
        {
            info.tripwire.trip(message);
            info.cancel.cancel();
            self.ctx.counters.c_conn_tripped().inc();
            true
        } else {
            false
        }
    }

    /// Publish a server-wide shutdown into shared memory so connected clients
    /// learn, once their sockets close, that the disconnect was intentional.
    ///
    /// This does no per-connection work: it flips a single flag rather than
    /// writing every connection's slot. The caller is expected to exit the
    /// process afterwards; the flag is only observed by clients after the
    /// socket close that the process exit triggers.
    pub fn flag_shutdown(&self, message: Option<&str>) {
        // Safety: server_status_offset points at the status slot allocated
        // during construction, held live for the server's lifetime.
        let slot = unsafe {
            &*(self
                .ctx
                .store
                .block_ptr()
                .as_ptr()
                .add(self.ctx.server_status_offset) as *const ConnectionSlot)
        };
        slot.disconnect.publish(DisconnectReason::Shutdown, message);
    }

    fn new_internal(
        listen_sock: OwnedFd,
        lock_file: Option<File>,
        settings: ServerSettings,
    ) -> Result<Server> {
        let counters = Arc::new(match settings.counter_area {
            Some(area) => ServerCounters::new_external(area)
                .with_context(|| "Failed to attach counter area")?,
            None => ServerCounters::new_local(),
        });

        let (shared_fd, map) = SharedMemory::new("rusty-vessel", settings.map_size)
            .with_context(|| "Failed to create shared memory space")?
            .into_parts();
        let shared_length = map.length;
        let shutdown = CancellationToken::new();
        let accepting = CancellationToken::new();

        let store = LocalStore::new_mapped(map, settings.buffer_size, settings.max_record_size);

        store.set_record_stats_sink(Arc::clone(&counters) as Arc<dyn RecordStatsSink>);

        let mut slots = SlotPool::new(store.clone());

        // Allocate the server-wide status slot like any connection slot (packed
        // into a shared node), with a sentinel id, and never free it.
        let server_status_offset = slots
            .allocate(SERVER_STATUS_CONNECTION_ID)
            .with_context(|| "Failed to allocate server status slot")?;

        let handshake =
            protocol::Handshake::new(&settings.name, settings.info.as_deref()).to_string();

        let record_registry = Arc::new(
            registry::RecordTypeRegistry::new(store.clone())
                .with_context(|| "Failed to create record type registry")?,
        );
        let channel_registry = Arc::new(
            ChannelRegistry::new(&record_registry)
                .with_context(|| "Failed to create channel registry")?,
        );

        let history = Arc::new(history::History::new(
            settings.history_depth as usize,
            settings.history_min_retain as usize,
        ));
        // The nominal window is only knowable when the server drives
        // the retention clock itself.
        let history_window = settings
            .history_tick_interval
            .filter(|_| history.enabled())
            .map(|tick| tick * settings.history_depth);
        if history.enabled() && settings.history_emergency_release {
            // Release in slabs: the retry loop in the allocator calls
            // again if a slab didn't free enough, so each NoSpace
            // event sheds the minimum history it needs.
            let slab = settings.history_release_slab as usize;
            // Weak, not Arc: the lanes hold refs back into this store, so a
            // strong capture here would close a store->handler->history->lane
            // cycle that leaks the arena on drop.
            let handler_history = Arc::downgrade(&history);
            let handler_counters = Arc::clone(&counters);
            store.set_pressure_handler(Box::new(move || {
                handler_history.upgrade().is_some_and(|history| {
                    let released = history.release_oldest(slab);
                    handler_counters
                        .c_history_pressure_release()
                        .add(released as u64);
                    released > 0
                })
            }));
        }

        let mut query_registry =
            query::QueryRegistry::new(settings.query_buffer_capacity, Arc::clone(&record_registry));
        query_registry.set_history(Arc::clone(&history), history_window);
        query_registry.set_counters(Arc::clone(&counters));
        let query_registry = Arc::new(query_registry);

        let ctx = Arc::new(ServerContext {
            settings,
            server_id: ServerId::random(),
            shared_fd,
            shared_length,
            store,
            channel_registry,
            record_registry,
            query_registry,
            slots: Mutex::new(slots),
            server_status_offset,
            handshake,
            next_connection_id: AtomicU64::new(0),
            connections: Arc::new(RwLock::new(BTreeMap::new())),
            counters,
            shutdown: shutdown.clone(),
        });

        // The runtime runs on the server thread, which blocks SIGPIPE. A
        // multi-thread runtime would start its workers here, on the host's
        // thread, and need the block in `on_thread_start`.
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .enable_io()
            .build()
            .with_context(|| "Failed to construct tokio runtime")?;

        let listener: StdUnixListener = listen_sock.into();
        listener.set_nonblocking(true)?;

        // Spawn the server thread
        let thread = {
            let ctx = ctx.clone();
            let shutdown = shutdown.clone();
            let accepting = accepting.clone();
            spawn_server_thread(move || Self::run(tokio, listener, shutdown, accepting, ctx))
        };

        Ok(Server {
            ctx,
            thread: Some(thread),
            lock_file,
            listen_path: None,
            lock_path: None,
            shutdown,
            accepting,
        })
    }

    async fn run_connection(
        ctx: Arc<ServerContext>,
        stream: UnixStream,
        cancel: CancellationToken,
    ) -> Result<(), ConnectionError> {
        let connection_id = ctx.next_connection_id.fetch_add(1, Ordering::Relaxed);
        ctx.counters.c_conn_accepted().inc();
        // Cancelled below, after the disconnect reason is recorded; not
        // a child of `cancel`.
        let task_cancel = CancellationToken::new();
        let (mut connection, tripwire) = match Connection::new(
            ctx.clone(),
            stream,
            connection_id,
            cancel.clone(),
            task_cancel.clone(),
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                ctx.counters.c_conn_handshake_fail().inc();
                return Err(e);
            }
        };

        let _entry = ConnectionRegistration::new(
            ctx.connections.clone(),
            connection_id,
            connection.get_handshake(),
            cancel.clone(),
            tripwire,
            Arc::clone(&ctx.counters),
        );

        let result = match connection.handle().await {
            Ok(reason) => {
                connection.set_disconnect(reason, None);
                Ok(())
            }
            Err(e) => {
                connection.set_disconnect(
                    DisconnectReason::from(&e),
                    Some(&crate::ErrorChain(&e).to_string()),
                );
                ctx.counters.c_conn_error().inc();
                Err(e)
            }
        };

        // Cascade the connection teardown to any per-connection tasks,
        // now that the client can read why.
        task_cancel.cancel();

        result
    }

    fn run(
        tokio: Runtime,
        listener: StdUnixListener,
        shutdown: CancellationToken,
        accepting: CancellationToken,
        ctx: Arc<ServerContext>,
    ) {
        tokio.block_on(async move {
            let listener = UnixListener::from_std(listener).unwrap();
            let mut connections = JoinSet::new();

            // Spawn the slot pool tick task
            let tick_task = {
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(SLOT_COOLDOWN);
                    loop {
                        interval.tick().await;
                        ctx.slots.lock().unwrap().tick();
                    }
                })
            };

            // Spawn the retention tick task when the server drives the
            // history clock itself.
            let history_tick_task = {
                let history = Arc::clone(ctx.query_registry.history());
                let counters = Arc::clone(&ctx.counters);
                ctx.settings
                    .history_tick_interval
                    .filter(|_| history.enabled())
                    .map(|tick| {
                        tokio::spawn(async move {
                            let mut interval = tokio::time::interval(tick);
                            loop {
                                interval.tick().await;
                                let released = history.tick();
                                counters.c_history_expired().add(released as u64);
                            }
                        })
                    })
            };

            // Spawn the gauge sampling task for occupancy figures owned
            // by layers that don't know about the counters.
            let sample_task = {
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(COUNTER_SAMPLE_INTERVAL);
                    loop {
                        interval.tick().await;
                        ctx.sample_counters();
                    }
                })
            };

            // Nothing is accepted before start_accepting; a shutdown
            // first ends the accept loop below before it accepts.
            tokio::select! {
                biased;

                _ = shutdown.cancelled() => {},
                _ = accepting.cancelled() => {},
            }

            // Accept loop - runs until shutdown is signalled
            loop {
                tokio::select! {
                    biased;

                    _ = shutdown.cancelled() => { break; },

                    result = listener.accept() => {
                        match result {
                            Ok((stream, _)) => {
                                let ctx = ctx.clone();
                                let cancel = shutdown.child_token();

                                connections.spawn(async move {
                                    Self::run_connection(ctx, stream, cancel).await.unwrap_or_else(|e| {
                                        warn!(
                                            "Abnormal close of connection: {}",
                                            crate::ErrorChain(&e)
                                        );
                                    });
                                });
                            }
                            Err(e) => {
                                // Pause so a persistent failure such as EMFILE doesn't spin the loop.
                                warn!("accept failed: {e}");
                                tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                            }
                        }
                    },
                }
            }

            // Wait for all connection tasks to finish, surfacing panics and
            // unexpected task errors. Cancellation is expected during shutdown.
            while let Some(res) = connections.join_next().await {
                match res {
                    Ok(()) => {}
                    Err(e) if e.is_panic() => {
                        error!("connection task panicked: {e}");
                    }
                    Err(e) if e.is_cancelled() => {
                        debug!("connection task cancelled");
                    }
                    Err(e) => warn!("connection task error: {e}"),
                }
            }

            tick_task.abort();
            sample_task.abort();
            if let Some(task) = history_tick_task {
                task.abort();
            }
        });
    }
}

/// Spawn the server thread, with `SIGPIPE` blocked on it for its whole
/// life.
fn spawn_server_thread(run: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut sigpipe = SigSet::empty();
        sigpipe.add(Signal::SIGPIPE);
        sigpipe
            .thread_block()
            .expect("pthread_sigmask fails only on an invalid how");
        run()
    })
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.thread.take().unwrap().join().unwrap();
        if let Some(file) = self.lock_file.take() {
            // Do an explicit unlock on the lock file here now that we
            // have joined on the acceptor thread. While the file will
            // become unlocked once the file descriptor is closed, it is
            // possible to race on the OS cleanup leading to the unlock,
            // causing spurious test failures.
            file.unlock().unwrap();
        }
        if let Some(path) = self.listen_path.take() {
            unlink(&path).ok();
        }
        if let Some(path) = self.lock_path.take() {
            unlink(&path).ok();
        }
    }
}

#[cfg(test)]
impl Server {
    /// The id of the record type registered under `name`.
    pub(crate) fn record_id(&self, name: &str) -> crate::format::RecordId {
        use crate::registry::SchemaRegistry;
        self.record_registry()
            .record_type_by_name(name)
            .expect("record type registered")
            .id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn create_shared() {
        let _ = SharedMemory::new("test", 4096).expect("Failed to initialize");
    }

    /// Clients receive a read-only descriptor to the segment and cannot
    /// map it writable. The server keeps writing through its own mapping.
    fn assert_read_only_for_clients(shared: &SharedMemory) {
        let len = shared.map.length;

        let writable = OwnedSharedMap::new(&shared.fd, 0, len, OwnedSharedMapMode::ReadWrite);
        // POSIX specifies EACCES for a writable mapping of a descriptor
        // not open for writing; XNU's POSIX shm objects return EPERM.
        let denied = if cfg!(target_os = "macos") {
            Errno::EPERM
        } else {
            Errno::EACCES
        };
        assert_eq!(writable.err(), Some(denied));

        let client = OwnedSharedMap::new(&shared.fd, 0, len, OwnedSharedMapMode::Read).unwrap();
        unsafe { shared.map.addr.cast::<u8>().as_ptr().write_volatile(0xA5) };
        let seen = unsafe { client.addr.cast::<u8>().as_ptr().read_volatile() };
        assert_eq!(seen, 0xA5);
    }

    /// The memfd's owner-read-only mode also stops the descriptor from
    /// being reopened read-write through `/proc/self/fd`.
    #[cfg(target_os = "linux")]
    #[test]
    fn memfd_segment_is_read_only_for_clients() {
        let shared = SharedMemory::new_memfd("test", 4096).unwrap();
        assert_read_only_for_clients(&shared);

        let reopened = open(
            format!("/proc/self/fd/{}", shared.fd.as_raw_fd()).as_str(),
            OFlag::O_RDWR | OFlag::O_CLOEXEC,
            Mode::empty(),
        );
        assert_eq!(reopened.err(), Some(Errno::EACCES));
    }

    #[test]
    fn shm_segment_is_read_only_for_clients() {
        assert_read_only_for_clients(&SharedMemory::new_shm(4096).unwrap());
    }

    #[test]
    fn create_server() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let _server = Server::new(&path, None, ServerSettings::default()).unwrap();
    }

    /// A channel built on the server's store may outlive the server:
    /// the store handle it holds keeps the segment mapped.
    #[test]
    fn channel_outlives_server() {
        use crate::format::{RecordId, Xid};

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        let mut channel =
            crate::channel::Channel::new(Xid::new(1).unwrap(), server.store().clone(), Some(256))
                .unwrap();

        drop(server);
        channel.write(RecordId::new(1).unwrap(), b"after").unwrap();
        drop(channel);
    }

    /// As [`channel_outlives_server`], for a transaction, whose drop
    /// also delivers the finished chain to the query registry.
    #[test]
    fn transaction_outlives_server() {
        use crate::format::Xid;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        let txn = crate::transaction::TransactionMut::new_root(
            Xid::new(1).unwrap(),
            0,
            server.store().clone(),
            server.query_registry().clone(),
        )
        .unwrap();

        drop(server);
        drop(txn);
    }

    #[test]
    fn create_server_delete_existing_socket() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");

        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        drop(server);
        let _server = Server::new(&path, None, ServerSettings::default()).unwrap();
    }

    #[test]
    fn create_server_lock_fail() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");

        let _server = Server::new(&path, None, ServerSettings::default()).unwrap();
        let _server2 = Server::new(&path, None, ServerSettings::default()).unwrap_err();
    }

    #[test]
    fn create_server_and_connect() {
        use std::os::unix::net::UnixStream;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();

        let _stream = UnixStream::connect(path).unwrap();
        sleep(Duration::from_millis(1000));
    }

    fn bound_socket(path: &Path) -> OwnedFd {
        let sock = crate::util::unix_stream_socket().unwrap();
        bind(sock.as_raw_fd(), &UnixAddr::new(path).unwrap()).unwrap();
        sock
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn new_from_socket_refuses_socket_not_listening() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let err =
            Server::new_from_socket(bound_socket(&path), ServerSettings::default()).unwrap_err();
        assert_eq!(err.to_string(), "Listen socket is not listening");
    }

    #[test]
    fn new_from_socket_serves_listening_socket() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let sock = bound_socket(&path);
        listen(&sock, Backlog::new(4).unwrap()).unwrap();
        let server = Server::new_from_socket(sock, ServerSettings::default()).unwrap();
        server.start_accepting();
        let _client = connect(&path);
    }

    /// A valid name parses back from the handshake as it was sent.
    #[test]
    fn a_valid_name_parses_back_from_the_handshake() {
        let longest = "x".repeat(64);
        for name in ["rusty-vessel-server", "a", "~!\"#", &longest] {
            assert!(ServerSettings::is_valid_name(name), "{name:?}");
            let line = protocol::Handshake::new(name, None).to_string();
            assert_eq!(line.parse::<protocol::Handshake>().unwrap().name, name);
        }
        let too_long = "x".repeat(65);
        for name in [
            "",
            " ",
            "two words",
            "tab\there",
            "line\nbreak",
            "naïve",
            &too_long,
        ] {
            assert!(!ServerSettings::is_valid_name(name), "{name:?}");
        }
    }

    /// A valid info parses back from the handshake as it was sent.
    #[test]
    fn a_valid_info_parses_back_from_the_handshake() {
        let longest = "x".repeat(256);
        for info in ["a", "version 1.0 (test)", "a  b", "~!\"#", &longest] {
            assert!(ServerSettings::is_valid_info(info), "{info:?}");
            let line = protocol::Handshake::new("rusty-vessel-server", Some(info)).to_string();
            let parsed = line.parse::<protocol::Handshake>().unwrap();
            assert_eq!(parsed.info.as_deref(), Some(info));
        }
        let too_long = "x".repeat(257);
        for info in [
            "",
            " ",
            " first",
            "last ",
            "tab\there",
            "line\nbreak",
            "naïve",
            &too_long,
        ] {
            assert!(!ServerSettings::is_valid_info(info), "{info:?}");
        }
    }

    /// `Server::new` refuses an invalid name or info before it takes
    /// the lock or binds the socket.
    #[test]
    fn new_refuses_an_invalid_name_or_info() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        for name in ["", "two words", "naïve"] {
            let settings = ServerSettings {
                name: name.to_string(),
                ..ServerSettings::default()
            };
            let err = Server::new(&path, None, settings).unwrap_err();
            assert_eq!(err.to_string(), format!("Bad server name: {name:?}"));
        }
        for info in ["", "last "] {
            let settings = ServerSettings {
                info: Some(info.to_string()),
                ..ServerSettings::default()
            };
            let err = Server::new(&path, None, settings).unwrap_err();
            assert_eq!(err.to_string(), format!("Bad server info: {info:?}"));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// The longest name and info reach a client as sent.
    #[test]
    fn the_longest_name_and_info_reach_a_client() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let name = "n".repeat(64);
        let info = format!("info {}", "i".repeat(251));
        let settings = ServerSettings {
            name: name.clone(),
            info: Some(info.clone()),
            ..ServerSettings::default()
        };
        let server = Server::new(&path, None, settings).unwrap();
        server.start_accepting();
        let client = connect(&path);
        assert_eq!(client.server_info().name, name);
        assert_eq!(client.server_info().info, Some(info));
    }

    #[test]
    fn new_from_socket_refuses_an_invalid_name() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let sock = bound_socket(&path);
        listen(&sock, Backlog::new(4).unwrap()).unwrap();
        let settings = ServerSettings {
            name: "two words".to_string(),
            ..ServerSettings::default()
        };
        let err = Server::new_from_socket(sock, settings).unwrap_err();
        assert_eq!(err.to_string(), "Bad server name: \"two words\"");
    }

    fn connect(path: &Path) -> crate::client::Connection {
        crate::client::Connection::connect(path, "test-client", Duration::from_secs(5)).unwrap()
    }

    fn wait_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..500 {
            if cond() {
                return;
            }
            sleep(Duration::from_millis(10));
        }
        panic!("condition not met within 5s");
    }

    #[test]
    fn counters_track_connections_in_local_table() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let counters = server.counters();
        assert!(!counters.storage().is_external());
        assert_eq!(counters.c_conn_accepted().get(), 0);

        let client = connect(&path);
        wait_until(|| counters.g_conn().get() == 1);
        assert_eq!(counters.c_conn_accepted().get(), 1);

        drop(client);
        wait_until(|| counters.g_conn().get() == 0);
        assert_eq!(counters.c_conn_accepted().get(), 1);
        assert_eq!(counters.c_conn_error().get(), 0);
        assert_eq!(counters.c_conn_handshake_fail().get(), 0);
    }

    #[test]
    fn counter_set_reads_through_the_trait() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        server.start_accepting();
        let set = server.counter_set();
        assert_eq!(set.desc().name, "rusty_vessel");
        assert_eq!(set.get("c_conn_accepted"), Some(0));

        let before = set.snapshot();
        let _client = connect(&path);
        wait_until(|| set.get("g_conn") == Some(1));
        let delta = set.snapshot().since(&before);
        let accepted = delta
            .readings
            .iter()
            .find(|r| r.desc.name == "c_conn_accepted")
            .unwrap();
        assert_eq!(accepted.delta, Some(1));
        assert!(
            set.snapshot()
                .render_text(crate::counters::Level::Info)
                .contains("g_conn ")
        );
    }

    #[test]
    fn counters_land_in_external_area() {
        use std::os::unix::net::UnixStream;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let mut table = vec![u64::MAX; ServerCounters::COUNT];
        let area = unsafe {
            CounterArea::new(
                std::ptr::NonNull::new(table.as_mut_ptr().cast::<u8>()).unwrap(),
                ServerCounters::SIZE,
            )
        };
        let settings = ServerSettings {
            counter_area: Some(area),
            ..ServerSettings::default()
        };
        let server = Server::new(&path, None, settings).unwrap();
        server.start_accepting();
        let counters = server.counters();
        assert!(counters.storage().is_external());

        let accepted = ServerCounters::DESC
            .elems
            .iter()
            .position(|d| d.name == "c_conn_accepted")
            .unwrap();
        let handshake_fail = ServerCounters::DESC
            .elems
            .iter()
            .position(|d| d.name == "c_conn_handshake_fail")
            .unwrap();
        let read = |i: usize| unsafe {
            std::ptr::read_volatile(table.as_ptr().add(i) as *const std::sync::atomic::AtomicU64)
                .into_inner()
        };
        // Attach zeroed the table: no slot still holds the fill. The
        // server's gauge sampler runs as soon as its thread is up and
        // writes the node capacity, so "all zero" would race it.
        assert!((0..ServerCounters::COUNT).all(|i| read(i) != u64::MAX));
        assert_eq!(read(accepted), 0);
        assert_eq!(read(handshake_fail), 0);

        let client = connect(&path);
        wait_until(|| counters.g_conn().get() == 1);
        assert_eq!(read(accepted), 1);

        // A raw connection that hangs up without a greeting is a
        // handshake failure.
        let raw = UnixStream::connect(&path).unwrap();
        drop(raw);
        wait_until(|| read(handshake_fail) == 1);
        assert_eq!(read(accepted), 2);

        drop(client);
        drop(server);
        // The table is the caller's and keeps its final values.
        assert_eq!(read(accepted), 2);
        assert_eq!(read(handshake_fail), 1);
    }

    #[test]
    fn counters_tally_records_when_transaction_closes() {
        use crate::format::{RecordId, Xid};
        use crate::transaction::TransactionMut;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        let counters = server.counters();

        let mut txn = TransactionMut::new_root(
            Xid::new(7).unwrap(),
            0,
            server.store().clone(),
            Arc::clone(server.query_registry()),
        )
        .unwrap();
        let id = RecordId::new(1).unwrap();
        txn.channel_mut().write(id, b"hello").unwrap();
        txn.channel_mut().write(id, b"world!").unwrap();
        // The tally lives on the node until the transaction retires it.
        assert_eq!(counters.c_records().get(), 0);

        let too_big = vec![0u8; server.store().max_record_size() + 1];
        assert!(txn.channel_mut().write(id, &too_big).is_err());
        assert_eq!(counters.c_records_oversized().get(), 1);

        drop(txn);
        assert_eq!(counters.c_records().get(), 2);
        assert_eq!(counters.c_record_bytes().get(), 11);
    }

    #[test]
    fn counter_area_too_small_fails_construction() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let mut table = vec![0u64; ServerCounters::COUNT - 1];
        let area = unsafe {
            CounterArea::new(
                std::ptr::NonNull::new(table.as_mut_ptr().cast::<u8>()).unwrap(),
                (ServerCounters::COUNT - 1) * 8,
            )
        };
        let settings = ServerSettings {
            counter_area: Some(area),
            ..ServerSettings::default()
        };
        let err = Server::new(&path, None, settings).unwrap_err();
        assert!(err.to_string().contains("counter area"), "{err}");
    }

    #[test]
    fn server_id_stable_across_calls() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();
        assert_eq!(server.server_id(), server.server_id());
    }

    #[test]
    fn server_id_distinct_across_instances() {
        let dir = tempdir().unwrap();
        let path1 = dir.path().join("listen1");
        let path2 = dir.path().join("listen2");
        let s1 = Server::new(&path1, None, ServerSettings::default()).unwrap();
        let s2 = Server::new(&path2, None, ServerSettings::default()).unwrap();
        assert_ne!(s1.server_id(), s2.server_id());
    }

    /// The pressure handler lives in the store while the retention lanes
    /// hold refs back into that store, so a strong `Arc<History>` capture
    /// would leak the whole arena on drop. Retain an entry (so a lane pins
    /// a store ref, arming the cycle) and assert both `History` and the
    /// store actually drop with the server.
    #[test]
    fn dropping_server_releases_history_and_store() {
        use crate::format::Xid;

        let dir = tempdir().unwrap();
        let path = dir.path().join("listen");
        // Defaults enable retention and the emergency-release hook.
        let server = Server::new(&path, None, ServerSettings::default()).unwrap();

        let node = server
            .store()
            .new_node(Xid::new(1).unwrap(), 0)
            .unwrap()
            .into_tree_node();
        server.history().insert_single(&node.as_chain());
        drop(node);

        let history = Arc::downgrade(server.history());
        let store = Arc::downgrade(server.store());
        assert!(history.strong_count() > 0 && store.strong_count() > 0);

        drop(server);

        assert_eq!(
            history.strong_count(),
            0,
            "History must not be pinned alive by the store's pressure handler"
        );
        assert_eq!(
            store.strong_count(),
            0,
            "the node arena must drop once History releases its lane refs"
        );
    }

    /// A write to a departed peer on the server thread fails with EPIPE,
    /// and the SIGPIPE it raises is held pending rather than delivered.
    /// The write is a `writev`, which no platform sends with
    /// `MSG_NOSIGNAL`.
    #[test]
    fn server_thread_holds_sigpipe() {
        use std::io::{IoSlice, Write};

        spawn_server_thread(|| {
            assert!(SigSet::thread_get_mask().unwrap().contains(Signal::SIGPIPE));

            let (mut server_end, client_end) = std::os::unix::net::UnixStream::pair().unwrap();
            drop(client_end);
            let err = server_end
                .write_vectored(&[IoSlice::new(b"batch")])
                .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);

            #[cfg(target_os = "linux")]
            {
                let mut pending = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
                // SAFETY: sigpending fills the set it is handed, which
                // sigismember then reads.
                let raised = unsafe {
                    assert_eq!(libc::sigpending(pending.as_mut_ptr()), 0);
                    libc::sigismember(pending.as_ptr(), libc::SIGPIPE)
                };
                assert_eq!(raised, 1);
            }
        })
        .join()
        .unwrap();
    }
}
