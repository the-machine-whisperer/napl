use axum::extract::connect_info::Connected;
use axum::serve::IncomingStream;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit};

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
/// How long a connection of somebody let in is at work, and how many bytes have
/// to go through it to be so for that long again.
const AT_WORK: Duration = Duration::from_secs(5);
const MOVED: usize = 4096;
/// A connection at work for longer than this is not looked at again.
const LONG_ENOUGH: Duration = Duration::from_secs(4);
/// How many connections of one caller are at work at once. More are idle ones.
const AT_WORK_EACH: usize = 64;
/// A connection that an ending keeps is not closed for a new one: so many of
/// them in all, an eighth of the places, and of them so many that count for one
/// org or for one who only leaves. More are idle ones.
const KEPT_SHARE: usize = 8;
const KEPT_EACH_SHARE: usize = 64;
const FEWEST_KEPT: usize = 4;
/// After so many refused requests in a row a connection is closed before any
/// other. One is what a client with an old token gets before it asks for a new.
const REFUSED_IN_A_ROW: u8 = 2;
/// After so many the next one of a full server waits its turn.
const REFUSED_TO_WAIT: u8 = 1;

/// How many connections may be kept in all, and for one, of a server with so many
/// places.
fn kept_bounds(most: usize) -> (usize, usize) {
    let all = (most / KEPT_SHARE).max(FEWEST_KEPT);
    (all, (most / KEPT_EACH_SHARE).max(FEWEST_KEPT))
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whose work goes on on a connection, and what went through since it was last
/// found to be at work.
struct Work {
    whose: String,
    moved: usize,
}

/// Whether it is neither refused again and again nor waiting its turn, when it
/// became idle or when it will be (until then it is at work), and a number that
/// tells two of the same moment apart. The first is what is closed first.
type IdleSince = (bool, Instant, u64);

#[derive(Default)]
struct Seat {
    closed: bool,
    waker: Option<Waker>,
    /// Its place among those that may be closed, or nothing while it may not.
    at: Option<IdleSince>,
    work: Option<Work>,
    /// Whom it counts for while it is kept.
    kept: Option<String>,
    /// How many of its last requests in a row were refused.
    refused: u8,
    /// Its request waits its turn, and nothing has been done with it.
    queued: bool,
    /// The turn its request had, until the caller is let in or it is answered.
    turn: Option<OwnedSemaphorePermit>,
}

#[derive(Default)]
struct Seats {
    taken: usize,
    steps: u64,
    /// Those that may be closed for a new one. Whoever is idle for longest comes
    /// first, and whoever is at work after everybody idle.
    waiting: BTreeMap<IdleSince, Arc<Mutex<Seat>>>,
    /// Whose connections are at work, and how many each caller has among them.
    at_work: BTreeMap<IdleSince, String>,
    at_work_for: HashMap<String, usize>,
    /// How many are kept, and how many for each who has some.
    kept: usize,
    kept_for: HashMap<String, usize>,
}

impl Seats {
    fn place(&mut self, seat: &mut Seat, whole: &Arc<Mutex<Seat>>, idle: Instant) -> IdleSince {
        self.leave(seat);
        self.steps += 1;
        let spared = !seat.queued && seat.refused < REFUSED_IN_A_ROW;
        let at = (spared, idle, self.steps);
        self.waiting.insert(at, whole.clone());
        seat.at = Some(at);
        at
    }

    fn leave(&mut self, seat: &mut Seat) {
        if let Some(before) = seat.at.take() {
            self.waiting.remove(&before);
            if let Some(whose) = self.at_work.remove(&before) {
                one_less(&mut self.at_work_for, &whose);
            }
        }
        if let Some(whose) = seat.kept.take() {
            self.kept -= 1;
            one_less(&mut self.kept_for, &whose);
        }
    }

    /// Takes a connection from those that may be closed, if there is room among
    /// those that are kept. Else it stays where it is, as idle as before.
    fn keep(&mut self, seat: &mut Seat, whose: &str, most: usize) {
        let (all, each) = kept_bounds(most);
        let theirs = self.kept_for.get(whose).copied().unwrap_or(0);
        if self.kept >= all || theirs >= each {
            return;
        }
        self.leave(seat);
        seat.kept = Some(whose.to_string());
        self.kept += 1;
        self.kept_for.insert(whose.to_string(), theirs + 1);
    }

    /// Lets a connection be at work until then. When too many are, it is idle.
    fn work(
        &mut self,
        seat: &mut Seat,
        whole: &Arc<Mutex<Seat>>,
        work: Work,
        until: Instant,
        most: usize,
    ) {
        let now = Instant::now();
        self.leave(seat);
        while self
            .at_work
            .first_key_value()
            .is_some_and(|(at, _)| at.1 <= now)
        {
            if let Some((_, whose)) = self.at_work.pop_first() {
                one_less(&mut self.at_work_for, &whose);
            }
        }
        let theirs = self.at_work_for.get(&work.whose).copied().unwrap_or(0);
        if theirs == AT_WORK_EACH || self.at_work.len() >= most / 2 {
            seat.work = None;
            self.place(seat, whole, now);
            return;
        }
        let at = self.place(seat, whole, until);
        self.at_work.insert(at, work.whose.clone());
        self.at_work_for.insert(work.whose.clone(), theirs + 1);
        seat.work = Some(Work { moved: 0, ..work });
    }
}

fn one_less(among: &mut HashMap<String, usize>, whose: &str) {
    if let Some(theirs) = among.get_mut(whose) {
        *theirs -= 1;
        if *theirs == 0 {
            among.remove(whose);
        }
    }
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

    /// Whatever it was at work for is over, and it is idle from now on.
    fn step(&self) {
        let mut seat = locked(&self.seat);
        seat.work = None;
        seat.queued = false;
        if !seat.closed {
            locked(&self.room.seats).place(&mut seat, &self.seat, Instant::now());
        }
    }

    /// Whether the request has to wait its turn. If so the connection is closed
    /// for a new one before those that do not wait.
    fn queue(&self) -> bool {
        let mut seat = locked(&self.seat);
        if seat.closed || seat.refused < REFUSED_TO_WAIT {
            return false;
        }
        let mut seats = locked(&self.room.seats);
        if seats.taken < self.room.most {
            return false;
        }
        seat.queued = true;
        seats.place(&mut seat, &self.seat, Instant::now());
        true
    }

    /// The same, but it is not to be closed at all, if there is room for it among
    /// those that are kept.
    fn keep(&self, whose: &str) {
        let mut seat = locked(&self.seat);
        seat.work = None;
        seat.turn = None;
        if !seat.closed {
            locked(&self.room.seats).keep(&mut seat, whose, self.room.most);
        }
    }

    fn works(&self, whose: &str, lasts: Duration) {
        let mut seat = locked(&self.seat);
        seat.turn = None;
        if !seat.closed {
            seat.refused = 0;
            let whose = whose.to_string();
            self.go_on(&mut seat, Work { whose, moved: 0 }, lasts);
        }
    }

    fn go_on(&self, seat: &mut Seat, work: Work, lasts: Duration) {
        let until = Instant::now() + lasts;
        locked(&self.room.seats).work(seat, &self.seat, work, until, self.room.most);
    }

    /// The request is answered. Who was at work is so while the answer goes out.
    fn answered(&self, refused: bool) {
        let mut seat = locked(&self.seat);
        seat.turn = None;
        match seat.work.take().filter(|_| !seat.closed) {
            Some(work) => self.go_on(&mut seat, work, AT_WORK),
            None => {
                seat.refused = match refused {
                    true => seat.refused.saturating_add(1),
                    false => 0,
                };
                drop(seat);
                self.step();
            }
        }
    }

    /// So many bytes went through. Only for who is at work does that count.
    fn moved(&self, bytes: usize) {
        let mut seat = locked(&self.seat);
        let long = Instant::now() + LONG_ENOUGH;
        let idle_soon = !seat.closed && seat.at.is_some_and(|at| at.1 < long);
        let Some(work) = &mut seat.work else {
            return;
        };
        work.moved += bytes;
        if work.moved >= MOVED && idle_soon {
            if let Some(work) = seat.work.take() {
                self.go_on(&mut seat, work, AT_WORK);
            }
        }
    }

    fn wrote(&self, written: &Poll<io::Result<usize>>) {
        if let Poll::Ready(Ok(bytes)) = written {
            self.moved(*bytes);
        }
    }

    fn leave(&self) {
        {
            let mut seat = locked(&self.seat);
            seat.closed = true;
            seat.work = None;
            seat.turn = None;
            let mut seats = locked(&self.room.seats);
            seats.leave(&mut seat);
            seats.taken -= 1;
        }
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
    /// A request began on the connection, so idle ones are closed before it.
    pub(crate) fn step(&self) {
        self.place.step();
    }

    /// The caller of the request was let in: the connection is at work, and is
    /// closed after every idle one, for a while and for as long as bytes go
    /// through it.
    pub(crate) fn works(&self, whose: &str) {
        self.place.works(whose, AT_WORK);
    }

    /// The same for a request that waits before it answers.
    pub(crate) fn waits(&self, whose: &str, longest: Duration) {
        self.place.works(whose, longest + AT_WORK);
    }

    /// Whether the server has no place left and the connection was refused just
    /// before, so that its request waits while others are answered.
    pub(crate) fn crowds(&self) -> bool {
        self.place.queue()
    }

    /// The wait of the request is over: its connection is idle from now on, and
    /// the turn is held until the caller is let in or the request is answered.
    pub(crate) fn has_its_turn(&self, turn: Option<OwnedSemaphorePermit>) {
        self.place.step();
        locked(&self.place.seat).turn = turn;
    }

    /// The caller of the request is known and let in: its turn is given back.
    pub(crate) fn gives_back_its_turn(&self) {
        locked(&self.place.seat).turn = None;
    }

    /// The request is answered, and whether it was refused.
    pub(crate) fn answered(&self, refused: bool) {
        self.place.answered(refused);
    }

    /// The connection waits for an ending: it is not closed for a new one until its
    /// next step, unless so many are kept already, in all or for `whose`.
    pub(crate) fn keep(&self, whose: &str) {
        self.place.keep(whose);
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
/// had gone, and it can be neither written to nor flushed.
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
        let before = into.filled().len();
        let read = Pin::new(&mut self.stream).poll_read(context, into);
        self.place.moved(into.filled().len() - before);
        read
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
        let written = Pin::new(&mut self.stream).poll_write(context, from);
        self.place.wrote(&written);
        written
    }

    /// hyper reads no further while more has come than the request it answers,
    /// so it does not find out there that it was told to close. It flushes
    /// whenever the connection is woken, and fails there.
    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if locked(&self.place.seat).closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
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
        let written = Pin::new(&mut self.stream).poll_write_vectored(context, from);
        self.place.wrote(&written);
        written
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
/// place for one more, the one that is idle for longest is closed for it, of
/// those refused again and again first.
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
    use axum::extract::{ConnectInfo, Path};
    use axum::routing::get;
    use axum::Router;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::sync::Semaphore;

    const HEAD: &[u8] = b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";

    async fn asked(address: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(address).await.expect("connects");
        let head = String::from_utf8_lossy(HEAD).replacen("/ ", &format!("{path} "), 1);
        stream.write_all(head.as_bytes()).await.expect("sends");
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        answer
    }

    /// Six places, one of them kept by a request that is not to be closed and one
    /// by a request at work: whoever says nothing goes for whoever comes later.
    #[tokio::test]
    async fn a_full_server_closes_the_connection_that_did_nothing_for_longest() {
        let listener =
            Listener::with("127.0.0.1:0".parse().expect("an address"), 6, 0).expect("binds");
        let address = axum::serve::Listener::local_addr(&listener).expect("an address");
        let room = listener.room.clone();
        let kept = |ConnectInfo(peer): ConnectInfo<Peer>| async move {
            peer.keep("an org");
            tokio::time::sleep(Duration::from_millis(700)).await;
            "kept"
        };
        let works = |ConnectInfo(peer): ConnectInfo<Peer>| async move {
            peer.works("a person");
            tokio::time::sleep(Duration::from_millis(700)).await;
            "worked"
        };
        let app = Router::new()
            .route("/", get(|| async { "served" }))
            .route("/kept", get(kept))
            .route("/works", get(works));
        let service = app.into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let kept = tokio::spawn(asked(address, "/kept"));
        let works = tokio::spawn(asked(address, "/works"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut silent = Vec::new();
        for _ in 0..30 {
            let mut stream = TcpStream::connect(address).await.expect("connects");
            stream.write_all(&HEAD[..9]).await.expect("sends");
            silent.push(stream);
        }
        assert!(asked(address, "/").await.ends_with("served"));
        assert!(kept.await.expect("answers").ends_with("kept"));
        assert!(works.await.expect("answers").ends_with("worked"));
        assert!(!room.over(6));
        let mut byte = [0];
        let first = silent[0].read(&mut byte);
        let first = tokio::time::timeout(Duration::from_secs(2), first).await;
        assert!(matches!(first, Ok(Ok(0) | Err(_))));
    }

    /// Six places: one connection that says nothing more, then one refused twice.
    /// For whoever comes next the refused one goes first, although it was idle
    /// for a shorter time.
    #[tokio::test]
    async fn a_connection_refused_twice_is_closed_before_one_idle_for_longer() {
        let listener =
            Listener::with("127.0.0.1:0".parse().expect("an address"), 6, 0).expect("binds");
        let address = axum::serve::Listener::local_addr(&listener).expect("an address");
        let refused = |ConnectInfo(peer): ConnectInfo<Peer>| async move {
            peer.step();
            peer.answered(true);
            "refused"
        };
        let app = Router::new()
            .route("/", get(|| async { "served" }))
            .route("/refused", get(refused));
        let service = app.into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let mut silent = Vec::new();
        for _ in 0..4 {
            let mut stream = TcpStream::connect(address).await.expect("connects");
            stream.write_all(&HEAD[..9]).await.expect("sends");
            silent.push(stream);
        }
        let mut twice = TcpStream::connect(address).await.expect("connects");
        let head = "GET /refused HTTP/1.1\r\nhost: x\r\n\r\n";
        let mut some = [0; 512];
        for _ in 0..2 {
            twice.write_all(head.as_bytes()).await.expect("sends");
            assert!(twice.read(&mut some).await.expect("answers") > 0);
        }
        let last = TcpStream::connect(address).await.expect("connects");
        assert!(asked(address, "/").await.ends_with("served"));
        let closed = tokio::time::timeout(Duration::from_secs(2), twice.read(&mut some)).await;
        assert!(matches!(closed, Ok(Ok(0) | Err(_))));
        let still = tokio::time::timeout(Duration::from_millis(200), silent[0].read(&mut some));
        assert!(still.await.is_err());
        drop(last);
    }

    /// Six places: four connections that say nothing more, then one refused once
    /// whose next request waits its turn. For whoever comes next the waiting one
    /// goes first, although it was idle for a shorter time.
    #[tokio::test]
    async fn a_connection_that_waits_its_turn_is_closed_before_one_idle_for_longer() {
        let listener =
            Listener::with("127.0.0.1:0".parse().expect("an address"), 6, 0).expect("binds");
        let address = axum::serve::Listener::local_addr(&listener).expect("an address");
        let refused = |ConnectInfo(peer): ConnectInfo<Peer>| async move {
            peer.step();
            if peer.crowds() {
                tokio::time::sleep(Duration::from_secs(20)).await;
                peer.has_its_turn(None);
            }
            peer.answered(true);
            "refused"
        };
        let app = Router::new()
            .route("/", get(|| async { "served" }))
            .route("/refused", get(refused));
        let service = app.into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let mut silent = Vec::new();
        for _ in 0..4 {
            let mut stream = TcpStream::connect(address).await.expect("connects");
            stream.write_all(&HEAD[..9]).await.expect("sends");
            silent.push(stream);
        }
        let mut waits = TcpStream::connect(address).await.expect("connects");
        let head = "GET /refused HTTP/1.1\r\nhost: x\r\n\r\n";
        let mut some = [0; 512];
        waits.write_all(head.as_bytes()).await.expect("sends");
        assert!(waits.read(&mut some).await.expect("answers") > 0);
        let last = TcpStream::connect(address).await.expect("connects");
        tokio::time::sleep(Duration::from_millis(100)).await;
        waits.write_all(head.as_bytes()).await.expect("sends");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(asked(address, "/").await.ends_with("served"));
        let closed = tokio::time::timeout(Duration::from_secs(2), waits.read(&mut some)).await;
        assert!(matches!(closed, Ok(Ok(0) | Err(_))));
        let still = tokio::time::timeout(Duration::from_millis(200), silent[0].read(&mut some));
        assert!(still.await.is_err());
        drop(last);
    }

    /// Six places, five of them taken by what cannot be closed and the last by a
    /// connection whose request is being answered and from which more has come
    /// since: hyper reads no further from it then. For the next caller it is told
    /// to close.
    #[tokio::test]
    async fn a_connection_told_to_close_gives_its_place_back_while_it_is_answered() {
        let listener =
            Listener::with("127.0.0.1:0".parse().expect("an address"), 6, 0).expect("binds");
        let address = axum::serve::Listener::local_addr(&listener).expect("an address");
        let room = listener.room.clone();
        let begun = Arc::new(Notify::new());
        let answering = begun.clone();
        let slow = move || async move {
            answering.notify_one();
            tokio::time::sleep(Duration::from_secs(20)).await;
            "answered"
        };
        let app = Router::new()
            .route("/", get(|| async { "served" }))
            .route("/slow", get(slow));
        let service = app.into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let _others: Vec<Place> = (0..5).map(|_| Place::new(&room)).collect();
        let mut busy = TcpStream::connect(address).await.expect("connects");
        let head = b"GET /slow HTTP/1.1\r\nhost: x\r\n\r\n";
        busy.write_all(head).await.expect("sends");
        begun.notified().await;
        busy.write_all(head).await.expect("sends more");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let next = tokio::time::timeout(Duration::from_secs(1), asked(address, "/")).await;
        assert!(next
            .expect("the next caller is answered")
            .ends_with("served"));
        let free = async {
            while room.over(5) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let free = tokio::time::timeout(Duration::from_secs(1), free).await;
        free.expect("its place is free");
        let mut answer = Vec::new();
        let gone = busy.read_to_end(&mut answer);
        let gone = tokio::time::timeout(Duration::from_secs(1), gone).await;
        assert!(gone.is_ok() && answer.is_empty(), "the answer was dropped");
    }

    #[tokio::test]
    async fn only_who_was_just_refused_waits_and_only_on_a_full_server() {
        let listener =
            Listener::with("127.0.0.1:0".parse().expect("an address"), 6, 0).expect("binds");
        let address = axum::serve::Listener::local_addr(&listener).expect("an address");
        let place = Place::new(&listener.room);
        let peer = Peer { address, place };
        peer.step();
        peer.answered(true);
        peer.step();
        assert!(!peer.crowds(), "there are places");
        let _others: Vec<Place> = (0..5).map(|_| Place::new(&listener.room)).collect();
        assert!(peer.crowds());
        let turns = Arc::new(Semaphore::new(1));
        let turn = || turns.clone().try_acquire_owned().ok();
        peer.has_its_turn(turn());
        assert_eq!(turns.available_permits(), 0);
        peer.answered(true);
        assert_eq!(turns.available_permits(), 1, "answered");
        for let_in in [Peer::works, Peer::keep] {
            peer.has_its_turn(turn());
            let_in(&peer, "a person");
            assert_eq!(turns.available_permits(), 1, "let in");
        }
        peer.has_its_turn(turn());
        peer.gives_back_its_turn();
        assert_eq!(turns.available_permits(), 1, "given back");
        peer.works("a person");
        assert!(!peer.crowds(), "let in");
        peer.answered(false);
        peer.step();
        assert!(!peer.crowds(), "served");
    }

    /// Of 64 places eight may be kept, and four for one. Six of each of three
    /// wait for an ending while a crowd takes every place.
    #[tokio::test]
    async fn only_so_many_who_wait_for_an_ending_are_kept() {
        assert_eq!(kept_bounds(SEATS), (512, 64));
        let listener =
            Listener::with("127.0.0.1:0".parse().expect("an address"), 64, 0).expect("binds");
        let address = axum::serve::Listener::local_addr(&listener).expect("an address");
        assert_eq!(kept_bounds(listener.room.most), (8, 4));
        let kept = |ConnectInfo(peer): ConnectInfo<Peer>, Path(whose): Path<String>| async move {
            peer.keep(&whose);
            tokio::time::sleep(Duration::from_millis(900)).await;
            "kept"
        };
        let app = Router::new().route("/kept/{whose}", get(kept));
        let service = app.into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, service).await });
        let mut waiting = Vec::new();
        for whose in ["a", "b", "c"] {
            for _ in 0..6 {
                let path = format!("/kept/{whose}");
                waiting.push((
                    whose,
                    tokio::spawn(async move { asked(address, &path).await }),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let mut silent = Vec::new();
        for _ in 0..200 {
            let mut stream = TcpStream::connect(address).await.expect("connects");
            stream.write_all(&HEAD[..9]).await.expect("sends");
            silent.push(stream);
        }
        let mut served = HashMap::new();
        for (whose, one) in waiting {
            if one.await.expect("answers").ends_with("kept") {
                *served.entry(whose).or_insert(0) += 1;
            }
        }
        assert_eq!(served, HashMap::from([("a", 4), ("b", 4)]));
    }
}
