use axum::extract::connect_info::Connected;
use axum::serve::IncomingStream;
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Notify;

/// The most connections a server keeps, if the system lets it have the files.
const SEATS: usize = 4096;
/// How many more there may be while those that were told to close do so.
const CLOSING: usize = 256;
/// Files kept for them, and for the database, the bucket and evaluations.
const OTHER_FILES: usize = CLOSING + 256;
const FEWEST_SEATS: usize = 64;
const BACKLOG: u32 = 4096;
const ONE_CLOSES: Duration = Duration::from_millis(20);
const NOT_ACCEPTED: Duration = Duration::from_millis(50);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Seat {
    closed: bool,
    waker: Option<Waker>,
    /// Its place among those that may be closed, or nothing while it may not.
    at: Option<u64>,
}

#[derive(Default)]
struct Seats {
    taken: usize,
    steps: u64,
    /// Those that may be closed for a new one, by when they did their last step.
    waiting: BTreeMap<u64, Arc<Mutex<Seat>>>,
}

struct Room {
    most: usize,
    closing: usize,
    seats: Mutex<Seats>,
    left: Notify,
}

impl Room {
    fn over(&self, many: usize) -> bool {
        locked(&self.seats).taken > many
    }

    fn close_the_oldest(&self) {
        let oldest = locked(&self.seats).waiting.pop_first();
        let Some((_, seat)) = oldest else {
            return;
        };
        let waker = {
            let mut seat = locked(&seat);
            seat.closed = true;
            seat.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Closes one for the one that came. Goes on only when most of those told to
    /// close have done so, and closes further ones when that takes too long.
    async fn make(&self) {
        if self.over(self.most) {
            self.close_the_oldest();
        }
        let most = self.most + self.closing;
        while self.over(most) {
            let left = async {
                while self.over(most) {
                    self.left.notified().await;
                }
            };
            if tokio::time::timeout(ONE_CLOSES, left).await.is_err() {
                self.close_the_oldest();
            }
        }
    }
}

/// The place of one connection among those a server keeps.
#[derive(Clone)]
struct Place {
    room: Arc<Room>,
    seat: Arc<Mutex<Seat>>,
}

impl Place {
    fn new(room: &Arc<Room>) -> Place {
        locked(&room.seats).taken += 1;
        Place {
            room: room.clone(),
            seat: Arc::default(),
        }
    }

    fn step(&self) {
        let mut seat = locked(&self.seat);
        if seat.closed {
            return;
        }
        let mut seats = locked(&self.room.seats);
        if let Some(before) = seat.at {
            seats.waiting.remove(&before);
        }
        seats.steps += 1;
        let now = seats.steps;
        seats.waiting.insert(now, self.seat.clone());
        seat.at = Some(now);
    }

    fn keep(&self) {
        if let Some(before) = locked(&self.seat).at.take() {
            locked(&self.room.seats).waiting.remove(&before);
        }
    }

    fn leave(&self) {
        self.keep();
        locked(&self.seat).closed = true;
        locked(&self.room.seats).taken -= 1;
        self.room.left.notify_one();
    }
}

/// Who is at the other end of a connection.
#[derive(Clone)]
pub struct Peer {
    pub address: SocketAddr,
    place: Place,
}

impl Peer {
    /// Something happened on the connection, so others are closed before it.
    pub(crate) fn step(&self) {
        self.place.step();
    }

    /// The connection is not closed for a new one until its next step.
    pub(crate) fn keep(&self) {
        self.place.keep();
    }
}

impl Connected<IncomingStream<'_, Listener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, Listener>) -> Peer {
        Peer {
            address: *stream.remote_addr(),
            place: stream.io().place.clone(),
        }
    }
}

/// A connection with its place. Closed for a new one it reads as if the client
/// had gone.
pub struct Guest {
    stream: TcpStream,
    place: Place,
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.place.leave();
    }
}

impl AsyncRead for Guest {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        {
            let mut seat = locked(&self.place.seat);
            if seat.closed {
                return Poll::Ready(Ok(()));
            }
            if !seat
                .waker
                .as_ref()
                .is_some_and(|waker| waker.will_wake(context.waker()))
            {
                seat.waker = Some(context.waker().clone());
            }
        }
        Pin::new(&mut self.stream).poll_read(context, into)
    }
}

impl AsyncWrite for Guest {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        from: &[u8],
    ) -> Poll<io::Result<usize>> {
        if locked(&self.place.seat).closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut self.stream).poll_write(context, from)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        from: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if locked(&self.place.seat).closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut self.stream).poll_write_vectored(context, from)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// Raises the limit of open files to what the system allows and says how many
/// connections that leaves room for.
fn seats() -> usize {
    let mut bounds = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let files = unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut bounds) != 0 {
            return FEWEST_SEATS;
        }
        let soft = bounds.rlim_cur;
        bounds.rlim_cur = bounds.rlim_max.min((SEATS + OTHER_FILES) as u64).max(soft);
        if libc::setrlimit(libc::RLIMIT_NOFILE, &bounds) == 0 {
            bounds.rlim_cur
        } else {
            soft
        }
    };
    usize::try_from(files)
        .unwrap_or(usize::MAX)
        .saturating_sub(OTHER_FILES)
        .clamp(FEWEST_SEATS, SEATS)
}

/// Accepts connections and keeps a bounded number of them. When there is no
/// place for one more, the one whose last step is longest ago is closed for it.
pub struct Listener {
    tcp: TcpListener,
    room: Arc<Room>,
}

impl Listener {
    pub fn bind(address: SocketAddr) -> io::Result<Listener> {
        Listener::with(address, seats(), CLOSING)
    }

    fn with(address: SocketAddr, most: usize, closing: usize) -> io::Result<Listener> {
        let socket = match address {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        socket.set_reuseaddr(true)?;
        socket.bind(address)?;
        Ok(Listener {
            tcp: socket.listen(BACKLOG)?,
            room: Arc::new(Room {
                most,
                closing,
                seats: Mutex::default(),
                left: Notify::new(),
            }),
        })
    }
}

impl axum::serve::Listener for Listener {
    type Io = Guest;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Guest, SocketAddr) {
        loop {
            let (stream, address) = match self.tcp.accept().await {
                Ok(accepted) => accepted,
                Err(_) => {
                    self.room.close_the_oldest();
                    tokio::time::sleep(NOT_ACCEPTED).await;
                    continue;
                }
            };
            let guest = Guest {
                stream,
                place: Place::new(&self.room),
            };
            self.room.make().await;
            guest.place.step();
            return (guest, address);
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;
    use axum::routing::get;
    use axum::Router;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const HEAD: &[u8] = b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";

    async fn asked(address: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(address).await.expect("connects");
        let head = String::from_utf8_lossy(HEAD).replacen("/ ", &format!("{path} "), 1);
        stream.write_all(head.as_bytes()).await.expect("sends");
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        answer
    }

    /// Four places, one of them kept by a request that is not to be closed:
    /// whoever says nothing goes for whoever comes later.
    #[tokio::test]
    async fn a_full_server_closes_the_connection_that_did_nothing_for_longest() {
        let listener =
            Listener::with("127.0.0.1:0".parse().expect("an address"), 4, 0).expect("binds");
        let address = axum::serve::Listener::local_addr(&listener).expect("an address");
        let room = listener.room.clone();
        let kept = |ConnectInfo(peer): ConnectInfo<Peer>| async move {
            peer.keep();
            tokio::time::sleep(Duration::from_millis(700)).await;
            "kept"
        };
        let app = Router::new()
            .route("/", get(|| async { "served" }))
            .route("/kept", get(kept));
        let service = app.into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let kept = tokio::spawn(asked(address, "/kept"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut silent = Vec::new();
        for _ in 0..30 {
            let mut stream = TcpStream::connect(address).await.expect("connects");
            stream.write_all(&HEAD[..9]).await.expect("sends");
            silent.push(stream);
        }
        assert!(asked(address, "/").await.ends_with("served"));
        assert!(kept.await.expect("answers").ends_with("kept"));
        assert!(!room.over(4));
        let mut byte = [0];
        let first = silent[0].read(&mut byte);
        let first = tokio::time::timeout(Duration::from_secs(2), first).await;
        assert!(matches!(first, Ok(Ok(0) | Err(_))));
    }
}
