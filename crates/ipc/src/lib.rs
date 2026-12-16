//! The core's sockets (design §12.1, §12.2).
//!
//! One socket per role. A connection's role is the socket it was accepted on,
//! and nothing the peer says can change that. The peer's credentials are read
//! from the kernel at accept, the sockets are reachable by the same OS user
//! only, and every frame is length-delimited Protobuf with a limit.

pub mod convert;
pub mod server;

use bytes::BytesMut;
use skydive_protocol::pb::access::{body_name, may_send};
use skydive_protocol::pb::control::v1::control_envelope::Body;
use skydive_protocol::pb::control::v1::{ControlEnvelope, Hello};
use skydive_protocol::pb::{self, framing, FramingError, PROTOCOL_VERSION};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// The most one control frame may hold. A proposal is a few hundred bytes.
const CONTROL_FRAME_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("cannot set up the socket directory {path}: {source}")]
    Directory { path: PathBuf, source: io::Error },
    #[error("cannot bind {path}: {source}")]
    Bind { path: PathBuf, source: io::Error },
    #[error("{path} is already served by another process")]
    InUse { path: PathBuf },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Framing(#[from] FramingError),
    #[error("the peer closed the connection")]
    Closed,
    /// The peer did what its role does not allow, or nothing it should have.
    #[error(transparent)]
    Violation(#[from] Violation),
}

/// What a peer did that the protocol does not allow (design §12.3).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{detail}")]
pub struct Violation {
    pub detail: String,
}

impl Violation {
    fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

/// One of the core's sockets. The name carries the role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SocketId {
    UiControl,
    ModelControl,
    ModelMedia,
    ExecutorControl,
}

impl SocketId {
    pub const ALL: &'static [SocketId] = &[
        SocketId::UiControl,
        SocketId::ModelControl,
        SocketId::ModelMedia,
        SocketId::ExecutorControl,
    ];

    pub fn file_name(self) -> &'static str {
        match self {
            SocketId::UiControl => "control.ui.sock",
            SocketId::ModelControl => "control.model.sock",
            SocketId::ModelMedia => "media.model.sock",
            SocketId::ExecutorControl => "control.executor.sock",
        }
    }

    /// The role a connection on this socket has, whether it likes it or not.
    pub fn role(self) -> pb::control::v1::ConnectionRole {
        use pb::control::v1::ConnectionRole;
        match self {
            SocketId::UiControl => ConnectionRole::Ui,
            SocketId::ModelControl | SocketId::ModelMedia => ConnectionRole::Model,
            SocketId::ExecutorControl => ConnectionRole::Executor,
        }
    }

    fn frame_limit(self) -> usize {
        if self == SocketId::ModelMedia {
            framing::MAX_FRAME_BYTES
        } else {
            CONTROL_FRAME_LIMIT
        }
    }
}

/// Who is on the other end of a socket, as the kernel says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
}

/// The sockets of one core, side by side in one directory.
#[derive(Debug)]
pub struct Endpoint {
    dir: PathBuf,
}

impl Endpoint {
    /// Prepares the directory the sockets live in. Nobody but the same user
    /// may so much as see them.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, IpcError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)
            .map_err(|source| IpcError::Directory {
                path: dir.clone(),
                source,
            })?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |source| IpcError::Directory {
                path: dir.clone(),
                source,
            },
        )?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self, socket: SocketId) -> PathBuf {
        self.dir.join(socket.file_name())
    }

    /// Binds one of the sockets and listens on it.
    pub fn listen(&self, socket: SocketId) -> Result<RoleListener, IpcError> {
        RoleListener::bind(&self.path(socket), socket)
    }
}

/// A bound socket and the role that comes with it.
pub struct RoleListener {
    pub socket: SocketId,
    pub path: PathBuf,
    listener: UnixListener,
}

impl RoleListener {
    pub fn bind(path: &Path, socket: SocketId) -> Result<Self, IpcError> {
        if path.exists() {
            // a socket that still answers belongs to a core that is running; one that does not is debris
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => {
                    return Err(IpcError::InUse {
                        path: path.to_path_buf(),
                    });
                }
                Err(_) => std::fs::remove_file(path)?,
            }
        }
        let listener = UnixListener::bind(path).map_err(|source| IpcError::Bind {
            path: path.to_path_buf(),
            source,
        })?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |source| IpcError::Bind {
                path: path.to_path_buf(),
                source,
            },
        )?;
        Ok(Self {
            socket,
            path: path.to_path_buf(),
            listener,
        })
    }

    /// Accepts a connection and asks the kernel who is on the other end.
    pub async fn accept(&self) -> Result<Peer, IpcError> {
        let (stream, _) = self.listener.accept().await?;
        Peer::accepted(self.socket, stream)
    }
}

impl Drop for RoleListener {
    fn drop(&mut self) {
        // the socket file is this listener's; a core that is gone leaves nothing behind
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Asks the kernel who is on the other end of a connected socket (`SO_PEERCRED`).
///
/// The answer is the kernel's, not the peer's: nothing a process sends can
/// change what this returns.
pub fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
    let credentials = stream.peer_cred()?;
    Ok(PeerCredentials {
        pid: credentials
            .pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .unwrap_or(0),
        uid: credentials.uid(),
        gid: credentials.gid(),
    })
}

/// An accepted connection, bound to the role of its socket.
pub struct Peer {
    pub socket: SocketId,
    pub credentials: PeerCredentials,
    stream: UnixStream,
    inbound: BytesMut,
}

impl Peer {
    pub fn accepted(socket: SocketId, stream: UnixStream) -> Result<Self, IpcError> {
        Ok(Self {
            socket,
            credentials: peer_credentials(&stream)?,
            stream,
            inbound: BytesMut::new(),
        })
    }

    /// For a client: a connection this side opened, to a core's socket.
    pub fn connected(socket: SocketId, stream: UnixStream) -> Result<Self, IpcError> {
        Self::accepted(socket, stream)
    }

    pub fn role(&self) -> pb::control::v1::ConnectionRole {
        self.socket.role()
    }

    /// Reads one message. Returns an error when the peer closes the connection.
    pub async fn recv<M: prost::Message + Default>(&mut self) -> Result<M, IpcError> {
        loop {
            // the limit is this socket's, checked before anything is reserved for the frame
            if self.inbound.len() >= 4 {
                let length = u32::from_be_bytes([
                    self.inbound[0],
                    self.inbound[1],
                    self.inbound[2],
                    self.inbound[3],
                ]) as usize;
                if length > self.socket.frame_limit() {
                    return Err(FramingError::FrameTooLarge(length).into());
                }
            }
            if let Some(message) = framing::decode(&mut self.inbound)? {
                return Ok(message);
            }
            let read = self.stream.read_buf(&mut self.inbound).await?;
            if read == 0 {
                return Err(IpcError::Closed);
            }
        }
    }

    pub async fn send<M: prost::Message>(&mut self, message: &M) -> Result<(), IpcError> {
        self.stream.write_all(&framing::encode(message)).await?;
        Ok(())
    }

    /// Writes bytes as they are. For a caller that frames for itself, and for tests.
    pub async fn send_raw(&mut self, bytes: &[u8]) -> Result<(), IpcError> {
        self.stream.write_all(bytes).await?;
        Ok(())
    }

    /// The first message must be a `Hello` for this socket's role, in this
    /// protocol version (design §12.2). Anything else is a violation.
    ///
    /// What a violation says is what was done; who did it is the socket's to
    /// say, and the core's record puts the two together.
    pub async fn handshake(&mut self) -> Result<Hello, IpcError> {
        let envelope: ControlEnvelope = self.recv().await?;
        check_version(&envelope)?;
        match envelope.body {
            Some(Body::Hello(hello)) => {
                if hello.role() != self.role() {
                    return Err(Violation::new(format!("said hello as {:?}", hello.role())).into());
                }
                Ok(hello)
            }
            _ => Err(Violation::new("the first message was not a hello").into()),
        }
    }

    /// Whether this connection may send this envelope (design §12.3).
    pub fn authorize(&self, envelope: &ControlEnvelope) -> Result<(), Violation> {
        check_version(envelope)?;
        let Some(body) = &envelope.body else {
            return Err(Violation::new("an envelope with no body"));
        };
        if !may_send(self.role(), body) {
            return Err(Violation::new(format!("may not send {}", body_name(body))));
        }
        Ok(())
    }
}

/// An envelope in any other protocol version than this one's is refused (design §12.5).
fn check_version(envelope: &ControlEnvelope) -> Result<(), Violation> {
    if envelope.protocol_version != PROTOCOL_VERSION {
        return Err(Violation::new(format!(
            "protocol version {} is not {PROTOCOL_VERSION}",
            envelope.protocol_version
        )));
    }
    Ok(())
}

/// An envelope from the core: this protocol version, a fresh message id.
pub fn envelope(body: Body) -> ControlEnvelope {
    ControlEnvelope {
        protocol_version: PROTOCOL_VERSION,
        message_id: uuid::Uuid::now_v7().to_string(),
        body: Some(body),
        ..Default::default()
    }
}

/// Opens the four sockets of one core, for a core that has all of its peers
/// in other processes. A core with one peer in-process opens only what it needs.
pub fn listen_all(dir: impl AsRef<Path>) -> Result<Vec<RoleListener>, IpcError> {
    let endpoint = Endpoint::open(dir)?;
    SocketId::ALL
        .iter()
        .map(|socket| endpoint.listen(*socket))
        .collect()
}
