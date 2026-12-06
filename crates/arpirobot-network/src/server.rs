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





use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token, Waker};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::io::{self, IoSlice, Write};
use std::io::Read;
use std::time::Duration;
use std::sync::{Mutex};
use log::{warn, error, info, debug};

use crate::protocol::{HandshakeParser, HandshakeGenerator};

/// Errors returned from [`ServerTcpPort::accept_stream`]
enum AcceptStreamError {
    IoError(io::Error),
    AlreadyConnectedError(IpAddr),
}

/// Instance of one TCP port on the server
/// 
/// Contains both the listener (TCP server) and connected stream (TCP client).
/// Has various functions to perform actions (usually in response to polled events)
struct ServerTcpPort {
    /// TCP server instance
    listener: TcpListener,
    
    /// Are events registered for polling the client
    stream_registered: bool,

    /// The single connected client we care about currently
    stream: Option<TcpStream>,

    /// Human readable port name
    name: String,
}

impl ServerTcpPort {
    /// Create the port binding the listener to a specific address
    pub fn bind_listener(addr: SocketAddr, registry: &Registry, listener_token: Token, name: &str) -> io::Result<Self> {
        let mut listener = TcpListener::bind(addr)?;
        registry.register(&mut listener, listener_token, Interest::READABLE)?;
        return Ok(Self{
            listener: listener,
            stream_registered: false,
            stream: None,
            name: name.to_string(),
        });
    }
    
    /// Accept an incomming connection. If not already connected, the client will be stored. If a
    /// client is already connected, the new client will be dropped
    /// If a new client is accepted, it's IP address will be returned
    /// If a second client is accepted and dropped, an error with
    /// [`AlreadyConnectedError`](AcceptStreamError::AlreadyConnectedError). 
    /// Other IO errors come from [`TcpListener::accept`]
    pub fn accept_stream(&mut self) -> Result<IpAddr, AcceptStreamError> {
        match self.listener.accept() {
            Ok((s, a)) => {
                debug!("Accepted connection on {} server", self.name);
                match &self.stream {
                    Some(_) => {
                        // Drop the second client, but tell the caller what IP it tried to connect
                        // from so the caller can decide if it should do anything else (eg
                        // disconnect current clients across other ports)
                        let ret = Err(AcceptStreamError::AlreadyConnectedError(a.ip())); 
                        drop(s);
                        return ret;
                    },
                    None => {
                        self.stream = Some(s);
                        return Ok(a.ip());
                    }
                }
            },
            Err(e) => {
                return Err(AcceptStreamError::IoError(e));
            }
        }
    }
    
    /// Stop polling for events on the connected stream using the given `registry`. This will
    /// clear any events previously being polled for without disconnecting the stream
    pub fn poll_stream_none(&mut self, registry: &Registry) -> io::Result<()> {
        if self.stream_registered {
            self.stream_registered = false;
            let Some(s) = &mut self.stream else {
                // No client. Register didn't fail. Just is a no-op
                return Ok(());
            };
            return registry.deregister(s);
        }
        return Ok(());
    }

    /// Start polling only for readable events on the connected stream
    pub fn poll_stream_read(&mut self, registry: &Registry, token: Token) -> io::Result<()> {
        self.stream_registered = true;
        let Some(s) = &mut self.stream else {
            // No client. Register didn't fail. Just is a no-op
            return Ok(());
        };
        return registry.register(s, token, Interest::READABLE);
    }

    /// Start polling for readable and writable events on the connectd stream
    pub fn poll_stream_readwrite(&mut self, registry: &Registry, token: Token) -> io::Result<()> {
        self.stream_registered = true;
        let Some(s) = &mut self.stream else {
            // No client. Register didn't fail. Just is a no-op
            return Ok(());
        };
        return registry.register(s, token, Interest::READABLE | Interest::WRITABLE);
    }
    
    /// Disconnect the connected client (if any). This function will automatically deregister any
    /// events being polled if polling was previously setup. The provided `registry` must be the
    /// registry previously used to register events
    /// This function will return `Ok(())` unless deregistering event polling fails. Even if this
    /// function fails to deregister polling, the stream is still dropped.
    pub fn drop_stream(&mut self, registry: &Registry) -> io::Result<()> {
        let r = self.poll_stream_none(registry);
        drop(self.stream.take());
        debug!("Dropped connection on {} server", self.name);
        return r;
    }
    
    /// Read from the connected stream
    pub fn read_from_stream(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.stream {
            Some(stream) => {
                return stream.read(buf);
            },
            None => {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "No client is connected"));
            }
        }
    }

    /// Write to the connected stream
    pub fn write_to_stream(&mut self, data: &[u8]) -> io::Result<usize> {
        match &mut self.stream {
            Some(stream) => {
                return stream.write(data);
            },
            None => {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "No client is connected"));
            }
        }
    }
}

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
            waker: waker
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
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, "Write incomplete, would block."))
                    }
                },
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
#[derive(Clone, Copy)] 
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
    pub const LISTENER_NT:  Token = Token(2);
    pub const LISTENER_LOG: Token = Token(3);

    // Client tokens
    pub const STREAM_CMD: Token = Token(4);
    pub const STREAM_NT:  Token = Token(5);
    pub const STREAM_LOG: Token = Token(6);
    
    // Write buffer tokens
    pub const WBUF_CMD: Token = Token(7);
    pub const WBUF_NT:  Token = Token(8);
    pub const WBUF_LOG: Token = Token(9);
}

/// Server ports
struct Ports { 
    // TODO: Controller UDP port
    cmd: ServerTcpPort,
    nt:  ServerTcpPort,
    log: ServerTcpPort
}

/// Parsers for read data on each port
struct Parsers {
    handshake: HandshakeParser,
    // TODO: NT parser
}

/// Buffers for data waiting to be written to each port
struct ServerWBuffers {
    // TODO: Controller buffer
    cmd: WBuffer,
    nt:  WBuffer,
    log: WBuffer,
}

// Server implementation
pub struct Server {
    // Server state
    state: State,
    poll: Poll,
    events: Events,
    client_ip: Option<IpAddr>,
    
    // Port objects
    ports: Ports,

    // Data parsers for read data
    parsers: Parsers,

    // Write buffers
    wbuffers: ServerWBuffers
}

impl Server {
    /// Create a new server instance
    /// Arguments:
    /// - ctrl_addr: Address to listen on for controller UDP datagrams
    /// - cmd_addr:  Address to listen on for command TCP connections
    /// - nt_addr:   Address to listen on for net table TCP connections
    /// - log_addr:  Address to listen on for log TCP connections
    pub fn bind(ctrl_addr: SocketAddr, cmd_addr: SocketAddr, nt_addr: SocketAddr, log_addr: SocketAddr) -> io::Result<Self> {
        let poll        = Poll::new()?;
        let port_cmd    = ServerTcpPort::bind_listener(
            cmd_addr, 
            poll.registry(), 
            Tokens::LISTENER_CMD,
            "command"
        )?;
        let port_nt     = ServerTcpPort::bind_listener(
            nt_addr,
            poll.registry(),
            Tokens::LISTENER_NT,
            "net table"
        )?;
        let port_log    = ServerTcpPort::bind_listener(
            log_addr,
            poll.registry(),
            Tokens::LISTENER_LOG,
            "log"
        )?;
        let wbuffer_cmd = WBuffer::new(64,   poll.registry(), Tokens::WBUF_CMD)?;
        let wbuffer_nt  = WBuffer::new(1042, poll.registry(), Tokens::WBUF_NT)?;
        let wbuffer_log = WBuffer::new(8192, poll.registry(), Tokens::WBUF_LOG)?;
        return Ok(Self {
            state: State::Disconnected,
            poll: poll,
            events: Events::with_capacity(16),
            client_ip: None,
            ports: Ports {
                cmd: port_cmd,
                nt:  port_nt,
                log: port_log,
            },
            parsers: Parsers {
                handshake: HandshakeParser::new(), 
            },
            wbuffers: ServerWBuffers {
                cmd: wbuffer_cmd,
                nt:  wbuffer_nt,
                log: wbuffer_log,
            },
        });
    }
    
    /// Get the IP address of the current client
    /// If a client is not fully connected with a completed handshake, None is returned
    pub fn client_ip(&self) -> Option<IpAddr> {
        match self.state {
            State::Connected => return self.client_ip,
            _ => return None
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
            match e.kind(){
                io::ErrorKind::WouldBlock |
                io::ErrorKind::Interrupted | 
                io::ErrorKind::TimedOut => {
                    return Ok(());
                },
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
            let token = event.token();
            let mut new_state = self.state;
            match token {
                Tokens::LISTENER_CMD => {
                    new_state = Self::handle_incoming_connections(&mut self.ports.cmd, self.state, self.client_ip);
                }
                Tokens::LISTENER_NT => {
                    new_state = Self::handle_incoming_connections(&mut self.ports.nt, self.state, self.client_ip);
                }
                Tokens::LISTENER_LOG => {
                    new_state = Self::handle_incoming_connections(&mut self.ports.log, self.state, self.client_ip);
                }
                Tokens::STREAM_CMD => {
                    // TODO
                },
                Tokens::STREAM_NT => {
                    // TODO
                },
                Tokens::STREAM_LOG => {
                    // TODO
                },
                Tokens::WBUF_CMD => {
                    // TODO
                }
                Tokens::WBUF_NT => {
                    // TODO
                }
                Tokens::WBUF_LOG => {
                    // TODO
                }
                _ => error!("Invalid token encountered"),
            }
            self.change_state(new_state);
        }
        return Ok(());
    }

    /// Handle incoming connections on a given port and return the state the server should
    /// transition to. Connections will be handled according to the overall server's current `state`
    /// and the `client_ip` of any previously established client if given
    fn handle_incoming_connections(port: &mut ServerTcpPort, state: State, client_ip: Option<IpAddr>) -> State {
        let mut new_state = state;
        loop {
            match port.accept_stream() {
                Ok(new_ip) => {
                    // A connection was successfully accepted. This port now has a stream
                    match state {
                        State::Disconnected => new_state = State::Connecting(1), 
                        State::Connecting(client_count) => {
                            match client_ip {
                                Some(cip) => {
                                    if cip == new_ip {
                                        // If all clients are now connected, change to Connected
                                        // state. Otherwise increment the counter tracking clients
                                        let new_count = client_count + 1;
                                        if new_count == 3 {
                                            new_state = State::Connected;
                                        } else {
                                            new_state = State::Connecting(new_count);
                                        }
                                    }else {
                                        // If the new connection is from a different IP, drop all
                                        warn!("Multiple clients attempted to connect.");
                                        new_state = State::Disconnected;
                                    }
                                },
                                None => {
                                    error!("No client_ip while accepting a subsequent connection on {} port. This is a BUG!", port.name);
                                    new_state = State::Disconnected;
                                }
                            }
                        }
                        _ => {
                            // If we get here in any other state, we somehow ended up in the
                            // Connected or Handsook states, but didn't already have a stream
                            // on this port. That should not be possible
                            error!("Client was lost unexpectedly on {} port. This is a BUG!", port.name);
                            new_state = State::Disconnected;
                        }
                    }
                },
                Err(AcceptStreamError::AlreadyConnectedError(_)) => {
                    // A second client attempted to connect to this port
                    match state {
                        State::Disconnected => {
                            error!("Got a second connection on {} port, but in Disconnected. This is a BUG!", port.name);
                            new_state = State::Disconnected;
                        },
                        State::Connecting(_) => {
                            warn!("Multiple clients attempted to connect.");
                            new_state = State::Disconnected;
                        }
                        _ => {} // In other states, ignore. We already have a fully connected client
                    }
                },
                Err(AcceptStreamError::IoError(e)) => {
                    // Error trying to accept the connection
                    match e.kind() {
                        io::ErrorKind::WouldBlock => break, // Have handled all incoming connections
                        io::ErrorKind::Interrupted => {},   // syscall interrupted. Retry
                        _ => warn!("Failed to accept incoming connection: {}", e),
                    }
                }
            }
        }
        return new_state;
    }

    /// Process a set of polled events
    /*fn handle_events(&mut self, events: &Events) -> io::Result<()> {
        for event in events {
            let token = event.token();
            match token {
                Tokens::LISTENER_CMD | Tokens::LISTENER_NT | Tokens::LISTENER_LOG => {
                    self.handle_incoming_connection(token);
                },
                Tokens::LISTENER_CTRL => {
                    // TODO: Handle UDP data
                },
                Tokens::STREAM_CMD|Tokens::STREAM_NT|Tokens::STREAM_LOG => {
                    // TODO: Check readable vs writable. If writable, handle like WAKER_WRITE
                    self.handle_stream_readable(token);
                },
                Tokens::WBUF_CMD | Tokens::WBUF_NT | Tokens::WBUF_LOG => {
                    // TODO: Handle this by checking all the buffers and attempting writes
                    // TODO: Maybe split into three wakers so we don't have to do three locks?
                }
                _ => error!("Invalid token encountered"),
            }
        }
        return Ok(());
    }*/
   
    /// Handle a TCP stream which has bytes to read
    fn handle_stream_readable(&mut self, token: Token) {
        let mut chunk = [0u8; 1024];
        loop {
            // Borrow inside the loop so borrow checker can understand where the borrow ends each
            // iteration so the do_ functions can be called
            let (opt_stream, handler) : (&mut Option<TcpStream>, fn(&mut Self, &[u8])) = match token {
                Tokens::LISTENER_CMD => (&mut self.client.cmd, Self::handle_cmd_bytes),
                Tokens::LISTENER_NT  => (&mut self.client.nt,  Self::handle_nt_bytes),
                Tokens::LISTENER_LOG => (&mut self.client.log, Self::handle_log_bytes),
                _ => {
                    error!("Invalid token encountered");
                    continue;
                }
            };
            let Some(client) = opt_stream else {
                warn!("Tried to read command client, but it is not connected");
                return;
            };
            match client.read(&mut chunk) {
                Ok(0) => {
                    // Remote side closed cleanly (EOF)
                    info!("Client closed port. Disocnnecting.");
                    self.do_disconnect()
                },
                Ok(n) => {
                    match token {
                        Tokens::LISTENER_CMD => debug!("Read {} bytes on command port", n),
                        Tokens::LISTENER_NT  => debug!("Read {} bytes on NT port", n),
                        Tokens::LISTENER_LOG => debug!("Read {} bytes on log port", n),
                        _ => {}
                    }
                    handler(self, &chunk[0..n])
                },
                Err(e) => {
                    match e.kind() {
                        io::ErrorKind::WouldBlock => break,     // Have handled all data
                        io::ErrorKind::Interrupted => {},       // syscall interrupted. Retry
                        _ => { 
                            // Remote side dropped
                            info!("Client connection lost. Disconnecting.");
                            self.do_disconnect()
                        }
                    }
                }
            }
        }
    }

    // =============================================================================================
    // Reading from clients
    // =============================================================================================

    /// Handle a byte read from the command port during handshaking
    fn handle_cmd_byte_handshake(&mut self, b: &u8) {
        // The first thing send on the command port is handshake data. Until handshaking
        // completes, each byte is assumed to be part of the handshake.
        match self.parsers.handshake.parse(b) {
            Some(remote_versions) => {
                // Generate handshake response
                let mut response: [u8; 8] = [0u8; 8];
                debug!("Client versions: {:?}", remote_versions);
                let version = HandshakeGenerator::select_from_remote_versions(remote_versions);
                debug!("Server selected version: {}", version);
                let Ok(size) = HandshakeGenerator::for_single_version(&mut response, version) else {
                    error!("Failed to reply to client's handshake. Disconnecting");
                    self.do_disconnect();
                    return;
                };

                // Reset the handshake parser now. It would be legal for a client
                // to receive an invalid handshake (PROTOCOL_INVALID response)
                // And for that client to then attempt to handshake again. The server
                // will not disconnect clients upon a failed handshake. It waits for the
                // client to disconnect or to retry the handshake
                self.parsers.handshake.reset();
                
                // Send handsake to the client
                self.queue_raw_cmd_write(&response[0..size]).ok();

                // If the server selected a protocol version, valid handshake complete
                if size != HandshakeGenerator::size_for_num_versions(0){
                    self.do_handshook();
                } else {
                    warn!("Client sent invalid versions during handshaking.");
                }
            },
            None => { /* Not done parsing handshake yet */ } 
        }
    }

    /// Handle a byte read from the command port after handshaking
    fn handle_cmd_byte_normal(&mut self, b: &u8) {
        // TODO: Parse
    }

    /// Handle bytes read from the command port
    fn handle_cmd_bytes(&mut self, data: &[u8]) {
        // NOTE: for loop is **outside** the state check since the handshake could complete
        //       in the middle of `data`'s bytes, changing server state
        for b in data {
            match self.state {
                State::Connected => self.handle_cmd_byte_handshake(b),
                State::Handshook => self.handle_cmd_byte_normal(b),
                _ => { /* Shouldn't ever get here */ }
            }
        }
    }

    /// Handle bytes read from the net table port
    fn handle_nt_bytes(&mut self, data: &[u8]) {
        // TODO: Parse 
    }

    /// Handle bytes read from the log port
    fn handle_log_bytes(&mut self, _: &[u8]) {
        // The client (DS) should never send data to the server (robot) on the log port
        // Log message are only sent from robot (server) to client (DS)
        warn!("Data received on log port, client is misbehaving!");
    }


    // =============================================================================================
    // Writing to clients
    // =============================================================================================

    /// Queue a complete message for write. This function **is** thread safe.
    /// Parameters:
    ///     data: Complete message. Must be complete or thread safety issues can occur mixing up
    ///           messages
    fn queue_raw_cmd_write(&self, data: &[u8]) -> io::Result<()> {
        match self.state {
            State::Connected|State::Handshook => {
                // Queue data to be written
                // NOTE: Implemented in Connected state even though it is not expected to be written
                // here since writes to command port are not actually disabled by server in
                // connected state. Just not used
                return self.wbuffer.cmd.queue(data);
            }
            _ => {
                // We should never get here. The only thing written over the command port is the
                // handshake response written by the server
                warn!("Attempted write to command port in an invalid server state!");
                return Err(io::Error::new(io::ErrorKind::NotConnected, 
                            "Command port is not ready to write"));
            }
        }
    }

    // TODO public functions to queue data on net table and log ports


    // =============================================================================================
    // State transitions
    // =============================================================================================

    /// Transition to State::Disconnected
    fn do_disconnect(&mut self) {
        debug!("Starting transition to Disconnected state.");

        // Stop polling clients before dropping the stream objects
        match self.state{
            State::Connected => {
                // When transitioning into connected state, the server will poll only on the command
                // port so it can process handshakes
                if let Some(client_cmd) = &mut self.client.cmd {
                    self.poll.registry().deregister(client_cmd).ok();
                }
            },
            State::Handshook => {
                // When transitioning into handshook state, the server will start polling all
                // clients and the UDP controller port
                if let Some(client_cmd) = &mut self.client.cmd {
                    self.poll.registry().deregister(client_cmd).ok();
                }
                if let Some(client_nt)  = &mut self.client.nt{
                    self.poll.registry().deregister(client_nt).ok();
                }
                if let Some(client_log) = &mut self.client.log {
                    self.poll.registry().deregister(client_log).ok();
                }
                // TODO: Controller port?
            },
            _ => {
                // deregister on something that was never registered results in undefined behavior
            }
        }

        // Disconnect any clients still connected
        drop(self.client.cmd.take());
        drop(self.client.nt.take());
        drop(self.client.log.take());
        self.client.ip = None;

        // State change
        debug!("Server in Disconnected state.");
        self.state = State::Disconnected;
    }

    /// Transition to State::Connecting
    fn do_connecting(&mut self){
        debug!("Starting transition to Connecting state.");

        if self.client.ip.is_none(){
            error!("Client IP was unset during transition to connecting state");
            self.do_disconnect();
        }

        // Since the first port to connect could be the command port, make sure the handshake
        // parser is clean and ready for reuse before entering this state
        self.parsers.handshake.reset();

        // Clear write buffers when a new client starts connecting to ensure previously in-flight
        // data will not be sent.
        self.wbuffer.cmd.reset();
        self.wbuffer.nt.reset();
        self.wbuffer.log.reset();

        // TODO: Clear read buffers (parsers)
        
        // Do state change
        debug!("Server in Connecting state");
        self.state = State::Connecting;  
    }

    /// Transition to State::Connected
    fn do_connected(&mut self) {
        debug!("Starting transition to Connected state.");
        
        // Start polling **only** the command client. We do not want to read from other ports
        // until after handshake is complete. Since we cannot ignore polled events safely with mio,
        // do not start polling until we are ready to handle such events on other ports.
        let Some(client_cmd) = &mut self.client.cmd else {
            error!("Client was missing during transition to connected state");
            self.do_disconnect();
            return;
        };
        if let Err(_) = self.poll.registry().register(client_cmd, Tokens::STREAM_CMD, Interest::READABLE) {
            error!("Failed to setup to poll command client. Disconnecting.");
            self.do_disconnect();
            return;
        }

        // State change (ONLY SET AFTER EVERYTHING IS REGISTERED or calls to do_disconnect will
        // attempt to unregister incorrectly)
        debug!("Server in Connected state");
        info!("Client connected. Waiting for handshake");
        self.state = State::Connected;
    }

    /// Transition to State::Handshook
    fn do_handshook(&mut self) {
        debug!("Starting transition to Handshook state.");
        info!("Handshake with client completed.");
        
        let (Some(client_cmd), Some(client_nt), Some(client_log)) = 
                (&mut self.client.cmd, &mut self.client.nt, &mut self.client.log) else {
            error!("Client was missing during transition to connected state");
            self.do_disconnect();
            return;
        };
        if let Err(_) = self.poll.registry().register(client_cmd, Tokens::STREAM_CMD, Interest::READABLE) {
            error!("Failed to setup to poll command client. Disconnecting.");
            self.do_disconnect();
            return;
        }
        if let Err(_) = self.poll.registry().register(client_nt,  Tokens::STREAM_NT,  Interest::READABLE) {
            error!("Failed to setup to poll NT client. Disconnecting.");
            self.poll.registry().deregister(client_cmd).ok();
            self.do_disconnect();
            return;
        }
        if let Err(_) = self.poll.registry().register(client_log, Tokens::STREAM_LOG, Interest::READABLE) {
            error!("Failed to setup to poll log client. Disconnecting.");
            self.poll.registry().deregister(client_log).ok();
            self.poll.registry().deregister(client_nt).ok();
            self.do_disconnect();
            return;
        }
        
        // TODO: Start polling UDP port

        // State change (ONLY SET AFTER EVERYTHING IS REGISTERED or calls to do_disconnect will
        // attempt to unregister incorrectly)
        debug!("Server in Handshook state");
        self.state = State::Handshook;
    }
}
