//! This module implements the server side communication via a single-threaded state machine.
//! The state machine uses non-blocking socket I/O (polling).
//! The caller is expected to manage the thread and ensure that no two threads call run() at the
//! same time.
//! The methods to queue data to be written **are** thread-safe to allow multiple callers on
//! different threads to queue data for write.
//!
//! Server State machine:
//!
//! ```txt
//!                          │
//!                          │START
//!                          │
//!                    ┌─────▼──────┐
//!                    │Disconnected│
//!                    │(No Clients)│◄───┐
//!                    └─────┬──────┘    │
//!                          │Client     │Client connects
//!                          │connect    │from different IP
//!                    ┌─────▼───────┐   │
//!                ┌──►│ Connecting  ├───┘
//! Client connects│   │(1-2 clients)│   ▲
//! from same IP   └───┴─────┬───────┘   │
//!                          │3 clients  │
//!                          │same IP    │
//!                    ┌─────▼─────┐     │Client disconnects
//!                ┌──►│ Connected ├─────┤(read error, read EOF, write error)
//!       Invalid  │   │(3 clients)│     │
//!       Handshake└───┴─────┬─────┘     │
//!                          │Valid      │
//!                          │Handshake  │
//!                    ┌─────▼─────┐     │
//!                    │ Handshook ├─────┘
//!                    │(3 clients)│
//!                    └───────────┘
//! ```
//!
//! Actions when transitioning into states:
//!
//! - Transition to Disconnected State:
//!     - Stop reading from clients
//!     - Stop listening on controller UDP port
//!     - Stop writing to clients
//!     - Disconnects any connected clients
//! - Transition to Connecting State:
//!     - Reset handshake buffer
//!     - Reset read buffers
//!     - Reset write buffers
//! - Transition to Connected State:
//!     - Start reading from the command client (only the one port)
//!     - Start writing to the command client (only the one port, for handshake responses)
//! - Transition to Handshook State:
//!     - Start reading from all clients
//!     - Start writing to all clients
//!     - Start listening on the controller UDP port
//!
//! Actions while in each state:
//! - While in Disconnected State:
//!     - Server accepts any incoming TCP connection
//! - While in Connecting State:
//!     - Server accepts incoming TCP connections from the same IP
//!     - Server rejects incoming TCP connections from different IPs
//! - While in Connected State:
//!     - Server parses any data received on the command port as part of a handshake until  
//!       a complete handshake has been received
//!     - Server responds to complete handshake data with a selected protocol version
//! - While in Handshook State:
//!     - Data received on each port (TCP or UDP) is parsed as a message of the type expected on  
//!       that port
//!     - Data queued to be written to each client will be written

use crate::protocol::{Message, PROTOCOL_INVALID, PROTOCOL_VERSION};
use crate::server_ports::{CommandPort, LogPort, NetTablePort, ServerPort, ServerTcpPort};
use log::{debug, error, info, warn};
use mio::net::{TcpStream};
use mio::{Events, Interest, Poll, Registry, Token, Waker};
use std::collections::VecDeque;
use std::io::{self, IoSlice, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

/// Asynchronous write buffer (thread safe) for server. Buffer is FIFO
/// Used by multiple (server or non-server) threads to queue data to be written later by the server
/// thread (event loop) using an mio Waker
struct WBuffer {
    /// Data waiting to be written
    data: Mutex<VecDeque<u8>>,

    /// Used to wake server event loop to process the buffer
    waker: Waker,
}

impl WBuffer {
    /// Create a new async write buffer with the given `capacity`. The buffer's waker will be
    /// registered to the given mio `registry` using the provided `token` to signal when the buffer
    /// is not empty (meaning it can be read)
    pub fn new(capacity: usize, registry: &Registry, token: Token) -> io::Result<WBuffer> {
        let waker = Waker::new(registry, token)?;
        return Ok(Self {
            data: Mutex::new(VecDeque::with_capacity(capacity)),
            waker: waker,
        });
    }

    /// Queue `data` into the buffer to be written later
    pub fn queue(&self, data: &[u8]) -> io::Result<()> {
        // Lock buffer
        let mut buf = self.data.lock().unwrap();

        // Use waker to indicate data is in a write buffer
        // Do this BEFORE putting data in the buffer since it may error
        // If this errors, queue is considered to have failed. In which case
        // we do not want data in the buffer either
        // Because this occurs while holding the buffer's mutex, this is safe
        // since a reader would need to take the mutex. So any reader woken by the Waker will
        // be able to read the expected data upon mutex release
        self.waker.wake()?;

        // Queue data to be written
        for b in data {
            buf.push_back(*b);
        }

        return Ok(());
    }

    /// Flush data in the buffer to the given tcp `stream`. This will return any error from the tcp
    /// stream's write function. If Ok is returned, the write complted successfully.
    pub fn flush(&self, stream: &mut TcpStream) -> io::Result<usize> {
        // Lock buffer. Since socket I/O is non-blocking, will keep it locked during writes.
        let mut buf = self.data.lock().unwrap();

        // Write until done, would block, or an error occurs
        // Loop is needed because write syscall could be interrupted
        loop {
            // Get internal buffer data as up to 2 contiguous slices
            let (slice1, slice2) = buf.as_slices();

            // write_vectored expects an array of IoSlices
            let io_slices = [IoSlice::new(slice1), IoSlice::new(slice2)];

            // Attempt to write
            match stream.write_vectored(&io_slices) {
                Ok(n) => {
                    // Wrote n bytes. Remove the first n elements from the buffer
                    buf.drain(..n);

                    // If the buffer is not empty, return would block for the caller to handle
                    // Expected that the caller will poll the stream to determine when it becomes
                    // writable again, then call this function again
                    if buf.is_empty() {
                        return Ok(n);
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Write incomplete, would block.",
                        ));
                    }
                }
                Err(e) => {
                    if e.kind() == io::ErrorKind::Interrupted {
                        // Syscall interrupted. Just retry the write
                    } else {
                        // Got an actual error
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Clear the buffer
    pub fn reset(&self) {
        let mut buf = self.data.lock().unwrap();
        buf.clear();
    }
}

/// Server states
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// No client is currently connected to any TCP port
    Disconnected,

    /// A client is connected to at least one TCP port, but not all TCP ports. The count tracks
    /// how many clients are connected so far
    Connecting(usize),

    /// The same client (by IP) is connected to all TCP ports, but handshake has not been completed
    Connected,

    /// The same client (by IP) is connected to all TCP ports and handshake has been completed
    Handshook,
}

/// Tokens to identify what a polled event originates from
struct Tokens;
impl Tokens {
    // Server tokens
    pub const LISTENER_CTRL: Token = Token(0);
    pub const LISTENER_CMD: Token = Token(1);
    pub const LISTENER_NT: Token = Token(2);
    pub const LISTENER_LOG: Token = Token(3);

    // Client tokens
    pub const STREAM_CMD: Token = Token(4);
    pub const STREAM_NT: Token = Token(5);
    pub const STREAM_LOG: Token = Token(6);

    // Write buffer tokens
    pub const WBUF_CMD: Token = Token(7);
    pub const WBUF_NT: Token = Token(8);
    pub const WBUF_LOG: Token = Token(9);
}

type MessageHandler = fn(&mut dyn ServerPort, &State, &Message) -> Option<State>;

/// Server implementation
pub struct Server {
    // Server state
    state: State,
    poll: Poll,
    events: Events,
    client_ip: Option<IpAddr>,

    // Port objects
    // TODO: Controller port
    cmd_port: CommandPort,
    nt_port: NetTablePort,
    log_port: LogPort,
}
impl Server {
    /// Create a new server instance
    /// Arguments:
    /// - ctrl_addr: Address to listen on for controller UDP datagrams
    /// - cmd_addr:  Address to listen on for command TCP connections
    /// - nt_addr:   Address to listen on for net table TCP connections
    /// - log_addr:  Address to listen on for log TCP connections
    pub fn bind(
        ctrl_addr: SocketAddr,
        cmd_addr: SocketAddr,
        nt_addr: SocketAddr,
        log_addr: SocketAddr,
    ) -> io::Result<Self> {
        let poll = Poll::new()?;
        // TODO: Controller port
        let port_cmd = CommandPort::bind(
            "command",
            cmd_addr,
            poll.registry(),
            Tokens::LISTENER_CMD,
            Tokens::STREAM_CMD,
        )?;
        let port_nt = NetTablePort::bind(
            "net table",
            nt_addr,
            poll.registry(),
            Tokens::LISTENER_NT,
            Tokens::STREAM_NT,
        )?;
        let port_log = LogPort::bind(
            "log",
            log_addr,
            poll.registry(),
            Tokens::LISTENER_LOG,
            Tokens::STREAM_LOG,
        )?;
        // let wbuffer_cmd = WBuffer::new(64,   poll.registry(), Tokens::WBUF_CMD)?;
        // let wbuffer_nt  = WBuffer::new(1042, poll.registry(), Tokens::WBUF_NT)?;
        // let wbuffer_log = WBuffer::new(8192, poll.registry(), Tokens::WBUF_LOG)?;
        return Ok(Self {
            state: State::Disconnected,
            poll: poll,
            events: Events::with_capacity(16),
            client_ip: None,
            cmd_port: port_cmd,
            nt_port: port_nt,
            log_port: port_log,
        });
    }

    /// Get the IP address of the current client
    /// If a client is not fully connected with a completed handshake, None is returned
    pub fn client_ip(&self) -> Option<IpAddr> {
        // TODO: rewrite this
        match self.state {
            State::Connected => return self.client_ip,
            _ => return None,
        }
    }

    /// Run server event loop. This function **WILL** return. You must call it repeatedly.
    /// If an error is returned, the server may not function properly anymore
    /// The provided duration is the maximum amount of time to wait for events. The function may
    /// take a bit longer to return as it may handle events too. But the duration ensures that the
    /// function will return to allow proper thread shutdown when needed
    pub fn run(&mut self, duration: Option<Duration>) -> io::Result<()> {
        // Poll for events
        if let Err(e) = self.poll.poll(&mut self.events, duration) {
            match e.kind() {
                io::ErrorKind::WouldBlock
                | io::ErrorKind::Interrupted
                | io::ErrorKind::TimedOut => {
                    return Ok(());
                }
                _ => return Err(e),
            }
        }

        // Take the events loop from self (so self can be mutable when invoking other functions)
        let events = std::mem::replace(&mut self.events, Events::with_capacity(0));

        // Process each event
        let res = self.handle_events(&events);

        // Restore events before returning
        self.events = events;
        return res;
    }

    // =============================================================================================
    // Event handling
    // =============================================================================================

    fn handle_events(&mut self, events: &Events) -> io::Result<()> {
        for event in events {
            // Loop over possible interests because the same event could have both flags set
            // (depends on underlying OS with mio library how that works)
            // And the server may need to change state between them. So functionally treat them as
            // if they were two seperate events
            for interest in [Interest::READABLE, Interest::WRITABLE] {
                // Skip interests this event is not for
                if interest == Interest::READABLE && !event.is_readable() {
                    continue;
                }
                if interest == Interest::WRITABLE && !event.is_writable() {
                    continue;
                }

                // Handle this event/interest combo
                let client_ip = self.client_ip();
                let new_state = match event.token() {
                    Tokens::LISTENER_CMD => {
                        Self::do_accept(&mut self.cmd_port, self.state, client_ip)
                    }
                    Tokens::LISTENER_NT => {
                        Self::do_accept(&mut self.nt_port, self.state, client_ip)
                    }
                    Tokens::LISTENER_LOG => {
                        Self::do_accept(&mut self.log_port, self.state, client_ip)
                    }
                    Tokens::STREAM_CMD if interest == Interest::READABLE => {
                        Self::do_read(&mut self.cmd_port, &self.state, Self::handle_cmd_message)
                    }
                    Tokens::STREAM_CMD if interest == Interest::WRITABLE => {
                        // TODO: Implement write
                        None
                    }
                    Tokens::STREAM_NT if interest == Interest::READABLE => {
                        Self::do_read(&mut self.nt_port, &self.state, Self::handle_nt_message)
                    }
                    Tokens::STREAM_NT if interest == Interest::WRITABLE => {
                        // TODO: Implement write
                        None
                    }
                    Tokens::STREAM_LOG if interest == Interest::WRITABLE => {
                        // TODO: Implement write
                        None
                    }
                    Tokens::WBUF_CMD => {
                        // TODO: Implement write
                        None
                    }
                    Tokens::WBUF_NT => {
                        // TODO: Implement write
                        None
                    }
                    Tokens::WBUF_LOG => {
                        // TODO: Implement write
                        None
                    }
                    _ => {
                        error!("Invalid token encountered");
                        None
                    }
                };

                // Change the server state if needed
                if let Some(ns) = new_state {
                    self.change_state(ns);
                }
            }
        }
        return Ok(());
    }

    /// Accept clients on a specific port and handle accepted/rejected connections. Returns the new
    /// server state if it should transition, else returns None
    fn do_accept(
        port: &mut impl ServerTcpPort,
        state: State,
        client_ip: Option<IpAddr>,
    ) -> Option<State> {
        match port.accept_client() {
            Ok((accepted_ip, rejected_ips)) => {
                match state {
                    State::Disconnected | State::Connecting(_) => {
                        // If either:
                        //   1. Multiple clients were accepted and some were then rejected or
                        //   2. An accepted client is from a different IP than the client previously
                        //      accepted on a different port
                        // Then drop all connections by sending the server into the disconected state
                        if rejected_ips.len() > 0
                            || accepted_ip.is_some_and(|a| client_ip.is_some_and(|c| a != c))
                        {
                            warn!(
                                "Multiple clients attempted to connect to the server. Dropping all."
                            );
                            return Some(State::Disconnected);
                        }

                        // Otherwise, trigger a state change based on how many connections the server now
                        // has
                        match state {
                            State::Disconnected => return Some(State::Connecting(1)),
                            State::Connecting(2) => return Some(State::Connected),
                            State::Connecting(n) => return Some(State::Connecting(n + 1)),
                            _ => unreachable!("Cannot get here. See outter match arm."),
                        }
                    }
                    State::Connected | State::Handshook => {
                        // Already have an estableished client
                        warn!("A different client tried to connect. It was dropped.");
                        return None;
                    }
                }
            }
            Err(e) => {
                // Error during accept. Assume client closed before server accepted and do not
                // trigger any state change.
                debug!("Got IoError({:?}) while accepting connection", e.kind());
                return None;
            }
        }
    }

    /// Read and handle messages from the given client
    fn do_read(
        port: &mut impl ServerTcpPort,
        state: &State,
        handler: MessageHandler,
    ) -> Option<State> {
        let mut new_state: Option<State> = None;
        // Loop until there is no message. This is to ensure that mio event is fully drained
        // otherwise it may not fire again
        loop {
            match port.read() {
                Ok(Message::NoMessage) => break,
                Ok(m) => new_state = handler(port, state, &m),
                Err(_) => {
                    // NOTE: Debug message here because the port's read() function should have
                    // already logged a more detailed error message
                    debug!("Reading {} port failed. Connection lost.", port.name());
                    new_state = Some(State::Disconnected);
                }
            }
        }
        return new_state;
    }

    // =============================================================================================
    // Reading from clients
    // =============================================================================================

    fn handle_cmd_message(
        port: &mut dyn ServerPort,
        state: &State,
        msg: &Message,
    ) -> Option<State> {
        match (state, msg) {
            (State::Handshook, Message::Command(cmd)) => {
                // TODO: Implement command handler callbacks
                return None;
            }
            (State::Handshook, _) => {
                error!("BUG: Got unexpected message type in handshook state");
                return None;
            }
            (State::Connected, Message::Handshake(remote_versions)) => {
                // Respond to handshake
                debug!("Client versions: {:?}", remote_versions);
                let version = if remote_versions.contains(&PROTOCOL_VERSION) {
                    debug!("Server selected version: {}", PROTOCOL_VERSION);
                    PROTOCOL_VERSION
                } else {
                    warn!("Client sent unsupported versions during handshaking.");
                    PROTOCOL_INVALID
                };
                // TODO: Write Message::Handshake(vec![version])
                if version != PROTOCOL_INVALID {
                    // Only transition state after successful handsake for two reasons
                    // 1. Avoids trying to respond to improper messages
                    // 2. If the client wanted to retry handsahking with a different fallback set of
                    //    versions that would be legal
                    return Some(State::Handshook);
                }
                return None;
            }
            (State::Connected, _) => {
                error!("BUG: Got unexpected message type in connected state");
                return None;
            }
            _ => {
                error!("BUG: Server tried to read command port in illegal state");
                return None;
            }
        }
    }

    fn handle_nt_message(port: &mut dyn ServerPort, state: &State, msg: &Message) -> Option<State> {
        // TODO
        return None;
    }

    // =============================================================================================
    // State transitions
    // =============================================================================================

    fn change_state(&mut self, new_state: State) {
        match new_state {
            State::Disconnected => {
                debug!("Starting transition to Disconnected state.");
                self.cmd_port.drop_client(Some(self.poll.registry()));
                self.nt_port.drop_client(Some(self.poll.registry()));
                self.log_port.drop_client(Some(self.poll.registry()));
                debug!("Server in Disconnected state.");
            }
            State::Connecting(1) => {
                // Transition to Connecting(1) is the actual transition into connecting
                debug!("Starting transition to Connecting(1) state.");
                self.cmd_port.reset_read_state();
                self.nt_port.reset_read_state();
                self.log_port.reset_read_state();
                // TODO: Reset write states
                debug!("Server in Connecting(1) state");
            }
            State::Connecting(n) => {
                // Other changes to Connecting(n) are just tracking number of connections and are
                // not really treated as state changes
                debug!("Starting transition to Connecting({}) state.", n);
                debug!("Server in Connecting({}) state", n);
            }
            State::Connected => {
                debug!("Starting transition to Connected state.");
                self.cmd_port
                    .poll_client(&self.poll.registry(), Some(Interest::READABLE));
                info!("Client connected. Waiting for handshake");
            }
            State::Handshook => {
                debug!("Starting transition to Handshook state.");
                info!("Handshake with client completed.");
                self.cmd_port
                    .poll_client(&self.poll.registry(), Some(Interest::READABLE));
                self.nt_port
                    .poll_client(&self.poll.registry(), Some(Interest::READABLE));
                // NOTE: No need to poll log port as it is only used to write from server to client
                // TODO: Start polling UDP port
                debug!("Server in Handshook state");
            }
        }
        self.state = new_state;
    }
}
