use crate::auth::{Caller, Credential, Role};
use crate::db::{db_err, Db};
use crate::device::KEPT_USED;
use crate::hold::{Access, Hold};
use crate::listener::Peer;
use crate::wire::{project_absent, unauthenticated, unavailable, SyncError};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

const ASKED_AT_ONCE: usize = 500;
const TURNS_SIGNED_IN: usize = 2;
const TURNS_OF_A_TOKEN: usize = 1;
const TURNS_TO_LEAVE: usize = 1;
const LINE: usize = 50;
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
    /// Whether an ending that changes a member is about somebody who is one.
    pub about_a_member: bool,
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
        })
    }

    /// Whether it is a used refresh token its chain still knows.
    pub(crate) fn reuses(&self) -> bool {
        self.came == Came::UsedRefresh && self.behind <= KEPT_USED
    }

    /// Whose line the ending waits in, and how many of that line go at once. What
    /// ends the very thing it came with has a line of its own, so that nothing
    /// else sent with it holds that off. What is done to others with a token
    /// waits apart from what its maker does signed in.
    fn line(&self, ends: Ends) -> (String, usize) {
        let (kind, at_once) = match (ends, self.came) {
            (Ends::Itself, _) => ("leaves", TURNS_TO_LEAVE),
            (Ends::AMember, Came::Token) => ("token", TURNS_OF_A_TOKEN),
            (Ends::AMember, _) => ("person", TURNS_SIGNED_IN),
        };
        (format!("{kind} {}", self.name), at_once)
    }
}

/// What an ending ends: the credential it came with, or what a member may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ends {
    Itself,
    AMember,
}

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

async fn turn(lines: &Lines, (whose, at_once): (String, usize)) -> Result<Turn, SyncError> {
    let too_many = || unavailable("too many endings by one caller are waiting");
    let (turns, place) = {
        let mut open = locked(lines);
        let line = open.entry(whose.clone()).or_insert_with(|| Line {
            inside: 0,
            turns: Arc::new(Semaphore::new(at_once)),
        });
        if line.inside == LINE {
            return Err(too_many());
        }
        line.inside += 1;
        let place = InLine {
            lines: lines.clone(),
            whose,
        };
        (line.turns.clone(), place)
    };
    let permit = tokio::time::timeout(LINE_WAIT, turns.acquire_owned())
        .await
        .map_err(|_| too_many())?
        .map_err(db_err)?;
    Ok(Turn {
        _turn: permit,
        _place: place,
    })
}

async fn look_up(db: &Db, batch: &[Question]) -> Result<Vec<Option<Asker>>, SyncError> {
    let column = |of: fn(&Question) -> &str| batch.iter().map(of).collect::<Vec<&str>>();
    let conn = db.conn().await?;
    let rows = conn
        .query(
            "select asked, came, name, chain, org, behind, expired, role, frozen, suspended, about_a_member \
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
            *slot = Some(Asker {
                came,
                name: row.get(2),
                chain: row.get(3),
                org: row.get(4),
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
            });
        }
    }
    Ok(found)
}

/// Finds out who asks, for everybody who waits at once, on a connection of its
/// own. However many come with something that does not hold, they make the
/// statement longer and not the number of statements.
async fn find_out(db: Db, mut asked: mpsc::UnboundedReceiver<Question>) {
    let mut batch = Vec::new();
    while asked.recv_many(&mut batch, ASKED_AT_ONCE).await > 0 {
        batch.retain(|one| !one.reply.is_closed());
        if batch.is_empty() {
            continue;
        }
        let answers = look_up(&db, &batch).await;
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
/// statement for all to find out who asks, a line for each caller, and
/// connections and threads of their own.
pub(crate) struct Endings {
    pub db: Db,
    asking: mpsc::UnboundedSender<Question>,
    lines: Lines,
}

impl Endings {
    pub(crate) fn start(db: &Db) -> Endings {
        let (asking, asked) = mpsc::unbounded_channel();
        threads().spawn(find_out(db.for_asking(), asked));
        Endings {
            db: db.for_endings(),
            asking,
            lines: Lines::default(),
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
        self.asking
            .send(question)
            .map_err(|_| db_err("nobody finds out who asks"))?;
        answer.await.map_err(db_err)?
    }

    /// Carries an ending out when it is the caller's turn, in a task of its own:
    /// it goes on when the client hangs up, and what it took goes back when it is
    /// over, whatever happened.
    pub(crate) async fn carry_out<T: Send + 'static>(
        &self,
        asker: &Asker,
        ends: Ends,
        peer: Option<&Peer>,
        ending: impl Future<Output = Result<T, SyncError>> + Send + 'static,
    ) -> Result<T, SyncError> {
        if let Some(peer) = peer {
            peer.keep();
        }
        let turn = turn(&self.lines, asker.line(ends)).await?;
        let going = threads().spawn(async move {
            let _turn = turn;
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
        let mine = || turn(&lines, ("person a".to_string(), 2));
        let held = [mine().await.expect("a turn"), mine().await.expect("a turn")];
        assert!(turn(&lines, ("person b".to_string(), 2)).await.is_ok());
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
}
