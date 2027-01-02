use crate::auth::{counted_for, Caller, Credential, Role};
use crate::db::{db_err, silent, Conn, Db, SILENT};
use crate::device::KEPT_USED;
use crate::hold::{Access, Hold};
use crate::listener::Peer;
use crate::wire::{project_absent, unauthenticated, unavailable, SyncError};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

const ASKED_AT_ONCE: usize = 500;
/// How many more questions may wait for the next statement.
const QUESTIONS: usize = 4096;
/// How long a request waits to be told who asks.
const WHO_WAIT: Duration = Duration::from_secs(5);
const TURNS_SIGNED_IN: usize = 2;
const TURNS_OF_A_TOKEN: usize = 1;
const TURNS_TO_LEAVE: usize = 2;
/// How many removals and changes of one org are at the database at once, however
/// many names ask: the others of the server need connections of endings too.
const TURNS_OF_AN_ORG: usize = 4;
const LINE: usize = 50;
const JOINED: usize = 500;
const LINE_WAIT: Duration = Duration::from_secs(10);
const THREADS: usize = 2;

/// Threads that do nothing but endings. An ending goes to the database and back
/// dozens of times, and each time would wait behind whatever a crowd has the
/// other threads do.
fn threads() -> &'static Runtime {
    static THREADS_OF_ENDINGS: OnceLock<Runtime> = OnceLock::new();
    THREADS_OF_ENDINGS.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(THREADS)
            .thread_name("endings")
            .enable_all()
            .build()
            .expect("the system gives threads for endings")
    })
}

/// What a request that may be an ending came with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Came {
    SignIn,
    Browser,
    Token,
    UsedRefresh,
}

/// Who asks for an ending, and what they are in the project it is about, all
/// read in one statement.
#[derive(Debug, Clone)]
pub(crate) struct Asker {
    pub came: Came,
    /// The person, or the root of a token.
    pub name: String,
    pub chain: String,
    /// The org of a token, or of a person's membership of the project.
    pub org: Option<String>,
    /// The org the sign-in is limited to, or that of a grant.
    limit: Option<String>,
    /// Whether an ending that changes a member is about somebody who is one.
    pub about_a_member: bool,
    /// Whether it is a token that was made with a token.
    second_hand: bool,
    /// By how many turns its chain has moved on since a refresh token was used.
    behind: i64,
    hash: String,
    expired: bool,
    role: Option<Role>,
    hold: Hold,
}

impl Asker {
    /// The caller, as `caller` and the project's gate would find them.
    pub(crate) fn caller(&self, access: Access) -> Result<Caller, SyncError> {
        if self.expired || !matches!(self.came, Came::SignIn | Came::Token) {
            return Err(unauthenticated());
        }
        let (org, role) = self.org.clone().zip(self.role).ok_or_else(project_absent)?;
        self.hold.allow(access)?;
        let hash = self.hash.clone();
        let (actor, credential) = match self.came {
            Came::Token => (
                format!("token:{}", &hash[..8]),
                Credential::Grant {
                    hash,
                    root: self.name.clone(),
                },
            ),
            _ => (self.name.clone(), Credential::Session(hash)),
        };
        Ok(Caller {
            org,
            actor,
            role,
            credential,
            limit: self.limit.clone(),
        })
    }

    /// Whether it is a used refresh token its chain still knows.
    pub(crate) fn reuses(&self) -> bool {
        self.came == Came::UsedRefresh && self.behind <= KEPT_USED
    }

    /// The lines a removal or a change of a member waits in, one after the other,
    /// how many of each go at once and how many may stand in it. What is done with
    /// a token waits apart from what its maker does signed in. The first line is
    /// that of the name together with its limit, so nobody who holds the name in
    /// another org stands in it. The second is that of the project's org, which
    /// one owner fills with as many names as they like and nobody else.
    fn lines_to_a_member(&self) -> Vec<Wanted> {
        let (kind, at_once) = match self.came {
            Came::Token => ("token", TURNS_OF_A_TOKEN),
            _ => ("person", TURNS_SIGNED_IN),
        };
        let whose = counted_for(&self.name, self.limit.as_deref());
        let org = self.org.as_deref().unwrap_or_default();
        vec![
            (format!("{kind} {whose}"), at_once, LINE),
            (format!("org {org}"), TURNS_OF_AN_ORG, usize::MAX),
        ]
    }

    /// The same for what ends the very thing it came with. Whoever holds a token
    /// can make others without end, so those wait in a line of their own, and so
    /// does whatever a sign-in can make many of. The first of each line takes
    /// turns with the first of the others.
    fn lines_to_leave(&self) -> Vec<Wanted> {
        let (kind, at_once) = match (self.came, self.second_hand) {
            (Came::SignIn | Came::UsedRefresh, _) => ("sign-ins", TURNS_TO_LEAVE),
            (Came::Browser, _) => ("browsers", 1),
            (Came::Token, false) => ("first tokens", 1),
            (Came::Token, true) => ("made tokens", 1),
        };
        let whose = counted_for(&self.name, self.limit.as_deref());
        vec![
            (format!("{kind} {whose}"), at_once, LINE),
            (format!("leaves {whose}"), TURNS_TO_LEAVE, LINE),
        ]
    }

    /// Whom its connection counts for while a removal or a change of a member that
    /// has its turn is carried out: the org of the project it asks about.
    fn kept_to_change(&self) -> String {
        format!("changes {}", self.org.as_deref().unwrap_or_default())
    }

    /// The same while it waits for what ends the very thing it came with: the org
    /// of a token or of a limited sign-in. A sign-in without a limit asks about no
    /// project, and is counted by itself.
    fn kept_to_leave(&self) -> String {
        match &self.limit {
            Some(org) => format!("leaves {org}"),
            None => format!("alone {}", self.name),
        }
    }

    /// What it ends when it ends itself. The same thing is ended once, however
    /// many ask for it.
    fn itself(&self) -> String {
        match self.came {
            Came::SignIn => format!("sign-out {}", self.chain),
            Came::UsedRefresh => format!("reuse {}", self.chain),
            Came::Browser | Came::Token => self.hash.clone(),
        }
    }
}

/// A line to wait in: whose, how many of it go at once and how many may stand in
/// it.
type Wanted = (String, usize, usize);

struct Question {
    hash: String,
    project: String,
    member: String,
    reply: oneshot::Sender<Result<Option<Asker>, SyncError>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Line {
    inside: usize,
    turns: Arc<Semaphore>,
}

type Lines = Arc<Mutex<HashMap<String, Line>>>;

/// A place in somebody's line, given back when it is dropped.
struct InLine {
    lines: Lines,
    whose: String,
}

impl Drop for InLine {
    fn drop(&mut self) {
        let mut lines = locked(&self.lines);
        if let Some(line) = lines.get_mut(&self.whose) {
            line.inside -= 1;
            if line.inside == 0 {
                lines.remove(&self.whose);
            }
        }
    }
}

struct Turn {
    _turn: OwnedSemaphorePermit,
    _place: InLine,
}

fn too_many() -> SyncError {
    unavailable("too many endings by one caller are waiting")
}

/// Waits through the lines of an ending, in all no longer than one may take.
async fn turns(lines: &Lines, through: Vec<Wanted>) -> Result<Vec<Turn>, SyncError> {
    let waiting = async {
        let mut got = Vec::new();
        for line in through {
            got.push(turn(lines, line).await?);
        }
        Ok(got)
    };
    tokio::time::timeout(LINE_WAIT, waiting)
        .await
        .map_err(|_| too_many())?
}

async fn turn(lines: &Lines, (whose, at_once, holds): Wanted) -> Result<Turn, SyncError> {
    let (turns, place) = {
        let mut open = locked(lines);
        let line = open.entry(whose.clone()).or_insert_with(|| Line {
            inside: 0,
            turns: Arc::new(Semaphore::new(at_once)),
        });
        if line.inside == holds {
            return Err(too_many());
        }
        line.inside += 1;
        let place = InLine {
            lines: lines.clone(),
            whose,
        };
        (line.turns.clone(), place)
    };
    let permit = turns.acquire_owned().await.map_err(db_err)?;
    Ok(Turn {
        _turn: permit,
        _place: place,
    })
}

type Joined = Arc<Mutex<HashMap<String, Vec<oneshot::Sender<Result<(), SyncError>>>>>>;

/// An ending others may join until it is over, or until it comes to nothing. It
/// takes its entry once: whatever stands under its key later is somebody else's.
struct UnderWay {
    joined: Joined,
    what: String,
    taken: AtomicBool,
}

impl UnderWay {
    fn waiting(&self) -> Vec<oneshot::Sender<Result<(), SyncError>>> {
        if self.taken.swap(true, Ordering::Relaxed) {
            return Vec::new();
        }
        locked(&self.joined).remove(&self.what).unwrap_or_default()
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        self.waiting();
    }
}

/// Joins the ending of a thing, or begins it when nobody has.
fn join(
    joined: &Joined,
    what: String,
    reply: oneshot::Sender<Result<(), SyncError>>,
) -> Result<Option<UnderWay>, SyncError> {
    let mut all = locked(joined);
    let Some(waiting) = all.get_mut(&what) else {
        all.insert(what.clone(), vec![reply]);
        return Ok(Some(UnderWay {
            joined: joined.clone(),
            what,
            taken: AtomicBool::new(false),
        }));
    };
    if waiting.len() == JOINED {
        waiting.retain(|one| !one.is_closed());
    }
    if waiting.len() == JOINED {
        return Err(too_many());
    }
    waiting.push(reply);
    Ok(None)
}

/// Asks the database, or says nothing when its process says nothing. The
/// connection is closed then, so that the next one can be opened at once.
async fn look_up(db: &Db, batch: &[Question]) -> Result<Option<Vec<Option<Asker>>>, SyncError> {
    let conn = db.conn().await?;
    match tokio::time::timeout(SILENT, ask(&conn, batch)).await {
        Ok(answers) => answers.map(Some),
        Err(_) => {
            eprintln!("database error: the connection that finds out who asks fell silent");
            conn.close();
            Ok(None)
        }
    }
}

async fn ask(conn: &Conn, batch: &[Question]) -> Result<Vec<Option<Asker>>, SyncError> {
    let column = |of: fn(&Question) -> &str| batch.iter().map(of).collect::<Vec<&str>>();
    let rows = conn
        .query(
            "select asked, came, name, chain, org, behind, expired, role, frozen, suspended, about_a_member, second_hand, limited_to \
             from who_asks($1, $2, $3)",
            &[
                &column(|one| &one.hash),
                &column(|one| &one.project),
                &column(|one| &one.member),
            ],
        )
        .await
        .map_err(db_err)?;
    let mut found: Vec<Option<Asker>> = batch.iter().map(|_| None).collect();
    for row in rows {
        let at = usize::try_from(row.get::<_, i64>(0) - 1).unwrap_or(usize::MAX);
        let came = match row.get(1) {
            "session" => Came::SignIn,
            "browser" => Came::Browser,
            "token" => Came::Token,
            _ => Came::UsedRefresh,
        };
        if let Some((slot, question)) = found.get_mut(at).zip(batch.get(at)) {
            let org: Option<String> = row.get(4);
            let limit = match came {
                Came::Token => org.clone(),
                _ => row.get(12),
            };
            *slot = Some(Asker {
                came,
                name: row.get(2),
                chain: row.get(3),
                org,
                limit,
                behind: row.get(5),
                hash: question.hash.clone(),
                expired: row.get(6),
                role: row.get::<_, Option<&str>>(7).and_then(Role::parse),
                hold: Hold {
                    frozen: row.get(8),
                    suspended: row.get(9),
                    used_bytes: 0,
                    quota_bytes: None,
                },
                about_a_member: row.get(10),
                second_hand: row.get(11),
            });
        }
    }
    Ok(found)
}

/// Finds out who asks, for everybody who waits at once, on a connection of its
/// own. However many come with something that does not hold, they make the
/// statement longer and not the number of statements. When the database falls
/// silent over them, those who still wait are asked again on a new connection.
async fn find_out(db: Db, mut asked: mpsc::Receiver<Question>) {
    let mut batch = Vec::new();
    while asked.recv_many(&mut batch, ASKED_AT_ONCE).await > 0 {
        let mut answers = Ok(None);
        for _ in 0..2 {
            batch.retain(|one| !one.reply.is_closed());
            if batch.is_empty() {
                break;
            }
            answers = look_up(&db, &batch).await;
            if !matches!(answers, Ok(None)) {
                break;
            }
        }
        if batch.is_empty() {
            continue;
        }
        let answers = answers.and_then(|found| found.ok_or_else(silent));
        for (at, one) in batch.drain(..).enumerate() {
            let answer = match &answers {
                Ok(found) => Ok(found.get(at).cloned().flatten()),
                Err(error) => Err(error.clone()),
            };
            let _ = one.reply.send(answer);
        }
    }
}

/// The way of endings through the server, apart from everybody else's: one
/// statement for all to find out who asks, lines for each caller, and
/// connections and threads of their own.
pub(crate) struct Endings {
    pub db: Db,
    asking: mpsc::Sender<Question>,
    lines: Lines,
    leaving: Joined,
}

impl Endings {
    pub(crate) fn start(db: &Db) -> Endings {
        let (asking, asked) = mpsc::channel(QUESTIONS);
        threads().spawn(find_out(db.for_asking(), asked));
        Endings {
            db: db.for_endings(),
            asking,
            lines: Lines::default(),
            leaving: Joined::default(),
        }
    }

    /// Opens the connections of endings, so that none has to wait for a new one
    /// while the database is crowded.
    pub(crate) async fn ready(&self) -> Result<(), String> {
        let db = self.db.clone();
        let opening = threads().spawn(async move { db.ready_for_endings().await });
        opening.await.map_err(|error| error.to_string())?
    }

    /// Who a hash belongs to, in a project and about a member of it if the ending
    /// names them, or nothing if it opens nothing.
    pub(crate) async fn who(
        &self,
        hash: String,
        project: &str,
        member: &str,
    ) -> Result<Option<Asker>, SyncError> {
        let (reply, answer) = oneshot::channel();
        let question = Question {
            hash,
            project: project.to_string(),
            member: member.to_string(),
            reply,
        };
        let told = async {
            self.asking
                .send(question)
                .await
                .map_err(|_| db_err("nobody finds out who asks"))?;
            answer.await.map_err(db_err)?
        };
        tokio::time::timeout(WHO_WAIT, told)
            .await
            .map_err(|_| silent())?
    }

    /// Ends the very thing the caller came with, when it is their turn, or waits
    /// for whoever does so already: the answer to them is true for everybody who
    /// asks before it is given. All of it is a task of its own, so it goes on
    /// when a client hangs up.
    pub(crate) async fn leave(
        &self,
        asker: &Asker,
        peer: Option<&Peer>,
        ending: impl Future<Output = Result<(), SyncError>> + Send + 'static,
    ) -> Result<(), SyncError> {
        let (reply, answer) = oneshot::channel();
        if let Some(under_way) = join(&self.leaving, asker.itself(), reply)? {
            if let Some(peer) = peer {
                peer.keep(&asker.kept_to_leave());
            }
            let (lines, through) = (self.lines.clone(), asker.lines_to_leave());
            threads().spawn(async move {
                let done = match turns(&lines, through).await {
                    Ok(_turns) => ending.await,
                    Err(error) => Err(error),
                };
                for one in under_way.waiting() {
                    let _ = one.send(done.clone());
                }
            });
        }
        answer.await.map_err(db_err)?
    }

    /// Carries out what ends or changes the access of a member when it is the
    /// caller's turn, in a task of its own: it goes on when the client hangs up,
    /// and what it took goes back when it is over, whatever happened. While it
    /// waits in a line its connection is as idle as any other, so that those who
    /// wait, however many orgs they are of, take nobody's place.
    pub(crate) async fn carry_out<T: Send + 'static>(
        &self,
        asker: &Asker,
        peer: Option<&Peer>,
        ending: impl Future<Output = Result<T, SyncError>> + Send + 'static,
    ) -> Result<T, SyncError> {
        let turns = turns(&self.lines, asker.lines_to_a_member()).await?;
        if let Some(peer) = peer {
            peer.keep(&asker.kept_to_change());
        }
        let going = threads().spawn(async move {
            let _turns = turns;
            ending.await
        });
        going.await.map_err(db_err)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_line_has_two_turns_and_an_end_and_goes_when_it_is_empty() {
        let lines = Lines::default();
        let mine = || turn(&lines, ("person a".to_string(), 2, LINE));
        let held = [mine().await.expect("a turn"), mine().await.expect("a turn")];
        assert!(turn(&lines, ("person b".to_string(), 2, LINE))
            .await
            .is_ok());
        let mut waiting: Vec<_> = (2..LINE).map(|_| Box::pin(mine())).collect();
        for one in &mut waiting {
            let soon = tokio::time::timeout(Duration::from_millis(1), one).await;
            assert!(soon.is_err());
        }
        assert_eq!(
            mine().await.err().map(|error| error.outcome),
            Some("unavailable")
        );
        drop(waiting);
        drop(held);
        assert!(mine().await.is_ok());
        assert!(locked(&lines).is_empty());
    }

    #[tokio::test]
    async fn an_ending_that_is_over_leaves_the_entry_of_the_one_begun_after_it() {
        let joined = Joined::default();
        let (reply, first) = oneshot::channel();
        let over = join(&joined, "x".to_string(), reply)
            .expect("joins")
            .expect("begins");
        for one in over.waiting() {
            let _ = one.send(Ok(()));
        }
        assert!(first.await.expect("told").is_ok());
        let (reply, second) = oneshot::channel();
        let anew = join(&joined, "x".to_string(), reply)
            .expect("joins")
            .expect("begins anew");
        drop(over);
        for one in anew.waiting() {
            let _ = one.send(Ok(()));
        }
        assert!(second.await.is_ok(), "nobody answers who began anew");
    }
}
