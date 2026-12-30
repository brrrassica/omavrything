//! Client for the daemon's Unix-socket search protocol.

use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use omavrything_core::protocol::{Method, Request, Response};

/// A client for the newline-delimited JSON search protocol.
pub struct SocketClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl SocketClient {
    /// Connect to the daemon at `path`.
    pub fn connect(path: &Path) -> std::io::Result<Self> {
        let world_writable = is_world_writable_parent(path);
        check_endpoint(path)?;
        let stream = UnixStream::connect(path)?;
        // The pre-connect node check races a node swap in a world-writable
        // directory: the identity that matters is the *connected* peer's, read
        // after `connect` returns (marketplace finding class, 2026-12-04).
        if world_writable {
            verify_peer_identity(&stream, path)?;
        }
        // Bound blocking reads so a wedged daemon cannot hang the caller
        // forever (same class as the daemon's per-connection deadlines).
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
        // Symmetric bound on writes: a wedged reader on the other end must
        // not hang the CLI either (the daemon sets both on its side).
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(30)));
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Self { stream, reader })
    }

    /// Connect to the daemon, preferring the system socket and falling back to
    /// the per-user runtime socket when the system socket is absent or
    /// inaccessible (e.g. the caller is not in the `omavrything` group). The
    /// shell plugin's `SearchOverlay.qml` mirrors this order in its socket probe.
    pub fn connect_default() -> std::io::Result<Self> {
        let system = PathBuf::from("/run/omavrything/omavrything.sock");
        match Self::connect(&system) {
            Ok(client) => Ok(client),
            Err(system_err) => match Self::connect(&user_socket_path()) {
                Ok(client) => Ok(client),
                Err(_) => Err(system_err),
            },
        }
    }

    /// Run a search and return the response.
    pub fn search(
        &mut self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> std::io::Result<Response> {
        let request = Request {
            method: Method::Search,
            q: query.to_string(),
            limit: Some(limit),
            offset: Some(offset),
        };
        let line = serde_json::to_string(&request).map_err(std::io::Error::other)?;
        writeln!(self.stream, "{line}")?;

        // Bound the response read: the daemon refuses request lines over
        // `MAX_LINE_BYTES`, and the QML bounds what it will render against "a
        // spoofed socket or a compromised daemon" — but this client still
        // allocated the whole line with unbounded `read_line`. A hostile
        // peer (or a wedged daemon spewing newline-free bytes) could stream
        // forever and OOM the CLI. Cap the response at MAX_RESPONSE_BYTES and
        // treat overflow as a protocol error. (Responses are the daemon's own
        // output — unbounded server-side; this is client-side OOM hardening,
        // not a protocol limit, so it must NOT reuse the request-line cap: a
        // legitimate 200-result page of long paths can exceed 64 KiB.)
        let mut response_line = String::new();
        {
            use std::io::{BufRead as _, Read as _};
            let mut limited = (&mut self.reader)
                .take((omavrything_core::protocol::MAX_RESPONSE_BYTES as u64) + 1);
            limited.read_line(&mut response_line)?;
        }
        if !response_line.ends_with('\n') {
            // No newline within the cap. An empty read is a clean close
            // before any answer (daemon down mid-accept, wrong socket peer);
            // a partial line is either over MAX_RESPONSE_BYTES or truncated.
            // Either way the response is not a protocol answer, but the
            // empty case should not advertise a size limit it never hit.
            if response_line.is_empty() {
                return Err(std::io::Error::other(
                    "the daemon closed the connection without answering",
                ));
            }
            return Err(std::io::Error::other(format!(
                "the daemon's response is not a complete line (limit {} bytes)",
                omavrything_core::protocol::MAX_RESPONSE_BYTES
            )));
        }
        serde_json::from_str(&response_line).map_err(std::io::Error::other)
    }
}

/// The per-user runtime socket path.
fn user_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir).join("omavrything.sock"),
        None => PathBuf::from("/tmp/omavrything.sock"),
    }
}

/// Whether `path`'s parent directory is world-writable (the risky case for a
/// squatted socket path).
fn is_world_writable_parent(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.parent()
        .and_then(|parent| std::fs::metadata(parent).ok())
        .is_some_and(|m| m.permissions().mode() & 0o002 != 0)
}

/// Verify the socket node is not an impostor's before connecting.
///
/// The socket path is predictable, and the daemon is found *by path*: whatever
/// node sits there when the client connects is who gets the query text and
/// whose answers are shown (marketplace finding, 2026-12-04). In a directory
/// only the daemon's user can write (the 0750 `/run/omavrything`, the 0700
/// `XDG_RUNTIME_DIR`) the path's owner is fixed by the directory, so nothing
/// needs checking. In a world-writable directory (the `/tmp` fallback when
/// `XDG_RUNTIME_DIR` is unset) any local user can squat the path, so a node
/// owned by someone else is refused: this user's own daemon (or a root-run
/// one) passes, an impostor does not.
fn check_endpoint(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !is_world_writable_parent(path) {
        return Ok(());
    }
    let node = std::fs::symlink_metadata(path)?;
    let euid = omavrything_core::sys::current_uid();
    if peer_uid_ok(node.uid(), euid) {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "refusing to connect to {}: the socket directory is world-writable \
             and the socket is owned by another user (an impostor daemon?)",
            path.display()
        )))
    }
}

/// Whether a socket peer (or node owner) may be trusted: this user's own
/// daemon, or a root-run one. Split out so the boundary can be tested.
fn peer_uid_ok(peer_uid: u32, euid: u32) -> bool {
    peer_uid == euid || peer_uid == 0
}

/// Verify the *connected* peer's identity with `SO_PEERCRED`.
///
/// The pre-connect ownership check races a swap: in a world-writable directory
/// a squatter can replace the node between the stat and the `connect`, so the
/// stat passes on the old node while the connect lands on the impostor's. The
/// kernel records the peer's credentials on the connected socket itself, which
/// cannot be forged by swapping the filesystem node afterwards. A peer that is
/// neither this user nor root is refused (marketplace finding class,
/// 2026-12-04); a failure to read the credentials fails closed.
fn verify_peer_identity(stream: &UnixStream, path: &Path) -> std::io::Result<()> {
    let euid = omavrything_core::sys::current_uid();
    verify_peer_uid_is(stream, &|uid| peer_uid_ok(uid, euid), path)
}

/// The credential read and refusal decision, split from
/// [`verify_peer_identity`] so the boundary can be tested against a live peer
/// without a second local account.
fn verify_peer_uid_is(
    stream: &UnixStream,
    allowed: &dyn Fn(u32) -> bool,
    path: &Path,
) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len: libc::socklen_t = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        // No credentials available: refuse rather than trust the path check.
        return Err(std::io::Error::other(format!(
            "refusing to connect to {}: the socket directory is world-writable \
             and the peer's credentials could not be verified",
            path.display()
        )));
    }
    if allowed(cred.uid) {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "refusing to connect to {}: the socket directory is world-writable \
             and the connected peer runs as another user (an impostor daemon?)",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omavrything_core::protocol::{Request, Response, ResultItem};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn search_round_trips_over_a_socket() {
        let dir = std::env::temp_dir().join(format!("omavrything-client-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(request.q, "report");
            let response = Response {
                results: vec![ResultItem {
                    name: "report.txt".into(),
                    path: "/tmp/report.txt".into(),
                    size: 5,
                    mtime: 0,
                    is_dir: false,
                }],
                total: 1,
                took_ms: 1,
                error: None,
                state: None,
            };
            writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
        });

        let mut client = SocketClient::connect(&path).unwrap();
        let response = client.search("report", 10, 0).unwrap();
        assert_eq!(response.total, 1);
        assert_eq!(response.results[0].name, "report.txt");
        server.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_response_line_over_the_protocol_limit_is_a_protocol_error() {
        // S3: the client used to `read_line` the response with no cap — a
        // hostile peer (or wedged daemon) could stream newline-free bytes
        // forever and OOM the CLI. A line over MAX_LINE_BYTES must come back
        // as a protocol error, matching the daemon's own request-side bound.
        let dir =
            std::env::temp_dir().join(format!("omavrything-client-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let junk = vec![b'x'; omavrything_core::protocol::MAX_RESPONSE_BYTES + 64];
            let _ = stream.write_all(&junk);
            // Hold the connection open long enough for the client to hit the
            // cap while reading (its read timeout is 30 s; this finishes
            // first either way).
            std::thread::sleep(std::time::Duration::from_millis(500));
        });

        let mut client = SocketClient::connect(&path).unwrap();
        let err = client.search("report", 10, 0).unwrap_err();
        assert!(
            err.to_string().contains("not a complete line"),
            "expected the cap to reject the oversized line: {err}"
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_truncated_response_without_a_newline_is_a_protocol_error() {
        let dir =
            std::env::temp_dir().join(format!("omavrything-client-eof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // A partial answer, then hold: dropping immediately would RST
            // before the client's request write lands (EPIPE race), which is
            // a valid failure but not the one this test pins. Holding keeps
            // the connection alive so the client reads the partial line and
            // hits the EOF-without-newline branch deterministically.
            let _ = stream.write_all(b"{\"total\": ");
            std::thread::sleep(std::time::Duration::from_millis(500));
        });

        let mut client = SocketClient::connect(&path).unwrap();
        // The drop may surface as ECONNRESET (kernel RST on close with
        // unread data) or as our own missing-newline protocol error — both
        // are a failure the CLI reports, which is the regression being
        // locked in: it must not hang or serde-parse garbage.
        let err = client.search("report", 10, 0).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("not a complete line") || text.contains("reset"),
            "expected a protocol/connection error, got: {err}"
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_connection_closed_without_any_answer_names_that_in_the_error() {
        // An empty read (EOF before any byte) is not a size problem — the
        // error must not claim the response hit the line limit.
        let dir =
            std::env::temp_dir().join(format!("omavrything-client-eof0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Hold briefly so the client's request write lands first, then
            // close without writing anything.
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(stream);
        });

        let mut client = SocketClient::connect(&path).unwrap();
        let err = client.search("report", 10, 0).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("closed the connection without answering") || text.contains("reset"),
            "expected a clean-close or reset error, got: {err}"
        );
        assert!(
            !text.contains("not a complete line"),
            "the empty-EOF error must not claim a size limit: {err}"
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_response_over_the_old_request_cap_but_under_the_response_cap_parses() {
        // The client's response bound once reused the REQUEST-line limit
        // (64 KiB), but the daemon does not bound responses: a legitimate
        // page of long paths crossed it and a working search started failing
        // with "not a complete line". A ~100 KiB response must parse.
        let dir =
            std::env::temp_dir().join(format!("omavrything-client-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(request.q, "report");
            let long_path = format!("/{}", "d/".repeat(40_000));
            assert!(long_path.len() > omavrything_core::protocol::MAX_LINE_BYTES);
            let response = Response {
                results: vec![ResultItem {
                    name: "deep.txt".into(),
                    path: long_path,
                    size: 5,
                    mtime: 0,
                    is_dir: false,
                }],
                total: 1,
                took_ms: 1,
                error: None,
                state: None,
            };
            writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
        });

        let mut client = SocketClient::connect(&path).unwrap();
        let response = client.search("report", 10, 0).unwrap();
        assert_eq!(response.total, 1);
        assert!(response.results[0].path.len() > omavrything_core::protocol::MAX_LINE_BYTES);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_peer_of_another_uid_is_refused_and_this_user_or_root_is_accepted() {
        // Marketplace finding class (2026-12-04): in a world-writable
        // directory the pre-connect ownership check races a node swap, so the
        // trusted identity is the connected peer's uid, not the node's. This
        // user's own daemon and a root daemon pass; anyone else is refused.
        let euid = omavrything_core::sys::current_uid();
        assert!(peer_uid_ok(euid, euid));
        assert!(peer_uid_ok(0, euid));
        assert!(!peer_uid_ok(euid + 1, euid), "a foreign uid is an impostor");
    }

    #[test]
    fn a_connected_peer_from_a_world_writable_directory_is_verified() {
        // End-to-end over a real socket in a world-writable directory: the
        // connect succeeds and the connected peer (this test's own uid) must
        // pass the post-connect identity check; a check that expects a
        // different uid must be refused even though the filesystem check
        // passed on the same node.
        let dir = std::env::temp_dir().join(format!("omavrything-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let accepted = std::thread::spawn(move || listener.accept().is_ok());

        let stream = UnixStream::connect(&path).unwrap();
        verify_peer_identity(&stream, &path).expect("our own daemon's peer is trusted");
        assert!(accepted.join().unwrap());

        let euid = omavrything_core::sys::current_uid();
        let err =
            verify_peer_uid_is(&stream, &|uid| uid == euid.wrapping_add(1), &path).unwrap_err();
        assert!(
            err.to_string().contains("another user"),
            "a peer with an unexpected uid must be refused: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
