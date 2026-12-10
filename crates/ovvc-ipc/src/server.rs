//! Server-side socket helpers.
//!
//! Only Unix is implemented. The daemon owns the user's identity, so the socket
//! must not be reachable by another local user, and a plain loopback TCP port
//! with a bearer token would be a weaker default. A Windows named-pipe backend
//! can slot in behind the same helpers later.

#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
pub async fn bind_socket(path: &Path) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;

    // The socket mode is one boundary. The other is the kernel's peer
    // credential check, which is the only one that cannot be raced by another
    // local user connecting between bind and chmod. Refuse to start when this
    // build has no such check, instead of pretending the socket is protected.
    if !peer_credential_check_available() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "ovvc refuses to start: peer credential checking is not compiled in \
             on this platform, so any local user could attach to the daemon",
        ));
    }

    if let Some(parent) = path.parent() {
        let existed = parent.exists();
        std::fs::create_dir_all(parent)?;
        // Only restrict a directory this daemon created. The fallback socket
        // lives directly in /tmp, and changing that shared directory to 0700
        // would cut every other user off from it.
        if !existed {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if path.exists() {
        // A live daemon keeps the socket connectable. A stale one does not, and
        // refusing to start because a previous crash left a file behind would
        // be worse than removing it. Only "refused" and "gone" mean stale: a
        // permission or file-descriptor error must not unlink a live socket.
        match tokio::net::UnixStream::connect(path).await {
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("another ovvc daemon is listening on {}", path.display()),
                ));
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::ConnectionRefused
                    || error.kind() == std::io::ErrorKind::NotFound =>
            {
                let _ = std::fs::remove_file(path);
            }
            Err(error) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!(
                        "could not determine whether {} is stale: {error}",
                        path.display()
                    ),
                ));
            }
        }
    }
    // Bind to a name that cannot collide with the real socket, restrict it,
    // then rename it into place. A bind at the real path would leave the
    // socket at the umask mode until chmod ran, which is a window another
    // local user can connect through.
    let temporary = temporary_socket_path(path);
    let _ = std::fs::remove_file(&temporary);
    let listener = tokio::net::UnixListener::bind(&temporary)?;
    if let Err(error) = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
    {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(listener)
}

/// A bind name beside `path`, used so the final socket never exists with the
/// umask mode.
#[cfg(unix)]
fn temporary_socket_path(path: &Path) -> std::path::PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("daemon.sock");
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{name}.{}.tmp", std::process::id()))
}

/// True when this build can verify the connecting process's OS user.
#[cfg(unix)]
pub const fn peer_credential_check_available() -> bool {
    cfg!(any(target_os = "linux", target_os = "android"))
}

/// True when the connecting process runs as the same OS user as the daemon.
///
/// The kernel fills in the peer credentials, so the client cannot forge this.
#[cfg(unix)]
pub fn peer_uid_allowed(stream: &tokio::net::UnixStream) -> std::io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let credentials = stream.peer_cred()?;
        Ok(credentials.uid() == current_uid())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // Other Unixes expose peer credentials through different APIs, and
        // this build does not compile one in. Returning `true` here used to
        // silently disable the check; bind_socket now refuses to start on
        // such a platform, and this stays an error in case a caller reaches it.
        let _ = stream;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "peer credential checking is not implemented on this platform",
        ))
    }
}

#[cfg(unix)]
pub fn current_uid() -> u32 {
    // Safety: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
pub fn remove_socket(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(not(unix))]
pub fn unsupported() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the ovvc daemon IPC transport is Unix-only",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_live_socket_is_not_removed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("daemon.sock");
        let _listener = bind_socket(&path).await.expect("first bind");
        let error = bind_socket(&path).await.expect_err("second bind must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert!(path.exists(), "the live socket must survive");
    }

    #[tokio::test]
    async fn an_existing_directory_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).expect("mode");
        let path = dir.path().join("daemon.sock");
        let _listener = bind_socket(&path).await.expect("bind");
        let mode = std::fs::metadata(dir.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "an existing directory must keep its mode");
    }
}
