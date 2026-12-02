//! The local daemon transport.
//!
//! The daemon and its frontends speak the same postcard [`crate::Frame`]
//! protocol. Only the stream underneath differs: a Unix domain socket on Unix
//! and a per-user named pipe on Windows. [`Endpoint`] is the wire and
//! discovery representation of that choice, so a frontend does not have to
//! know which platform the daemon is running on.
//!
//! Unix sockets carry the peer's uid in kernel-supplied credentials. Named
//! pipes do not, so the Windows listener builds an explicit DACL granting only
//! the current user and SYSTEM, and checks the client token's user SID before
//! the handshake. The Windows code is compiled for
//! `x86_64-pc-windows-msvc`. Treat the DACL and SID check as compile-checked
//! until a Windows process has actually exercised them; `WINDOWS.local.md`
//! records what has run.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The prefix every Win32 named-pipe path uses.
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// Where a daemon listens for frontends.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Endpoint {
    /// A Unix domain socket at this path.
    Unix(PathBuf),
    /// A Win32 named pipe, in the `\\.\pipe\name` form.
    NamedPipe(String),
}

impl Endpoint {
    /// A named-pipe endpoint, normalising a short name to a full pipe path.
    pub fn named_pipe(name: impl Into<String>) -> Self {
        let name = name.into();
        if name.starts_with(PIPE_PREFIX) {
            Self::NamedPipe(name)
        } else {
            Self::NamedPipe(format!("{PIPE_PREFIX}{name}"))
        }
    }

    /// A Unix endpoint.
    pub fn unix(path: impl Into<PathBuf>) -> Self {
        Self::Unix(path.into())
    }

    /// The Unix socket path, `None` for a named pipe.
    pub fn as_path(&self) -> Option<&Path> {
        match self {
            Self::Unix(path) => Some(path),
            Self::NamedPipe(_) => None,
        }
    }

    /// The full Win32 pipe name, `None` for a Unix socket.
    pub fn as_pipe_name(&self) -> Option<&str> {
        match self {
            Self::Unix(_) => None,
            Self::NamedPipe(name) => Some(name),
        }
    }

    /// The display string kept in `daemon.json` and the status DTO.
    ///
    /// Unix keeps the bare socket path so existing logs, tests and scripts
    /// read the same value as before. Windows names the pipe with its `pipe:`
    /// scheme so it is distinguishable from a path.
    pub fn socket_label(&self) -> String {
        match self {
            Self::Unix(path) => path.display().to_string(),
            Self::NamedPipe(name) => format!("pipe:{name}"),
        }
    }

    /// A short label for logs and error messages.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Unix(_) => "unix socket",
            Self::NamedPipe(_) => "named pipe",
        }
    }

    /// Whether this build can open this kind of endpoint.
    ///
    /// A copied data directory can carry the other platform's `daemon.json`,
    /// so discovery checks this before trusting the record.
    pub fn is_supported(&self) -> bool {
        match self {
            Self::Unix(_) => cfg!(unix),
            Self::NamedPipe(_) => cfg!(windows),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(formatter, "unix:{}", path.display()),
            Self::NamedPipe(name) => write!(formatter, "pipe:{name}"),
        }
    }
}

/// Parse `unix:/path` or `pipe:\\.\pipe\name`.
///
/// A bare absolute path is also accepted as a Unix socket, and a bare
/// `\\.\pipe\` path as a named pipe, so existing scripts that pass a socket
/// path keep working.
impl FromStr for Endpoint {
    type Err = io::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if let Some(path) = value.strip_prefix("unix:") {
            if path.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "an `unix:` endpoint needs a path",
                ));
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if let Some(name) = value.strip_prefix("pipe:") {
            if name.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a `pipe:` endpoint needs a name",
                ));
            }
            return Ok(Self::named_pipe(name));
        }
        if value.starts_with(PIPE_PREFIX) {
            return Ok(Self::named_pipe(value));
        }
        if !value.is_empty() {
            return Ok(Self::Unix(PathBuf::from(value)));
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty endpoint",
        ))
    }
}

impl From<PathBuf> for Endpoint {
    fn from(path: PathBuf) -> Self {
        Self::Unix(path)
    }
}

impl From<&Path> for Endpoint {
    fn from(path: &Path) -> Self {
        Self::Unix(path.to_path_buf())
    }
}

impl From<&PathBuf> for Endpoint {
    fn from(path: &PathBuf) -> Self {
        Self::Unix(path.clone())
    }
}

/// A 64-bit FNV-1a hash.
///
/// Discovery names live on disk or in a pipe namespace and must mean the same
/// thing to a daemon and a client built by different compiler versions, so
/// they cannot use `DefaultHasher`.
fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The per-user, per-data-directory named pipe for `data_dir`.
///
/// The user SID is hashed so two Windows accounts never share a pipe name,
/// and the data directory is hashed so several stores on one account get
/// separate daemons. A hash keeps the name short and free of characters a
/// pipe name or a discovery file cannot carry.
pub fn default_pipe_name(data_dir: &Path, user_sid: &str) -> String {
    let sid = stable_hash(user_sid.as_bytes()) as u32;
    let data = stable_hash(data_dir.to_string_lossy().as_bytes()) as u32;
    format!("{PIPE_PREFIX}ovvc-{sid:08x}-{data:08x}")
}

/// The SDDL DACL used for the daemon pipe.
///
/// It is a protected DACL (`D:P`) granting full access to SYSTEM and to the
/// current user only. The default named-pipe DACL grants Everyone read access,
/// which would let another local user attach to the daemon.
///
/// Returns `None` when `user_sid` is not a plausible SID, so the caller fails
/// closed instead of interpolating an arbitrary string into a security
/// descriptor.
pub fn pipe_sddl(user_sid: &str) -> Option<String> {
    if !is_plausible_sid(user_sid) {
        return None;
    }
    Some(format!("D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})"))
}

fn is_plausible_sid(sid: &str) -> bool {
    sid.len() >= 4
        && sid.starts_with("S-")
        && sid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// What the listener learned about a connecting process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    /// True when the peer runs as the daemon's own OS user.
    pub allowed: bool,
    /// A human-readable reason, used when the daemon refuses the connection.
    pub detail: String,
}

impl PeerIdentity {
    pub fn allowed(&self) -> bool {
        self.allowed
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

/// A bound daemon listener, either a Unix socket or a named pipe.
pub struct Listener {
    #[cfg(unix)]
    inner: tokio::net::UnixListener,
    #[cfg(windows)]
    inner: windows::NamedPipeListener,
    #[cfg(not(any(unix, windows)))]
    inner: std::convert::Infallible,
}

impl Listener {
    /// Bind `endpoint`, refusing to take over a live daemon's endpoint.
    pub async fn bind(endpoint: &Endpoint) -> io::Result<Self> {
        match endpoint {
            Endpoint::Unix(path) => {
                #[cfg(unix)]
                {
                    Ok(Self {
                        inner: crate::server::bind_socket(path).await?,
                    })
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Err(unsupported(
                        "Unix domain sockets are not available on this platform",
                    ))
                }
            }
            Endpoint::NamedPipe(name) => {
                #[cfg(windows)]
                {
                    windows::NamedPipeListener::bind(name)
                        .map(|inner| Self { inner })
                        .map_err(|error| {
                            if error.raw_os_error() != Some(windows::ERROR_ACCESS_DENIED as i32) {
                                return error;
                            }
                            // Only a live pipe means another daemon. A policy
                            // block or a bad DACL also denies access, and
                            // calling that "another daemon" sends the user
                            // looking in the wrong place.
                            if windows::pipe_is_live(name) {
                                io::Error::new(
                                    io::ErrorKind::AddrInUse,
                                    format!("another ovvc daemon is listening on {name}"),
                                )
                            } else {
                                io::Error::new(
                                    io::ErrorKind::PermissionDenied,
                                    format!(
                                        "access denied creating the first instance of {name}; \
                                         check the pipe DACL and local security policy"
                                    ),
                                )
                            }
                        })
                }
                #[cfg(not(windows))]
                {
                    let _ = name;
                    Err(unsupported(
                        "named pipes are not available on this platform",
                    ))
                }
            }
        }
    }

    /// Accept one client, checking that it belongs to this OS user.
    pub async fn accept(&mut self) -> io::Result<(Stream, PeerIdentity)> {
        #[cfg(unix)]
        {
            let (stream, _address) = self.inner.accept().await?;
            let allowed = crate::server::peer_uid_allowed(&stream)?;
            let detail = if allowed {
                format!("uid {}", crate::server::current_uid())
            } else {
                format!(
                    "another OS user (daemon uid {})",
                    crate::server::current_uid()
                )
            };
            Ok((Stream::Unix(stream), PeerIdentity { allowed, detail }))
        }
        #[cfg(windows)]
        {
            let (stream, identity) = self.inner.accept().await?;
            Ok((Stream::NamedPipe(stream), identity))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self;
            Err(unsupported("this platform has no local daemon transport"))
        }
    }
}

/// A connected stream, either side of the transport.
pub enum Stream {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    NamedPipe(tokio::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    NamedPipeClient(tokio::net::windows::named_pipe::NamedPipeClient),
    #[cfg(not(any(unix, windows)))]
    Unsupported(std::convert::Infallible),
}

impl tokio::io::AsyncRead for Stream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => std::pin::Pin::new(stream).poll_read(context, buffer),
            #[cfg(windows)]
            Self::NamedPipe(stream) => std::pin::Pin::new(stream).poll_read(context, buffer),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => std::pin::Pin::new(stream).poll_read(context, buffer),
            #[cfg(not(any(unix, windows)))]
            Self::Unsupported(_) => unreachable!("no local transport on this platform"),
        }
    }
}

impl tokio::io::AsyncWrite for Stream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => std::pin::Pin::new(stream).poll_write(context, buffer),
            #[cfg(windows)]
            Self::NamedPipe(stream) => std::pin::Pin::new(stream).poll_write(context, buffer),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => std::pin::Pin::new(stream).poll_write(context, buffer),
            #[cfg(not(any(unix, windows)))]
            Self::Unsupported(_) => unreachable!("no local transport on this platform"),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => std::pin::Pin::new(stream).poll_flush(context),
            #[cfg(windows)]
            Self::NamedPipe(stream) => std::pin::Pin::new(stream).poll_flush(context),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => std::pin::Pin::new(stream).poll_flush(context),
            #[cfg(not(any(unix, windows)))]
            Self::Unsupported(_) => unreachable!("no local transport on this platform"),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => std::pin::Pin::new(stream).poll_shutdown(context),
            #[cfg(windows)]
            Self::NamedPipe(stream) => std::pin::Pin::new(stream).poll_shutdown(context),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => std::pin::Pin::new(stream).poll_shutdown(context),
            #[cfg(not(any(unix, windows)))]
            Self::Unsupported(_) => unreachable!("no local transport on this platform"),
        }
    }
}

/// Connect to a daemon endpoint.
pub async fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
    match endpoint {
        Endpoint::Unix(path) => {
            #[cfg(unix)]
            {
                tokio::net::UnixStream::connect(path)
                    .await
                    .map(Stream::Unix)
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                Err(unsupported(
                    "Unix domain sockets are not available on this platform",
                ))
            }
        }
        Endpoint::NamedPipe(name) => {
            #[cfg(windows)]
            {
                // A live daemon always keeps one server instance available, but
                // a burst of clients can still see ERROR_PIPE_BUSY. Retry
                // briefly rather than surfacing a transient failure.
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
                        Ok(client) => return Ok(Stream::NamedPipeClient(client)),
                        Err(error)
                            if windows::is_retryable_open_error(&error)
                                && Instant::now() < deadline =>
                        {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            #[cfg(not(windows))]
            {
                let _ = name;
                Err(unsupported(
                    "named pipes are not available on this platform",
                ))
            }
        }
    }
}

/// Whether a daemon is currently reachable at `endpoint`, for synchronous
/// frontend startup code. Retries until `timeout` expires.
pub fn endpoint_ready(endpoint: &Endpoint, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let ready = match endpoint {
            Endpoint::Unix(path) => {
                #[cfg(unix)]
                {
                    std::os::unix::net::UnixStream::connect(path).is_ok()
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    false
                }
            }
            Endpoint::NamedPipe(name) => {
                #[cfg(windows)]
                {
                    std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(name)
                        .is_ok()
                }
                #[cfg(not(windows))]
                {
                    let _ = name;
                    false
                }
            }
        };
        if ready {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Remove a Unix socket file on shutdown. A named pipe disappears with its
/// last instance, so there is nothing to unlink.
pub fn remove_endpoint(endpoint: &Endpoint) {
    if let Endpoint::Unix(path) = endpoint {
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(path);
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
    }
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message.to_string())
}

#[cfg(windows)]
pub mod windows {
    //! Named-pipe listener, security descriptor and client SID check.
    //!
    //! Security status: the code is compiled for `x86_64-pc-windows-msvc`, but
    //! it has not been exercised on a Windows host. Do not treat the SID check
    //! as runtime-proven until a Windows named-pipe test has run.

    use std::ffi::{OsStr, c_void};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED,
    };

    /// Whether opening a pipe should be retried.
    ///
    /// A live daemon replaces its pending instance just after accepting, so a
    /// client can briefly see `ERROR_FILE_NOT_FOUND` or
    /// `ERROR_PIPE_NOT_CONNECTED` as well as `ERROR_PIPE_BUSY`. Retrying only
    /// the busy code turned that window into a spurious failed attach.
    /// Whether a pipe name can currently be opened by this user.
    ///
    /// Used to tell a live daemon from a policy denial when the first
    /// instance cannot be created. Opening a pending instance and closing it
    /// is harmless: the daemon sees one short connection.
    pub(super) fn pipe_is_live(name: &str) -> bool {
        tokio::net::windows::named_pipe::ClientOptions::new()
            .open(name)
            .is_ok()
    }

    pub(super) fn is_retryable_open_error(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(code)
                if code == ERROR_PIPE_BUSY as i32
                    || code == ERROR_FILE_NOT_FOUND as i32
                    || code == ERROR_PIPE_NOT_CONNECTED as i32
        )
    }

    use super::{PeerIdentity, pipe_sddl};

    /// The current process user's SID as `S-1-5-...`.
    ///
    /// Used both to derive the pipe name and to build the DACL, so the name a
    /// client computes and the name the daemon binds agree.
    pub fn current_user_sid() -> io::Result<String> {
        let mut token: HANDLE = ptr::null_mut();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = token_user_sid_string(token);
        unsafe {
            CloseHandle(token);
        }
        result
    }

    fn token_user_sid_string(token: HANDLE) -> io::Result<String> {
        let mut needed = 0u32;
        // The first call is expected to fail with ERROR_INSUFFICIENT_BUFFER;
        // `needed` is the buffer size to allocate.
        unsafe {
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut buffer = vec![0u8; needed as usize];
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr() as *mut c_void,
                needed,
                &mut needed,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }

        // Safety: the API wrote a TOKEN_USER into a buffer of the length it
        // asked for, and `User.Sid` points inside that same buffer. The buffer
        // is a `Vec<u8>` with no alignment guarantee, so the read is unaligned;
        // `TOKEN_USER` needs pointer alignment on 64-bit targets.
        let user = unsafe { std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_USER) };
        let mut string_ptr: *mut u16 = ptr::null_mut();
        let converted = unsafe { ConvertSidToStringSidW(user.User.Sid, &mut string_ptr) };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut length = 0usize;
        // Safety: ConvertSidToStringSidW returns a NUL-terminated string.
        while unsafe { *string_ptr.add(length) } != 0 {
            length += 1;
        }
        let value =
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(string_ptr, length) });
        unsafe {
            LocalFree(string_ptr as *mut c_void);
        }
        Ok(value)
    }

    /// A security descriptor owned until it is freed by `Drop`.
    struct OwnedSecurityDescriptor {
        pointer: PSECURITY_DESCRIPTOR,
    }

    impl Drop for OwnedSecurityDescriptor {
        fn drop(&mut self) {
            if !self.pointer.is_null() {
                unsafe {
                    LocalFree(self.pointer as *mut c_void);
                }
            }
        }
    }

    fn security_descriptor(user_sid: &str) -> io::Result<OwnedSecurityDescriptor> {
        let sddl = pipe_sddl(user_sid).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "current user has no valid SID")
        })?;
        let wide: Vec<u16> = OsStr::new(&sddl)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut pointer: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut pointer,
                ptr::null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedSecurityDescriptor { pointer })
    }

    fn create_server(name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let sid = current_user_sid()?;
        let descriptor = security_descriptor(&sid)?;
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.pointer,
            bInheritHandle: 0,
        };
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .max_instances(64)
            .reject_remote_clients(true);
        // Safety: `attributes` points at a valid descriptor for the duration of
        // the call, and the descriptor outlives it through `descriptor`.
        unsafe {
            options.create_with_security_attributes_raw(
                name,
                &mut attributes as *mut SECURITY_ATTRIBUTES as *mut c_void,
            )
        }
    }

    /// The client's user SID, checked against the daemon's own token.
    fn peer_identity(server: &NamedPipeServer) -> io::Result<PeerIdentity> {
        let mut pid = 0u32;
        let got_pid =
            unsafe { GetNamedPipeClientProcessId(server.as_raw_handle() as HANDLE, &mut pid) };
        if got_pid == 0 {
            return Err(io::Error::last_os_error());
        }

        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut token: HANDLE = ptr::null_mut();
        let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
        unsafe {
            CloseHandle(process);
        }
        if opened == 0 {
            return Err(io::Error::last_os_error());
        }
        let client_sid = token_user_sid_string(token);
        unsafe {
            CloseHandle(token);
        }
        let client_sid = client_sid?;
        let daemon_sid = current_user_sid()?;
        let allowed = client_sid == daemon_sid;
        Ok(PeerIdentity {
            allowed,
            detail: format!("client pid {pid} sid {client_sid}"),
        })
    }

    /// The Windows listener. It keeps one unconnected pipe instance ready at
    /// all times, as Tokio's documentation requires, and creates the next
    /// instance before handing the connected one to the daemon.
    pub struct NamedPipeListener {
        name: String,
        next: Option<NamedPipeServer>,
    }

    impl NamedPipeListener {
        pub fn bind(name: &str) -> io::Result<Self> {
            Ok(Self {
                name: name.to_string(),
                // `first_pipe_instance` is the single-instance guard: a second
                // daemon gets ERROR_ACCESS_DENIED instead of sharing the pipe.
                next: Some(create_server(name, true)?),
            })
        }

        pub async fn accept(&mut self) -> io::Result<(NamedPipeServer, PeerIdentity)> {
            // Recover a lost pending instance before waiting. `create_server`
            // can fail (for example when `max_instances` is exhausted), and
            // returning an error without refilling `next` used to leave the
            // listener permanently dead while the accept loop spun.
            let server = match self.next.take() {
                Some(server) => server,
                None => create_server(&self.name, false)?,
            };
            if let Err(error) = server.connect().await {
                // Recreate the pending instance so one failed connection does
                // not leave the daemon unable to accept anything.
                self.next = create_server(&self.name, false).ok();
                return Err(error);
            }
            // Create the replacement before the SID check, which takes several
            // synchronous Win32 calls. A client connecting during that window
            // must still find an unconnected instance, otherwise it sees
            // ERROR_FILE_NOT_FOUND instead of ERROR_PIPE_BUSY. If recreation
            // fails, serve this client anyway; the next accept recreates.
            self.next = create_server(&self.name, false).ok();
            let identity = match peer_identity(&server) {
                Ok(identity) => identity,
                Err(error) => {
                    // The client token could not be read. Fail closed: drop the
                    // connection, but the replacement instance above keeps
                    // later clients able to connect.
                    return Err(error);
                }
            };
            Ok((server, identity))
        }
    }

    #[cfg(test)]
    mod tests {
        use std::time::Duration;

        use super::*;

        #[test]
        fn only_transient_open_errors_are_retried() {
            for code in [
                ERROR_PIPE_BUSY,
                ERROR_FILE_NOT_FOUND,
                ERROR_PIPE_NOT_CONNECTED,
            ] {
                let error = io::Error::from_raw_os_error(code as i32);
                assert!(is_retryable_open_error(&error), "code {code}");
            }
            let denied = io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
            assert!(
                !is_retryable_open_error(&denied),
                "access denied is not transient"
            );
        }

        #[tokio::test]
        async fn a_bound_pipe_is_reported_live_and_a_missing_one_is_not() {
            let name = format!(r"\\.\pipe\ovvc-live-test-{}", std::process::id());
            let listener = NamedPipeListener::bind(&name).expect("bind the test pipe");
            assert!(pipe_is_live(&name), "a bound pipe must be reported live");
            assert!(
                !pipe_is_live(&format!("{name}-missing")),
                "a missing pipe must not be reported live"
            );
            drop(listener);
        }

        #[test]
        fn the_current_user_sid_is_well_formed() {
            let sid = current_user_sid().expect("the current user SID");
            assert!(sid.starts_with("S-1-"), "{sid}");
            assert!(pipe_sddl(&sid).is_some(), "{sid}");
        }

        /// A listener whose pending instance was lost must recreate one
        /// instead of refusing every later client.
        #[tokio::test]
        async fn a_listener_without_a_pending_instance_recreates_one() {
            let name = format!(r"\\.\pipe\ovvc-listener-test-{}", std::process::id());
            let mut listener = NamedPipeListener::bind(&name).expect("bind the test pipe");
            // Simulate `create_server` failing after a connection: the field
            // is left empty.
            listener.next = None;

            let accept = tokio::spawn(async move { listener.accept().await });

            let client = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
                        Ok(client) => return client,
                        Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                    }
                }
            })
            .await
            .expect("the listener never recreated a server instance");

            let (server, peer) = accept
                .await
                .expect("accept task")
                .expect("accept after recreating the server instance");
            assert!(peer.allowed(), "{}", peer.detail());
            drop(server);
            drop(client);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_names_are_per_user_and_per_data_directory() {
        let one = default_pipe_name(
            Path::new(r"C:\Users\alice\AppData\Local\ovvc"),
            "S-1-5-21-1",
        );
        let two = default_pipe_name(Path::new(r"C:\Users\alice\other\ovvc"), "S-1-5-21-1");
        let other_user = default_pipe_name(
            Path::new(r"C:\Users\alice\AppData\Local\ovvc"),
            "S-1-5-21-2",
        );

        assert!(one.starts_with(PIPE_PREFIX), "{one}");
        assert_ne!(one, two, "different data directories need different pipes");
        assert_ne!(one, other_user, "different users must not share a pipe");
        assert_eq!(
            one,
            default_pipe_name(
                Path::new(r"C:\Users\alice\AppData\Local\ovvc"),
                "S-1-5-21-1"
            ),
            "the name must be stable for discovery"
        );
        assert!(one.len() < 80, "pipe names stay short: {one}");
    }

    #[test]
    fn the_dacl_grants_system_and_only_the_current_user() {
        let sddl = pipe_sddl("S-1-5-21-100-200-300-1001").expect("a valid SID");
        assert!(
            sddl.starts_with("D:P"),
            "the DACL must be protected: {sddl}"
        );
        assert!(
            sddl.contains("(A;;GA;;;SY)"),
            "SYSTEM keeps full access: {sddl}"
        );
        assert!(
            sddl.contains("(A;;GA;;;S-1-5-21-100-200-300-1001)"),
            "the current user keeps full access: {sddl}"
        );
        assert!(
            !sddl.contains("WD"),
            "Everyone must not be in the DACL: {sddl}"
        );
        assert!(
            !sddl.contains("BU"),
            "Users must not be in the DACL: {sddl}"
        );
    }

    #[test]
    fn an_implausible_sid_is_refused_instead_of_interpolated() {
        assert!(pipe_sddl("").is_none());
        assert!(pipe_sddl("alice").is_none());
        assert!(pipe_sddl("S-1-5-21-1)(A;;GA;;;WD").is_none());
        assert!(pipe_sddl("S-1-5-21-1 ").is_none());
    }

    #[test]
    fn endpoints_display_and_parse_both_ways() {
        let unix = Endpoint::Unix(PathBuf::from("/run/ovvc/daemon.sock"));
        assert_eq!(unix.to_string(), "unix:/run/ovvc/daemon.sock");
        assert_eq!(
            "unix:/run/ovvc/daemon.sock".parse::<Endpoint>().unwrap(),
            unix
        );
        assert_eq!(
            "/run/ovvc/daemon.sock".parse::<Endpoint>().unwrap(),
            unix,
            "a bare absolute path stays a Unix socket for older scripts"
        );

        let pipe = Endpoint::named_pipe(r"ovvc-00000001-00000002");
        assert_eq!(pipe.to_string(), r"pipe:\\.\pipe\ovvc-00000001-00000002");
        assert_eq!(
            r"pipe:\\.\pipe\ovvc-00000001-00000002"
                .parse::<Endpoint>()
                .unwrap(),
            pipe
        );
        assert_eq!(
            r"\\.\pipe\ovvc-00000001-00000002"
                .parse::<Endpoint>()
                .unwrap(),
            pipe
        );
        // A short name is normalised to the full Win32 form.
        assert_eq!(
            Endpoint::named_pipe("ovvc-1-2").as_pipe_name(),
            Some(r"\\.\pipe\ovvc-1-2")
        );

        assert!("".parse::<Endpoint>().is_err());
        assert!("unix:".parse::<Endpoint>().is_err());
        assert!("pipe:".parse::<Endpoint>().is_err());
    }

    #[test]
    fn only_the_native_endpoint_kind_is_supported() {
        let unix = Endpoint::Unix(PathBuf::from("/tmp/ovvc.sock"));
        let pipe = Endpoint::named_pipe("ovvc-1-2");
        #[cfg(unix)]
        {
            assert!(unix.is_supported());
            assert!(!pipe.is_supported());
        }
        #[cfg(windows)]
        {
            assert!(!unix.is_supported());
            assert!(pipe.is_supported());
        }
    }

    #[test]
    fn endpoints_roundtrip_through_postcard_and_json() {
        for endpoint in [
            Endpoint::Unix(PathBuf::from("/tmp/ovvc.sock")),
            Endpoint::named_pipe(r"\\.\pipe\ovvc-1-2"),
        ] {
            let bytes = postcard::to_allocvec(&endpoint).unwrap();
            assert_eq!(postcard::from_bytes::<Endpoint>(&bytes).unwrap(), endpoint);
            let json = serde_json::to_string(&endpoint).unwrap();
            assert_eq!(serde_json::from_str::<Endpoint>(&json).unwrap(), endpoint);
        }
    }

    #[test]
    fn path_conversions_build_unix_endpoints() {
        let path = PathBuf::from("/tmp/daemon.sock");
        assert_eq!(Endpoint::from(path.clone()), Endpoint::Unix(path.clone()));
        assert_eq!(Endpoint::from(path.as_path()), Endpoint::Unix(path.clone()));
        assert_eq!(Endpoint::from(&path), Endpoint::Unix(path));
        assert_eq!(
            Endpoint::Unix(PathBuf::from("/tmp/daemon.sock")).as_path(),
            Some(Path::new("/tmp/daemon.sock"))
        );
        assert_eq!(Endpoint::Unix(PathBuf::from("/tmp/x")).as_pipe_name(), None);
        assert_eq!(Endpoint::named_pipe("x").as_path(), None);
    }
}
