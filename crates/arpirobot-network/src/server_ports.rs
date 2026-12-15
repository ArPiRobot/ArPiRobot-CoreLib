
use std::{io, net::{IpAddr, SocketAddr}};
use std::io::Read;
use log::{warn, error, info, debug};
use mio::{Interest, Registry, Token, net::{TcpListener, TcpStream}};
use crate::protocol::{CommandParser, HandshakeParser, Message, ParseError, Parser};

// =================================================================================================
// Port reader for TCP and UDP
// =================================================================================================

struct PortReader {
    port_name: &'static str,
    data: [u8; 1024],   
    start: usize,       // inclusive
    end: usize          // exclusive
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
        // data to be read (Message::NoMessage)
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
                            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "Client disconnected"));
                        }
                    },
                    Err(e) => {
                        match e.kind() {
                            // No more data to read
                            io::ErrorKind::WouldBlock => return Ok(Message::NoMessage),

                            // Syscall interrupted, call again
                            io::ErrorKind::Interrupted => {},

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
                // Chunk still has data in it. Handle from where it was left off previously
                while self.start < self.end {
                    let m = parser.parse(&self.data[self.start]);
                    self.start += 1;
                    match m {
                        Ok(Message::NoMessage) => { },  // No message yet. Keep parsing
                        Ok(m) => return Ok(m),          // Got a message
                        Err(ParseError::MessageTooLongError) => {
                            warn!("{} client sent a message that was too long", self.port_name);
                        },
                        Err(ParseError::MessageIntegrityError) => {
                            debug!("Received corrupted message on {} port", self.port_name);
                        }
                    }
                }
            }
        }
    }
}

// =================================================================================================



// =================================================================================================
// Internal (shared) TCP port functionality
// =================================================================================================

struct TcpPortInternal {
    listener: TcpListener,              // TCP server
    stream: Option<TcpStream>,          // Single connected client
    stream_registered: bool,            // True if polling the client for events
    name: &'static str,                 // Human readable port name
    reader: PortReader,                 // Port reader and state
}
impl TcpPortInternal {
    fn bind(name: &'static str, address: SocketAddr, registry: &Registry, listener_token: Token) -> io::Result<Self>{
        let mut listener = TcpListener::bind(address)?;
        registry.register(&mut listener, listener_token, Interest::READABLE)?;
        return Ok( Self {
            listener: listener,
            stream: None,
            stream_registered: false,
            name: name,
            reader: PortReader::new(name),
        });
    }
    fn read(&mut self, parser: &mut impl Parser) -> io::Result<Message> {
        if let Some(s) = &mut self.stream {
            return self.reader.read(s, parser);
        }
        return Err(io::Error::new(io::ErrorKind::NotConnected, "No client is connected"));
    }
    // TODO: accept, drop, stream polling?
}

// =================================================================================================


/// Shared functionality for TCP and UDP ports used by the server
pub trait ServerPort {
    /// Read from this port until a message is found or until there is no more data to read
    fn read(&mut self) -> io::Result<Message>;

    /// Human readable name for this port
    fn name(&self) -> &str;

    // TODO: Write
}

/// Public facing functions TCP ports must provide
pub trait ServerTcpPort: ServerPort {
    type SelfType;

    /// Bind the listener to the given `address` and configure polling for listener readable events
    /// on the given `registry` using the `listener_token`. The provided `name` is a human readable
    /// name that will be used in logs generated by this port
    fn bind(name: &'static str, address: SocketAddr, registry: &Registry, listener_token: Token)-> io::Result<Self::SelfType>;

    // TODO: accept, drop, stream polling?
}

// TODO: Trait for UDP server port functionality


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

    fn bind(name: &'static str, address: SocketAddr, registry: &Registry, listener_token: Token)-> io::Result<Self::SelfType> {
        return Ok(Self {
            tcp: TcpPortInternal::bind(name, address, registry, listener_token)?,
            cmd_parser: CommandParser::new(),
            handshake_parser: HandshakeParser::new(),
            handshake_done: false,
        });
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
}

// =================================================================================================

/*
 *
 *
/// Errors returned from [`ServerTcpPort::accept_stream`]
pub enum AcceptStreamError {
    IoError(io::Error),
    AlreadyConnectedError(IpAddr),
}


/// Instance of one TCP port for the server
pub struct ServerTcpPort {
    listener: TcpListener,              // TCP server
    stream: Option<TcpStream>,          // Single connected client
    stream_registered: bool,            // True if polling the client for events
    name: &'static str,                 // Human readable port name
    chunk: Chunk,                       // Holds data being read
}

    /// Create the port binding the listener to a specific address
    pub fn bind_listener(addr: SocketAddr, registry: &Registry, listener_token: Token) -> io::Result<Self> {
    }
    
    /// Accept an incoming connection. If not already connected, the client will be stored. If a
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
    pub fn drop_stream(&mut self, registry: Option<&Registry>) -> io::Result<()> {
        let mut res: io::Result<()> = Ok(());
        if let Some(reg) = registry {
            res = self.poll_stream_none(reg);
        }
        drop(self.stream.take());
        debug!("Dropped connection on {} server", self.name);
        return res;
    }
    
    /// Read from the connected stream parsing messages
    pub fn read_from_stream(&mut self, buf: &mut [u8]) -> io::Result<Message> {
        let Some(stream) = self.stream else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "No client is connected"));
        };
        loop{
            match stream.read(self.chunk) {
            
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

*/

// =================================================================================================

