use crate::protocol::{
    CommandParser, HandshakeParser, Message, NetTableParser, ParseError, Parser, encode_message,
};
use log::{debug, error, info, warn};
use mio::{
    Interest, Registry, Token, Waker,
    net::{TcpListener, TcpStream},
};
use std::{
    collections::VecDeque,
    io::{IoSlice, Read, Write},
    sync::Mutex,
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
};

// =================================================================================================
// Port reader for TCP and UDP
// =================================================================================================

struct PortReader {
    port_name: &'static str,
    data: [u8; 1024],
    start: usize, // inclusive
    end: usize,   // exclusive
}
impl PortReader {
    fn new(port_name: &'static str) -> Self {
        return Self {
            port_name: port_name,
            data: [0; 1024],
            start: 0,
            end: 0,
        };
    }
    fn read(&mut self, source: &mut impl Read, parser: &mut impl Parser) -> io::Result<Message> {
        // Read until there is no more data (requirement for mio event polling to work) or we get
        // a message (in which case the caller is responsible for calling until there is not more
        // data to be read ([`Message::NoMessage`])
        loop {
            if self.start != self.end {
                // Chunk is empty (nothing left from a previous read). Read more data now
                match source.read(&mut self.data) {
                    Ok(n) => {
                        self.start = 0;
                        self.end = n;
                        if n == 0 {
                            // Got an EoF from the client (clean disconnect)
                            info!("Client disconnected from {} port", self.port_name);
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionAborted,
                                "Client disconnected",
                            ));
                        }
                    }
                    Err(e) => {
                        match e.kind() {
                            // No more data to read
                            io::ErrorKind::WouldBlock => return Ok(Message::NoMessage),

                            // Syscall interrupted, call again
                            io::ErrorKind::Interrupted => {}

                            // Other errors indicate client closed without EOF
                            _ => {
                                // Client connection lost
                                self.start = 0;
                                self.end = 0;
                                error!("Client connection lost on {} port", self.port_name);
                                return Err(e);
                            }
                        }
                    }
                }
            } else {
                // Chunk (still) has data in it. Handle from where it was left off previously
                while self.start < self.end {
                    let m = parser.parse(&self.data[self.start]);
                    self.start += 1;
                    match m {
                        Ok(Message::NoMessage) => {} // No message yet. Keep parsing
                        Ok(m) => return Ok(m),       // Got a message
                        Err(ParseError::MessageTooLongError) => {
                            warn!("{} client sent a message that was too long", self.port_name);
                        }
                        Err(ParseError::MessageIntegrityError) => {
                            debug!("Received corrupted message on {} port", self.port_name);
                        }
                        Err(ParseError::MessageInvalidError) => {
                            debug!("Failed to deserialize message on {} port", self.port_name);
                        }
                    }
                }
            }
        }
    }
    fn reset(&mut self) {
        self.start = 0;
        self.end = 0;
    }
}

// =================================================================================================

// =================================================================================================
// Internal (shared) TCP port functionality
// =================================================================================================

struct PortWriter {
    port_name: &'static str,
    wbuffer: Mutex<VecDeque<u8>>, // Store bytes pending writing
    waker: Waker,                 // Used to wake event loop
}
impl PortWriter {
    pub fn new(port_name: &'static str, registry: &Registry, wbuf_token: Token) -> io::Result<Self> {
        let waker = Waker::new(registry, wbuf_token)?;
        return Ok(Self {
            port_name: port_name,
            wbuffer: Mutex::new(VecDeque::with_capacity(1024)),
            waker: waker,
        });
    }
    pub fn queue_write(&self, msg: &Message) -> io::Result<()> {
        let mut buf = self.wbuffer.lock().unwrap();
        self.waker.wake()?; // Wake first in case wake fails
        let written = encode_message(&mut buf, msg);
        debug!("Wrote {} bytes to {} port", written, self.port_name);
        return Ok(());
    }
    pub fn flush_writes(&mut self, sink: &mut impl Write) -> io::Result<()> {
        let mut buf = self.wbuffer.lock().unwrap();
        loop {
            let (slice1, slice2) = buf.as_slices(); // Ring buffer may be 1 or 2 contiguous slices
            let io_slices = [IoSlice::new(slice1), IoSlice::new(slice2)];
            match sink.write_vectored(&io_slices) {
                Ok(n) => {
                    buf.drain(..n); // Wrote n bytes. Remove from the buffer
                    if buf.is_empty() {
                        return Ok(()); // Buffer is empty, done writing
                    } else {
                        // Did not finish writing. Caller is expected to poll for when port becomes
                        // writable again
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
    pub fn reset(&mut self) {
        let mut buf = self.wbuffer.lock().unwrap();
        buf.clear();
    }
}

// =================================================================================================

// =================================================================================================
// Internal (shared) TCP port functionality
// =================================================================================================

struct TcpPortInternal {
    listener: TcpListener,     // TCP server
    stream: Option<TcpStream>, // Single connected client
    stream_registered: bool,   // True if polling the client for events
    name: &'static str,        // Human readable port name
    reader: PortReader,        // Port reader and state
    writer: PortWriter,        // Port writer and state
    client_token: Token,       // Token for polling connected client
}
impl TcpPortInternal {
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        let mut listener = TcpListener::bind(address)?;
        registry.register(&mut listener, listener_token, Interest::READABLE)?;
        return Ok(Self {
            listener: listener,
            stream: None,
            stream_registered: false,
            name: name,
            reader: PortReader::new(name),
            writer: PortWriter::new(name, registry, wbuf_token)?,
            client_token: client_token,
        });
    }
    fn read(&mut self, parser: &mut impl Parser) -> io::Result<Message> {
        if let Some(s) = &mut self.stream {
            return self.reader.read(s, parser);
        }
        error!(
            "Attempted to read from {} port, but no client was connected",
            self.name
        );
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "No client is connected",
        ));
    }
    fn queue_write(&mut self, msg: &Message) -> io::Result<()> {
        return self.writer.queue_write(msg)
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "No client connected",
            ));
        };
        return self.writer.flush_writes(stream);
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        let mut accepted_ip = None;
        let mut rejected_ips = Vec::new();
        // Accept until we get WouldBlock error otherwise the mio event may not fire again
        loop {
            match self.listener.accept() {
                Ok((s, a)) => {
                    if self.stream.is_none() {
                        self.stream = Some(s);
                        accepted_ip = Some(a.ip());
                    } else {
                        warn!("Got multiple connections on {} port", self.name);
                        rejected_ips.push(a.ip());
                        drop(s);
                    }
                }
                Err(e) => {
                    match e.kind() {
                        io::ErrorKind::WouldBlock => break, // No more connections to accept

                        // Syscall interrupted, call again
                        io::ErrorKind::Interrupted => {}

                        // Other errors indicate client closed without EOF
                        _ => {
                            warn!("Failed to accept client on {} port", self.name);
                            return Err(e);
                        }
                    }
                }
            }
        }
        return Ok((accepted_ip, rejected_ips));
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        if let Some(s) = &mut self.stream
            && let Some(r) = registry
            && self.stream_registered
        {
            if let Err(_) = r.deregister(s) {
                error!("Poll dregistre failed on {} port", self.name);
            }
            self.stream_registered = false;
        } else if self.stream.is_some() && self.stream_registered {
            // This is indicative of a server bug, but still drop the client connection
            error!(
                "BUG: Client on {} port disconnected without proper deregistration. Event loop will be broken now!",
                self.name
            );
        }
        self.stream = None; // Will drop the old stream if it was not none
    }
    fn poll_client(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        let Some(s) = &mut self.stream else {
            return Ok(());
        };
        if let Some(i) = interest {
            // Trying to either register for the first time, or change interest if already polling
            self.stream_registered = true;
            return registry.register(s, self.client_token, i);
        } else if self.stream_registered {
            // Trying to deregister
            self.stream_registered = false;
            if let Err(_) = registry.deregister(s) {
                error!("Poll dregistre failed on {} port", self.name);
            }
            return Ok(());
        } else {
            // Calling deregister if not previously registered is undefined behavior so just
            // silently succeed in deregistration
            return Ok(());
        }
    }
    fn client_ip(&self) -> Option<IpAddr> {
        if let Some(s) = &self.stream {
            if let Ok(a) = s.peer_addr() {
                return Some(a.ip());
            }
        }
        return None;
    }
}

// =================================================================================================

// =================================================================================================
// Traits to be implemented by specific ports
// =================================================================================================

/// Public facing functions both TCP and UDP ports must provide
pub trait ServerPort {
    /// Read from this port until a message is found or until there is no more data to read
    fn read(&mut self) -> io::Result<Message>;

    /// Human readable name for this port
    fn name(&self) -> &str;

    /// Reset reading state
    fn reset_read_state(&mut self);

    /// Reset writing state
    fn reset_write_state(&mut self);

    /// Queue `data` to be written at the next write flush ([`flush_writes`])
    fn queue_write(&mut self, msg: &Message) -> io::Result<()>;

    /// Flush any queued write data to the connected client now. This will return Ok if the buffer
    /// is fully drained or if there is not data to write (this function should ideally only be
    /// called if there is data waiting, indicated either by an even from the waker or from polling
    /// the stream for writable events).
    /// If this function returns a WouldBlock error, the caller should start polling for writable
    /// events and call this function again when one is received until it gets Ok response
    fn flush_writes(&mut self) -> io::Result<()>;
}

/// Public facing functions TCP ports must provide
pub trait ServerTcpPort: ServerPort {
    type SelfType;

    /// Bind the listener to the given `address` and configure polling for listener readable events
    /// on the given `registry` using the `listener_token`. The provided `name` is a human readable
    /// name that will be used in logs generated by this port. The provided `client_token` will be
    /// stored for use later when the [`poll_client`] function is called
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self::SelfType>;

    /// Accept incoming client connections. If this port does not yet have a client, the connection
    /// will be accepted and stored. Subsequent connections will be rejected and dropped. This
    /// function will return the IP address of the accepted connection (if one) and a vector of the
    /// IPs of rejected connections (if any)
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)>;

    /// Drop a connected client if any. If the client previously had events registered for polling,
    /// it is required to pass the same `registry` here so it can be properly deregistered before
    /// the connection is dropped
    fn drop_client(&mut self, registry: Option<&Registry>);

    /// Start/stop polling for events on the connected client. Events will be registered on the
    /// given `registry` using the stored token from the [`bind`] function
    fn poll_client(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()>;

    /// Get IP address of connected client
    fn client_ip(&self) -> Option<IpAddr>;
}

// TODO: Trait for UDP server port functionality

// =================================================================================================

// TODO: Controller port

// =================================================================================================
// Command Port
// =================================================================================================

pub struct CommandPort {
    tcp: TcpPortInternal,
    cmd_parser: CommandParser,
    handshake_parser: HandshakeParser,
    handshake_done: bool,
}
impl ServerTcpPort for CommandPort {
    type SelfType = Self;
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self::SelfType> {
        return Ok(Self {
            tcp: TcpPortInternal::bind(
                name,
                address,
                registry,
                listener_token,
                client_token,
                wbuf_token,
            )?,
            cmd_parser: CommandParser::new(),
            handshake_parser: HandshakeParser::new(),
            handshake_done: false,
        });
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        return self.tcp.accept_client();
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        self.reset_read_state();
        return self.tcp.drop_client(registry);
    }
    fn poll_client(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        return self.tcp.poll_client(registry, interest);
    }
    fn client_ip(&self) -> Option<IpAddr> {
        return self.tcp.client_ip();
    }
}
impl ServerPort for CommandPort {
    fn read(&mut self) -> io::Result<Message> {
        if self.handshake_done {
            return self.tcp.read(&mut self.cmd_parser);
        } else {
            return self.tcp.read(&mut self.handshake_parser);
        }
    }
    fn name(&self) -> &str {
        return self.tcp.name;
    }
    fn reset_read_state(&mut self) {
        self.handshake_parser.reset();
        self.cmd_parser.reset();
        self.tcp.reader.reset();
        self.handshake_done = false;
    }
    fn reset_write_state(&mut self) {
        self.tcp.writer.reset();
    }
    fn queue_write(&mut self, msg: &Message) -> io::Result<()> {
        return self.tcp.queue_write(msg);
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        return self.tcp.flush_writes();
    }
}

// =================================================================================================

// =================================================================================================
// Net Table Port
// =================================================================================================

pub struct NetTablePort {
    tcp: TcpPortInternal,
    nt_parser: NetTableParser,
}
impl ServerTcpPort for NetTablePort {
    type SelfType = Self;
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self::SelfType> {
        return Ok(Self {
            tcp: TcpPortInternal::bind(
                name,
                address,
                registry,
                listener_token,
                client_token,
                wbuf_token,
            )?,
            nt_parser: NetTableParser::new(),
        });
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        return self.tcp.accept_client();
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        self.nt_parser.reset();
        return self.tcp.drop_client(registry);
    }
    fn poll_client(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        return self.tcp.poll_client(registry, interest);
    }
    fn client_ip(&self) -> Option<IpAddr> {
        return self.tcp.client_ip();
    }
}
impl ServerPort for NetTablePort {
    fn read(&mut self) -> io::Result<Message> {
        return self.tcp.read(&mut self.nt_parser);
    }
    fn name(&self) -> &str {
        return self.tcp.name;
    }
    fn reset_read_state(&mut self) {
        self.nt_parser.reset();
        self.tcp.reader.reset();
    }
    fn reset_write_state(&mut self) {
        self.tcp.writer.reset();
    }
    fn queue_write(&mut self, msg: &Message) -> io::Result<()> {
        return self.tcp.queue_write(msg);
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        return self.tcp.flush_writes();
    }
}

// =================================================================================================

// =================================================================================================
// Log Port
// =================================================================================================

pub struct LogPort {
    tcp: TcpPortInternal,
    log_parser: NetTableParser,
}
impl ServerTcpPort for LogPort {
    type SelfType = Self;
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self::SelfType> {
        return Ok(Self {
            tcp: TcpPortInternal::bind(
                name,
                address,
                registry,
                listener_token,
                client_token,
                wbuf_token,
            )?,
            log_parser: NetTableParser::new(),
        });
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        return self.tcp.accept_client();
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        self.log_parser.reset();
        return self.tcp.drop_client(registry);
    }
    fn poll_client(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        return self.tcp.poll_client(registry, interest);
    }
    fn client_ip(&self) -> Option<IpAddr> {
        return self.tcp.client_ip();
    }
}
impl ServerPort for LogPort {
    fn read(&mut self) -> io::Result<Message> {
        return self.tcp.read(&mut self.log_parser);
    }
    fn name(&self) -> &str {
        return self.tcp.name;
    }
    fn reset_read_state(&mut self) {
        self.log_parser.reset();
        self.tcp.reader.reset();
    }
    fn reset_write_state(&mut self) {
        self.tcp.writer.reset();
    }
    fn queue_write(&mut self, msg: &Message) -> io::Result<()> {
        return self.tcp.queue_write(msg);
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        return self.tcp.flush_writes();
    }
}

// =================================================================================================
