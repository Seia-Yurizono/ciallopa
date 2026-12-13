use std::io;

#[cfg(unix)]
use std::net::TcpListener;
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};

#[cfg(unix)]
const LISTEN_FD: RawFd = 3;

#[cfg(unix)]
fn parse_listen_fds(
    listen_pid: Option<&str>,
    listen_fds: Option<&str>,
    current_pid: u32,
) -> io::Result<bool> {
    use io::{Error, ErrorKind::InvalidInput};

    let Some(pid) = listen_pid else {
        return Ok(false);
    };
    let pid = pid
        .parse::<u32>()
        .map_err(|_| Error::new(InvalidInput, "invalid systemd LISTEN_PID: expected a u32"))?;
    if pid != current_pid {
        return Ok(false);
    }

    let count = listen_fds
        .ok_or_else(|| Error::new(InvalidInput, "missing systemd LISTEN_FDS for this process"))?
        .parse::<u32>()
        .map_err(|_| Error::new(InvalidInput, "invalid systemd LISTEN_FDS: expected a u32"))?;
    match count {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::new(
            InvalidInput,
            "unsupported systemd LISTEN_FDS: expected at most one descriptor",
        )),
    }
}

/// Takes the systemd listener if activation is addressed to this process.
#[cfg(unix)]
pub fn take_tcp_listener() -> io::Result<Option<tokio::net::TcpListener>> {
    let pid = std::env::var_os("LISTEN_PID");
    let fds = std::env::var_os("LISTEN_FDS");
    // Preserve the distinction between an absent variable and an invalid Unicode value.
    let pid = pid.as_deref().map(|v| v.to_str().unwrap_or(""));
    let fds = fds.as_deref().map(|v| v.to_str().unwrap_or(""));
    if !parse_listen_fds(pid, fds, std::process::id())? {
        return Ok(None);
    }

    // SAFETY: The activation environment designates FD 3 as a listener for this process.
    // This is called once during serve startup, and the helper validates it before adoption.
    let listener = unsafe { take_listener_fd(LISTEN_FD) }.map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot adopt systemd socket on FD {LISTEN_FD}: {err}"),
        )
    })?;
    tokio::net::TcpListener::from_std(listener).map(Some)
}

#[cfg(not(unix))]
pub fn take_tcp_listener() -> io::Result<Option<tokio::net::TcpListener>> {
    Ok(None)
}

/// The caller must be able to transfer ownership of the FD if it passes validation.
#[cfg(unix)]
unsafe fn take_listener_fd(fd: RawFd) -> io::Result<TcpListener> {
    if socket_option(fd, libc::SO_TYPE)? != libc::SOCK_STREAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a stream socket",
        ));
    }

    // SAFETY: sockaddr_storage is valid zero-initialized storage for any socket address.
    let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
    // SAFETY: Both output pointers are valid and len describes the available storage.
    if unsafe { libc::getsockname(fd, (&raw mut addr).cast(), &mut len) } == -1 {
        return Err(io::Error::last_os_error());
    }
    if !matches!(
        libc::c_int::from(addr.ss_family),
        libc::AF_INET | libc::AF_INET6
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an IPv4 or IPv6 socket",
        ));
    }
    if socket_option(fd, libc::SO_ACCEPTCONN)? != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a listening socket",
        ));
    }

    // SAFETY: F_GETFD has no extra argument and F_SETFD takes the descriptor flags as an int.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: Validation succeeded and the caller transfers ownership of the descriptor.
    let listener = unsafe { TcpListener::from_raw_fd(fd) };
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(unix)]
fn socket_option(fd: RawFd, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of_val(&value) as libc::socklen_t;
    // SAFETY: The requested SOL_SOCKET options have int values and the output pointers are valid.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &mut len,
        )
    } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::net::{TcpStream, UdpSocket};
    use std::os::fd::{AsRawFd, IntoRawFd};
    use std::os::unix::net::UnixListener;

    #[test]
    fn parses_listen_fds_for_current_process() {
        for (pid, fds, expected) in [
            (None, None, false),
            (Some("41"), Some("invalid"), false),
            (Some("42"), Some("0"), false),
            (Some("42"), Some("1"), true),
        ] {
            assert_eq!(
                parse_listen_fds(pid, fds, 42).expect("valid activation"),
                expected
            );
        }
    }

    #[test]
    fn rejects_invalid_activation_variables() {
        for (pid, fds, variable) in [
            ("", Some("1"), "LISTEN_PID"),
            ("invalid", Some("1"), "LISTEN_PID"),
            ("4294967296", Some("1"), "LISTEN_PID"),
            ("42", None, "LISTEN_FDS"),
            ("42", Some(""), "LISTEN_FDS"),
            ("42", Some("invalid"), "LISTEN_FDS"),
            ("42", Some("2"), "LISTEN_FDS"),
        ] {
            let err = parse_listen_fds(Some(pid), fds, 42).expect_err("invalid activation");
            assert!(err.to_string().contains(variable), "{err}");
        }
    }

    #[test]
    fn adopts_ipv4_listener_and_sets_fd_flags() {
        let socket = TcpListener::bind("127.0.0.1:0").expect("bind TCP listener");
        let addr = socket.local_addr().expect("listener address");
        let fd = socket.into_raw_fd();
        // SAFETY: The descriptor was released by into_raw_fd and F_SETFD takes an int.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
        // SAFETY: The descriptor is a listening TCP socket owned by this test.
        let listener = unsafe { take_listener_fd(fd) }.expect("adopt TCP listener");
        assert_eq!(listener.local_addr().expect("adopted address"), addr);
        // SAFETY: The live listener owns fd and both commands take no extra argument.
        let (fd_flags, status_flags) = unsafe {
            (
                libc::fcntl(fd, libc::F_GETFD),
                libc::fcntl(fd, libc::F_GETFL),
            )
        };
        assert_ne!(fd_flags, -1);
        assert_ne!(status_flags, -1);
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0);
        assert_ne!(status_flags & libc::O_NONBLOCK, 0);
    }

    #[test]
    fn rejects_udp_socket() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind UDP socket");
        // SAFETY: A datagram socket fails validation before ownership is transferred.
        let err = unsafe { take_listener_fd(socket.as_raw_fd()) }.expect_err("reject UDP");
        assert_eq!(err.to_string(), "expected a stream socket");
    }

    #[test]
    fn rejects_unix_domain_listener() {
        let dir = tempfile::tempdir().expect("create socket directory");
        let socket = UnixListener::bind(dir.path().join("test.sock")).expect("bind Unix listener");
        // SAFETY: A Unix domain socket fails validation before ownership is transferred.
        let err = unsafe { take_listener_fd(socket.as_raw_fd()) }.expect_err("reject Unix socket");
        assert_eq!(err.to_string(), "expected an IPv4 or IPv6 socket");
    }

    #[test]
    fn rejects_connected_tcp_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind TCP listener");
        let socket = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("connect TCP socket");
        // SAFETY: A connected socket fails validation before ownership is transferred.
        let err = unsafe { take_listener_fd(socket.as_raw_fd()) }.expect_err("reject TCP stream");
        assert_eq!(err.to_string(), "expected a listening socket");
    }

    #[test]
    fn rejects_invalid_fd() {
        // SAFETY: No descriptor exists at -1, so validation fails before ownership transfer.
        let err = unsafe { take_listener_fd(-1) }.expect_err("reject invalid FD");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
    }
}
