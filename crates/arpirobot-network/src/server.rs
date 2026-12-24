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
use crate::server_ports::{
    CommandPort, ControllerPort, LogPort, NetTablePort, ServerPort, ServerTcpPort, ServerUdpPort,
};
use crate::{Command, LogEntry, NtPair};
use log::{debug, error, info, warn};
use mio::{Events, Interest, Poll, Registry, Token};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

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
    pub const LISTENER_CTRLR: Token = Token(0);
    pub const LISTENER_CMD: Token = Token(1);
    pub const LISTENER_NT: Token = Token(2);
    pub const LISTENER_LOG: Token = Token(3);

    // Client tokens
    pub const STREAM_CMD: Token = Token(4);
    pub const STREAM_NT: Token = Token(5);
    pub const STREAM_LOG: Token = Token(6);

    // Write buffer tokens
    pub const WBUF_CTRLR: Token = Token(7);
    pub const WBUF_CMD: Token = Token(8);
    pub const WBUF_NT: Token = Token(9);
    pub const WBUF_LOG: Token = Token(10);
}

type CommandCallback = Box<dyn FnMut(&Command)>;
type NtCallback = Box<dyn FnMut(&NtPair)>;

/// Callbacks
struct Callbacks {
    cmd_callback: Option<CommandCallback>,
    nt_callback: Option<NtCallback>,
}

type MessageHandler = fn(&mut dyn ServerPort, &State, &mut Callbacks, &Message) -> Option<State>;

/// Server implementation
pub struct Server {
    // Server state
    state: State,
    poll: Poll,
    events: Events,

    // Port objects
    ctrlr_port: ControllerPort,
    cmd_port: CommandPort,
    nt_port: NetTablePort,
    log_port: LogPort,

    // Callbacks for received messages (called on thread calling Server's run function)
    callbacks: Callbacks,
}
impl Server {
    /// Create a new server instance
    /// Arguments:
    /// - ctrlr_addr: Address to listen on for controller UDP datagrams
    /// - cmd_addr:  Address to listen on for command TCP connections
    /// - nt_addr:   Address to listen on for net table TCP connections
    /// - log_addr:  Address to listen on for log TCP connections
    pub fn bind(
        ctrlr_addr: SocketAddr,
        cmd_addr: SocketAddr,
        nt_addr: SocketAddr,
        log_addr: SocketAddr,
    ) -> io::Result<Self> {
        let poll = Poll::new()?;
        let port_ctrlr = ControllerPort::bind(
            "controller",
            ctrlr_addr,
            poll.registry(),
            Tokens::LISTENER_CTRLR,
            Tokens::WBUF_CTRLR,
        )?;
        let port_cmd = CommandPort::bind(
            "command",
            cmd_addr,
            poll.registry(),
            Tokens::LISTENER_CMD,
            Tokens::STREAM_CMD,
            Tokens::WBUF_CMD,
        )?;
        let port_nt = NetTablePort::bind(
            "net table",
            nt_addr,
            poll.registry(),
            Tokens::LISTENER_NT,
            Tokens::STREAM_NT,
            Tokens::WBUF_NT,
        )?;
        let port_log = LogPort::bind(
            "log",
            log_addr,
            poll.registry(),
            Tokens::LISTENER_LOG,
            Tokens::STREAM_LOG,
            Tokens::WBUF_LOG,
        )?;
        // let wbuffer_cmd = WBuffer::new(64,   poll.registry(), Tokens::WBUF_CMD)?;
        // let wbuffer_nt  = WBuffer::new(1042, poll.registry(), Tokens::WBUF_NT)?;
        // let wbuffer_log = WBuffer::new(8192, poll.registry(), Tokens::WBUF_LOG)?;
        return Ok(Self {
            state: State::Disconnected,
            poll: poll,
            events: Events::with_capacity(16),
            ctrlr_port: port_ctrlr,
            cmd_port: port_cmd,
            nt_port: port_nt,
            log_port: port_log,
            callbacks: Callbacks {
                cmd_callback: None,
                nt_callback: None,
            },
        });
    }

    /// Get the IP address of the current client
    /// If a client is not fully connected with a completed handshake, None is returned
    pub fn client_ip(&self) -> Option<IpAddr> {
        match self.state {
            State::Disconnected => {
                return None;
            }
            _ => {
                return self.cmd_port.client_ip().or_else(|| {
                    self.nt_port
                        .client_ip()
                        .or_else(|| self.log_port.client_ip().or_else(|| None))
                });
            }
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

    // TODO: Callback registration for commands and NT entries

    pub fn queue_nt(&mut self, pair: NtPair) {
        match self.nt_port.queue_write(&Message::NtPair(pair)) {
            Err(_) => {
                error!("Failed to queue net table message. Server is probably dead");
            }
            _ => {}
        }
    }

    pub fn queue_log(&mut self, entry: LogEntry) {
        match self.log_port.queue_write(&Message::LogEntry(entry)) {
            Err(_) => {
                error!("Failed to queue log message. Server is probably dead")
            }
            _ => {}
        }
    }

    // =============================================================================================
    // Event handling
    // =============================================================================================

    fn handle_events(&mut self, events: &Events) -> io::Result<()> {
        for event in events {
            // Loop over possible interests because the same event could have both flags set
            // (depends on underlying OS with mio library how that works)
            // And the server may need to change state between them. So functionally treat them as
            // if they were two separate events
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
                    Tokens::STREAM_CMD if interest == Interest::READABLE => Self::do_read(
                        &mut self.cmd_port,
                        &self.state,
                        &mut self.callbacks,
                        Self::handle_cmd_message,
                    ),
                    Tokens::STREAM_CMD if interest == Interest::WRITABLE => {
                        Self::do_write(&mut self.cmd_port, &self.state, self.poll.registry())
                    }
                    Tokens::STREAM_NT if interest == Interest::READABLE => Self::do_read(
                        &mut self.nt_port,
                        &self.state,
                        &mut self.callbacks,
                        Self::handle_nt_message,
                    ),
                    Tokens::STREAM_NT if interest == Interest::WRITABLE => {
                        Self::do_write(&mut self.nt_port, &self.state, self.poll.registry())
                    }
                    Tokens::STREAM_LOG if interest == Interest::WRITABLE => {
                        Self::do_write(&mut self.log_port, &self.state, self.poll.registry())
                    }
                    Tokens::WBUF_CMD => {
                        Self::do_write(&mut self.cmd_port, &self.state, self.poll.registry())
                    }
                    Tokens::WBUF_NT => {
                        Self::do_write(&mut self.nt_port, &self.state, self.poll.registry())
                    }
                    Tokens::WBUF_LOG => {
                        Self::do_write(&mut self.log_port, &self.state, self.poll.registry())
                    }
                    _ => {
                        error!("BUG: Invalid token/interest pair encountered");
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

    // Helper to wrap port poll settings with error handling
    fn poll(port: &mut impl ServerPort, registry: &Registry, interest: Option<Interest>) {
        match port.poll(registry, interest) {
            Ok(_) => {}
            Err(_) => {
                error!(
                    "Failed to register polling on {} port. Server is probably dead.",
                    port.name()
                );
            }
        }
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
        port: &mut impl ServerPort,
        state: &State,
        callbacks: &mut Callbacks,
        handler: MessageHandler,
    ) -> Option<State> {
        let mut new_state: Option<State> = None;
        // Loop until there is no message. This is to ensure that mio event is fully drained
        // otherwise it may not fire again
        loop {
            match port.read() {
                Ok(m) => new_state = handler(port, state, callbacks, &m),
                Err(e) => {
                    if e.kind() == io::ErrorKind::WouldBlock {
                        break;
                    } else {
                        // NOTE: Debug message here because the port's read() function should have
                        // already logged a more detailed error message
                        debug!("Reading {} port failed. Connection lost.", port.name());
                        new_state = Some(State::Disconnected);
                    }
                }
            }
        }
        return new_state;
    }

    fn do_write(
        port: &mut impl ServerTcpPort,
        state: &State,
        registry: &Registry,
    ) -> Option<State> {
        match state {
            State::Connected | State::Handshook => {
                Self::poll(port, registry, Some(Interest::READABLE));
                match port.flush_writes() {
                    Ok(_) => return None,
                    Err(e) => {
                        if e.kind() == io::ErrorKind::WouldBlock {
                            Self::poll(
                                port,
                                registry,
                                Some(Interest::READABLE | Interest::WRITABLE),
                            );
                            return None;
                        } else {
                            error!("Writing {} port failed. Connection lost.", port.name());
                            return Some(State::Disconnected);
                        }
                    }
                }
            }
            _ => {
                error!("BUG: Tried to write in invalid server state. Server is probably dead.");
                return None;
            }
        }
    }

    // =============================================================================================
    // Reading from clients
    // =============================================================================================

    fn handle_cmd_message(
        port: &mut dyn ServerPort,
        state: &State,
        callbacks: &mut Callbacks,
        msg: &Message,
    ) -> Option<State> {
        match (state, msg) {
            (State::Handshook, Message::Command(cmd)) => {
                if let Some(c) = &mut callbacks.cmd_callback {
                    c(cmd);
                }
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
                match port.queue_write(&Message::Handshake(vec![version])) {
                    Err(_) => {
                        error!("Queue write on command port failed. Server is probably dead.");
                    }
                    _ => {}
                }
                if version != PROTOCOL_INVALID {
                    // Only transition state after successful handshake for two reasons
                    // 1. Avoids trying to respond to improper messages
                    // 2. If the client wanted to retry handshaking with a different fallback set of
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

    fn handle_nt_message(
        port: &mut dyn ServerPort,
        state: &State,
        callbacks: &mut Callbacks,
        msg: &Message,
    ) -> Option<State> {
        match (state, msg) {
            (State::Handshook, Message::NtPair(pair)) => {
                if let Some(c) = &mut callbacks.nt_callback {
                    c(pair);
                }
                return None;
            }
            (State::Handshook, _) => {
                error!("BUG: Got unexpected message type in handshook state");
                return None;
            }
            _ => {
                error!("BUG: Server tried to read net table port in illegal state");
                return None;
            }
        }
    }

    // =============================================================================================
    // State transitions
    // =============================================================================================

    fn change_state(&mut self, new_state: State) {
        match new_state {
            State::Disconnected => {
                debug!("Starting transition to Disconnected state.");
                self.ctrlr_port.disconnect();
                self.cmd_port.drop_client(Some(self.poll.registry()));
                self.nt_port.drop_client(Some(self.poll.registry()));
                self.log_port.drop_client(Some(self.poll.registry()));
                debug!("Server in Disconnected state.");
            }
            State::Connecting(1) => {
                // Transition to Connecting(1) is the actual transition into connecting
                debug!("Starting transition to Connecting(1) state.");
                self.cmd_port.reset_read_state();
                self.cmd_port.reset_write_state();
                self.nt_port.reset_read_state();
                self.nt_port.reset_write_state();
                self.log_port.reset_read_state();
                self.log_port.reset_write_state();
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
                Self::poll(
                    &mut self.cmd_port,
                    &self.poll.registry(),
                    Some(Interest::READABLE),
                );
                info!("Client connected. Waiting for handshake");
            }
            State::Handshook => {
                debug!("Starting transition to Handshook state.");
                info!("Handshake with client completed.");
                if let Some(cip) = self.client_ip() {
                    self.ctrlr_port.connect_partial(&cip);
                } else {
                    error!("BUG: Missing client IP when transitioning into handshook state. Server is probably dead.");
                }
                Self::poll(
                    &mut self.ctrlr_port,
                    self.poll.registry(),
                    Some(Interest::READABLE),
                );
                Self::poll(
                    &mut self.cmd_port,
                    &self.poll.registry(),
                    Some(Interest::READABLE),
                );
                Self::poll(
                    &mut self.nt_port,
                    &self.poll.registry(),
                    Some(Interest::READABLE),
                );
                // NOTE: No need to poll log port as it is only used to write from server to client
                debug!("Server in Handshook state");
            }
        }
        self.state = new_state;
    }
}
