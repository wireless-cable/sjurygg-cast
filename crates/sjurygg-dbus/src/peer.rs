//! Peer connections without a bus (ARCHITECTURE.md §4.1): on Windows, the daemon and each client talk over a named
//! pipe. zbus has no socket type for a named pipe, so [`socket`] wraps any tokio stream.

use std::fmt::Debug;
use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use zbus::conn::AuthMechanism;
use zbus::connection::socket::{self, BoxedSplit, Split};
use zbus::{Connection, connection::Builder};

/// The result type of `recvmsg` (private in zbus): with file descriptors on Unix.
#[cfg(unix)]
type Received = io::Result<(usize, Vec<std::os::fd::OwnedFd>)>;
#[cfg(not(unix))]
type Received = io::Result<usize>;

#[derive(Debug)]
struct Reader<T>(ReadHalf<T>);

#[derive(Debug)]
struct Writer<T>(WriteHalf<T>);

#[async_trait::async_trait]
impl<T: AsyncRead + Debug + Send + Sync + 'static> socket::ReadHalf for Reader<T> {
    async fn recvmsg(&mut self, buf: &mut [u8]) -> Received {
        let n = self.0.read(buf).await?;
        #[cfg(unix)]
        return Ok((n, vec![]));
        #[cfg(not(unix))]
        return Ok(n);
    }

    fn auth_mechanism(&self) -> AuthMechanism {
        AuthMechanism::Anonymous
    }
}

#[async_trait::async_trait]
impl<T: AsyncWrite + Debug + Send + Sync + 'static> socket::WriteHalf for Writer<T> {
    // The parameter under `cfg(unix)` must stay: `async_trait` counts its lifetime also where `cfg` removes it.
    async fn sendmsg(
        &mut self,
        buf: &[u8],
        #[cfg(unix)] fds: &[std::os::fd::BorrowedFd<'_>],
    ) -> io::Result<usize> {
        #[cfg(unix)]
        if !fds.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file descriptors on a peer connection",
            ));
        }
        self.0.write(buf).await
    }

    async fn close(&mut self) -> io::Result<()> {
        self.0.shutdown().await
    }
}

/// A zbus socket over `stream`. Anonymous authentication: the trust comes from the transport (the pipe access list
/// and the SID checks, ARCHITECTURE.md §7).
pub fn socket<T>(stream: T) -> BoxedSplit
where
    T: AsyncRead + AsyncWrite + Debug + Send + Sync + 'static,
{
    let (r, w) = tokio::io::split(stream);
    Split::new(
        Box::new(Reader(r)) as Box<dyn socket::ReadHalf>,
        Box::new(Writer(w)) as Box<dyn socket::WriteHalf>,
    )
}

/// The client side of a peer connection over `stream`.
pub async fn client<T>(stream: T) -> zbus::Result<Connection>
where
    T: AsyncRead + AsyncWrite + Debug + Send + Sync + 'static,
{
    Builder::socket(socket(stream))
        .p2p()
        .auth_mechanism(AuthMechanism::Anonymous)
        .build()
        .await
}

/// The server side of a peer connection over `stream`, before the objects are served.
pub fn server<'a, T>(stream: T) -> zbus::Result<Builder<'a>>
where
    T: AsyncRead + AsyncWrite + Debug + Send + Sync + 'static,
{
    Ok(Builder::socket(socket(stream))
        .server(zbus::Guid::generate())
        .p2p()
        .auth_mechanism(AuthMechanism::Anonymous))
}

/// The connection to the daemon. Unix: the session bus (D-Bus activation starts the daemon). Windows: the daemon
/// pipe of this user; [`windows::connect`] starts the daemon when the pipe is missing.
pub async fn connect() -> zbus::Result<Connection> {
    #[cfg(unix)]
    return Connection::session().await;
    #[cfg(windows)]
    return windows::connect().await;
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use zbus::Connection;

    /// The time for the daemon to make its pipe after the start, and the time to wait while all pipe instances are
    /// busy.
    const START_LIMIT: Duration = Duration::from_secs(5);

    /// Opens the pipe of this user, checks that the server runs as this user, and connects. When the pipe is
    /// missing, starts `sjuryggd.exe` from the folder of this program once and tries again until [`START_LIMIT`].
    pub async fn connect() -> zbus::Result<Connection> {
        let sid = sjurygg_win::user_sid()?;
        connect_to(&sjurygg_win::pipe_name(&sid), &sid).await
    }

    pub(super) async fn connect_to(name: &std::ffi::OsStr, sid: &str) -> zbus::Result<Connection> {
        let mut started = None::<Instant>;
        let begin = Instant::now();
        loop {
            match sjurygg_win::open_pipe(name) {
                Ok(pipe) => {
                    // B6: another user can make a pipe with this name first. Its server is not ours.
                    if sjurygg_win::server_sid(&pipe)? != *sid {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "the sjuryggd pipe belongs to another user",
                        )
                        .into());
                    }
                    return super::client(pipe).await;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => match started {
                    None => {
                        start_daemon()?;
                        started = Some(Instant::now());
                    }
                    Some(t) if t.elapsed() > START_LIMIT => {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "sjuryggd started, but its pipe did not come",
                        )
                        .into());
                    }
                    Some(_) => {}
                },
                Err(e) if e.raw_os_error() == Some(sjurygg_win::ERROR_PIPE_BUSY) => {
                    if begin.elapsed() > START_LIMIT {
                        return Err(e.into());
                    }
                }
                Err(e) => return Err(e.into()),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn start_daemon() -> io::Result<()> {
        let exe = std::env::current_exe()?.with_file_name("sjuryggd.exe");
        // The daemon must not keep the inherited handles of this client: with `sjurygg … | more`, `more` would
        // wait for the daemon to end. The standard handles are the inherited ones (std makes its own handles not
        // inheritable).
        // ponytail: another inheritable handle that the parent of this client gave still goes to the daemon. A
        // handle list (PROC_THREAD_ATTRIBUTE_HANDLE_LIST) needs CreateProcess without std.
        sjurygg_win::no_inherit_std_handles();
        // ponytail: the daemon log goes to stderr, here to nothing. A log file comes with the Windows packaging.
        let dir = exe
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        Command::new(exe)
            // Not the folder of the client: the daemon must not keep it in use.
            .current_dir(dir)
            .creation_flags(sjurygg_win::DAEMON_CREATION_FLAGS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    #[zbus::interface(name = "io.github.wireless_cable.Sjurygg.Test1")]
    impl Echo {
        fn echo(&self, s: String) -> String {
            s
        }
    }

    /// The socket halves carry calls both ways; Anonymous authentication on both sides.
    #[tokio::test]
    async fn peer_call_over_a_stream() -> Result<(), Box<dyn std::error::Error>> {
        let (a, b) = tokio::io::duplex(64);
        let server = async { server(a)?.serve_at("/t", Echo).build().await };
        let (_server, client) = tokio::try_join!(server, client(b))?;
        assert!(!client.is_bus());
        // Larger than the duplex buffer: the halves must loop over partial reads and writes.
        let long = "x".repeat(10_000);
        let reply = client
            .call_method(
                None::<&str>,
                "/t",
                Some("io.github.wireless_cable.Sjurygg.Test1"),
                "Echo",
                &long,
            )
            .await?;
        assert_eq!(reply.body().deserialize::<String>()?, long);
        Ok(())
    }

    /// Windows: the client checks the SID of the pipe server and connects over the pipe.
    #[cfg(windows)]
    #[tokio::test]
    async fn connect_over_the_pipe() -> Result<(), Box<dyn std::error::Error>> {
        let sid = sjurygg_win::user_sid()?;
        let name = sjurygg_win::pipe_name(&format!("{sid}-test-{}", std::process::id()));
        let pipe = sjurygg_win::pipe_server(&name, &sid, true)?;
        let server = async {
            pipe.connect().await?;
            server(pipe)?.serve_at("/t", Echo).build().await
        };
        let (_server, client) = tokio::try_join!(server, windows::connect_to(&name, &sid))?;
        let reply = client
            .call_method(
                None::<&str>,
                "/t",
                Some("io.github.wireless_cable.Sjurygg.Test1"),
                "Echo",
                &"hi",
            )
            .await?;
        assert_eq!(reply.body().deserialize::<String>()?, "hi");
        Ok(())
    }
}
