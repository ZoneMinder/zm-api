//! Unix-domain sockets on every platform: zm-core's worker socket, ZoneMinder's
//! `zmdc.sock` and `zmcontrol` sockets, and zm-api's own daemon socket.
//!
//! On Unix these are tokio's types. Tokio has no AF_UNIX support on Windows,
//! although Windows has had AF_UNIX sockets since 10 1803 and zm-core uses
//! them there. On Windows the types below wrap `uds_windows` sockets and wait
//! on them with `async-io`'s reactor, which drives any Windows socket. They
//! offer the subset of tokio's API zm-api uses: `connect`, `bind`, `accept`,
//! `into_split`, and `AsyncRead`/`AsyncWrite` (where `shutdown` half-closes the
//! write side, as zmdc.sock's protocol needs).

#[cfg(unix)]
pub use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
pub use tokio::net::{UnixListener, UnixStream};

#[cfg(windows)]
pub use windows_impl::{OwnedReadHalf, OwnedWriteHalf, UnixListener, UnixStream};

#[cfg(windows)]
mod windows_impl {
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket};
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{ready, Context, Poll};

    use async_io::Async;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    /// `uds_windows::UnixListener` with the `AsSocket` impl `async_io::Async`
    /// needs.
    struct Listener(uds_windows::UnixListener);

    impl AsSocket for Listener {
        fn as_socket(&self) -> BorrowedSocket<'_> {
            // SAFETY: the socket stays open for as long as `self` is borrowed.
            unsafe { BorrowedSocket::borrow_raw(self.0.as_raw_socket()) }
        }
    }

    fn join_error(e: tokio::task::JoinError) -> io::Error {
        io::Error::other(e)
    }

    fn poll_read(
        io: &Async<uds_windows::UnixStream>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            match io.get_ref().read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    ready!(io.poll_readable(cx))?;
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn poll_write(
        io: &Async<uds_windows::UnixStream>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            match io.get_ref().write(buf) {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    ready!(io.poll_writable(cx))?;
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn shutdown_write(io: &Async<uds_windows::UnixStream>) -> Poll<io::Result<()>> {
        match io.get_ref().shutdown(Shutdown::Write) {
            // Already closed by the peer: the write side is shut either way.
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Poll::Ready(Ok(())),
            other => Poll::Ready(other),
        }
    }

    /// A connected AF_UNIX stream.
    pub struct UnixStream(Arc<Async<uds_windows::UnixStream>>);

    impl UnixStream {
        pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref().to_path_buf();
            // A local connect completes or fails at once; it still blocks,
            // so keep it off the runtime's threads.
            let stream =
                tokio::task::spawn_blocking(move || uds_windows::UnixStream::connect(path))
                    .await
                    .map_err(join_error)??;
            Self::from_std(stream)
        }

        fn from_std(stream: uds_windows::UnixStream) -> io::Result<Self> {
            Ok(Self(Arc::new(Async::new(stream)?)))
        }

        /// Split into halves that read and write independently.
        pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
            (OwnedReadHalf(self.0.clone()), OwnedWriteHalf(self.0))
        }
    }

    impl AsyncRead for UnixStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            poll_read(&self.0, cx, buf)
        }
    }

    impl AsyncWrite for UnixStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            poll_write(&self.0, cx, buf)
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            shutdown_write(&self.0)
        }
    }

    /// The read half of [`UnixStream::into_split`].
    pub struct OwnedReadHalf(Arc<Async<uds_windows::UnixStream>>);

    impl AsyncRead for OwnedReadHalf {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            poll_read(&self.0, cx, buf)
        }
    }

    /// The write half of [`UnixStream::into_split`]. Dropping it shuts down
    /// the write side, as tokio's does.
    pub struct OwnedWriteHalf(Arc<Async<uds_windows::UnixStream>>);

    impl AsyncWrite for OwnedWriteHalf {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            poll_write(&self.0, cx, buf)
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            shutdown_write(&self.0)
        }
    }

    impl Drop for OwnedWriteHalf {
        fn drop(&mut self) {
            let _ = self.0.get_ref().shutdown(Shutdown::Write);
        }
    }

    /// A listening AF_UNIX socket. As on Unix, binding fails if the path
    /// exists, and the socket file stays behind after the listener is dropped.
    pub struct UnixListener(Async<Listener>);

    impl UnixListener {
        pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let listener = uds_windows::UnixListener::bind(path)?;
            Ok(Self(Async::new(Listener(listener))?))
        }

        pub async fn accept(&self) -> io::Result<(UnixStream, uds_windows::SocketAddr)> {
            let (stream, addr) = self.0.read_with(|l| l.0.accept()).await?;
            Ok((UnixStream::from_std(stream)?, addr))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[tokio::test]
        async fn request_reply_with_half_close() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let server = tokio::spawn(async move {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut got = String::new();
                // Reads to EOF: the client's shutdown must half-close.
                s.read_to_string(&mut got).await.unwrap();
                s.write_all(format!("echo:{got}").as_bytes()).await.unwrap();
            });
            let mut c = UnixStream::connect(&path).await.unwrap();
            c.write_all(b"status").await.unwrap();
            c.shutdown().await.unwrap();
            let mut reply = String::new();
            c.read_to_string(&mut reply).await.unwrap();
            assert_eq!(reply, "echo:status");
            server.await.unwrap();
        }

        #[tokio::test]
        async fn split_halves_work_concurrently() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let server = tokio::spawn(async move {
                let (s, _) = listener.accept().await.unwrap();
                let (mut r, mut w) = s.into_split();
                let mut buf = [0u8; 4];
                r.read_exact(&mut buf).await.unwrap();
                w.write_all(&buf).await.unwrap();
            });
            let (mut r, mut w) = UnixStream::connect(&path).await.unwrap().into_split();
            let reader = tokio::spawn(async move {
                let mut buf = [0u8; 4];
                r.read_exact(&mut buf).await.unwrap();
                buf
            });
            w.write_all(b"ping").await.unwrap();
            assert_eq!(&reader.await.unwrap(), b"ping");
            server.await.unwrap();
        }

        #[tokio::test]
        async fn connect_to_missing_socket_fails() {
            let dir = tempfile::tempdir().unwrap();
            assert!(UnixStream::connect(dir.path().join("none.sock"))
                .await
                .is_err());
        }
    }
}
