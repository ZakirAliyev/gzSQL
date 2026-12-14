//! Lets many clients use one database.
//!
//! One thread owns the database and runs the statements one at a time. Each
//! connection has its own thread (see `connection`), which talks to the client
//! and sends statements to the database thread.
//!
//! There is one transaction at a time. While a connection has one open, the
//! others can read the data as of the last commit, but must wait to write.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::ast::Statement;
use crate::connection;
use crate::describe::Description;
use crate::engine::{Database, Output, View};
use crate::error::{Error, Result};
use crate::value::DataType;

/// How long a write waits for the transaction of another connection.
const MAX_WAIT: Duration = Duration::from_secs(10);
/// Each connection is a thread.
pub const MAX_CONNECTIONS: usize = 100;

/// Expressions are worked on recursively, so deeply nested ones need a large
/// stack. Only the part that is used takes memory.
pub const STACK_SIZE: usize = 32 << 20;

pub type ConnectionId = u32;

/// Runs until the program is stopped, on the thread that calls it (see
/// `STACK_SIZE`). There are no passwords, so the listener
/// must only accept connections from this computer.
pub fn serve(db: Database, listener: TcpListener) -> Result<()> {
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(Error::Query(
            "the server has no passwords, so it only listens on this computer".into(),
        ));
    }
    let (jobs, inbox) = channel();
    let shared = Arc::new(Shared {
        running: Mutex::new(None),
        cancel_flag: db.cancel_flag(),
        secrets: Mutex::new(HashMap::new()),
    });
    let for_connections = shared.clone();
    thread::spawn(move || accept(&listener, &jobs, &for_connections));
    Worker {
        db,
        shared,
        owner: None,
        waiting: VecDeque::new(),
    }
    .run(&inbox);
    Ok(())
}

fn accept(listener: &TcpListener, jobs: &Sender<Job>, shared: &Arc<Shared>) {
    let mut last_id: ConnectionId = 0;
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            // Such as too many open files. Do not spin while it lasts.
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        last_id = last_id.wrapping_add(1);
        let Some(secret) = shared.register(last_id) else {
            connection::refuse(stream);
            continue;
        };
        let link = Link {
            id: last_id,
            secret,
            jobs: jobs.clone(),
            shared: shared.clone(),
        };
        // If no thread can be started, `link` is dropped, which cleans up.
        let builder = thread::Builder::new().stack_size(STACK_SIZE);
        let _ = builder.spawn(move || connection::run(stream, &link));
    }
}

// ---- what connections use ----

struct Shared {
    /// Whose statement is running now.
    running: Mutex<Option<ConnectionId>>,
    cancel_flag: Arc<AtomicBool>,
    /// Open connections. Only who knows the secret may cancel a statement.
    secrets: Mutex<HashMap<ConnectionId, u32>>,
}

/// A panic in another thread does not make these simple values wrong.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn register(&self, id: ConnectionId) -> Option<u32> {
        let mut secrets = lock(&self.secrets);
        if secrets.len() >= MAX_CONNECTIONS || secrets.contains_key(&id) {
            return None;
        }
        // The standard library seeds its hash maps from the system's random
        // numbers; this borrows one.
        let secret = RandomState::new().build_hasher().finish() as u32;
        secrets.insert(id, secret);
        Some(secret)
    }
}

/// A connection's line to the database.
pub struct Link {
    pub id: ConnectionId,
    pub secret: u32,
    jobs: Sender<Job>,
    shared: Arc<Shared>,
}

/// The answer to a statement.
pub struct Finished {
    pub result: Result<Output>,
    /// The columns, if the statement returns rows.
    pub columns: Option<Vec<(String, DataType)>>,
    /// Whether this connection has a transaction open now.
    pub in_transaction: bool,
}

impl Link {
    pub fn execute(&self, statement: Statement) -> Result<Finished> {
        let (reply, answer) = channel();
        self.send(Work::Run(statement, reply))?;
        answer.recv().map_err(|_| stopped())
    }

    pub fn describe(
        &self,
        statement: Statement,
        declared: Vec<Option<DataType>>,
    ) -> Result<Description> {
        let (reply, answer) = channel();
        self.send(Work::Describe(statement, declared, reply))?;
        answer.recv().map_err(|_| stopped())?
    }

    /// Stops the statement that connection `id` is running, if any.
    pub fn cancel(&self, id: ConnectionId, secret: u32) {
        if lock(&self.shared.secrets).get(&id) != Some(&secret) {
            return;
        }
        // The lock is held so that the flag cannot hit the next statement.
        let running = lock(&self.shared.running);
        if *running == Some(id) {
            self.shared.cancel_flag.store(true, Ordering::Relaxed);
        }
    }

    fn send(&self, work: Work) -> Result<()> {
        let from = self.id;
        self.jobs.send(Job { from, work }).map_err(|_| stopped())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        lock(&self.shared.secrets).remove(&self.id);
        let _ = self.send(Work::Disconnect);
    }
}

fn stopped() -> Error {
    Error::Query("the server has stopped".into())
}

// ---- the database thread ----

struct Job {
    from: ConnectionId,
    work: Work,
}

enum Work {
    Run(Statement, Sender<Finished>),
    Describe(
        Statement,
        Vec<Option<DataType>>,
        Sender<Result<Description>>,
    ),
    Disconnect,
}

/// A statement that must wait for another connection's transaction.
struct Waiting {
    from: ConnectionId,
    statement: Statement,
    reply: Sender<Finished>,
    until: Instant,
}

struct Worker {
    db: Database,
    shared: Arc<Shared>,
    /// The connection that has the transaction open.
    owner: Option<ConnectionId>,
    waiting: VecDeque<Waiting>,
}

impl Worker {
    fn run(&mut self, inbox: &Receiver<Job>) {
        loop {
            // The one that waits longest is always in front.
            let job = match self.waiting.front() {
                None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(first) => {
                    let left = first.until.saturating_duration_since(Instant::now());
                    inbox.recv_timeout(left)
                }
            };
            match job {
                Ok(job) => self.handle(job),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.run_waiting();
        }
    }

    fn handle(&mut self, Job { from, work }: Job) {
        match work {
            Work::Run(statement, reply) => {
                if self.must_wait(from, &statement) {
                    let until = Instant::now() + MAX_WAIT;
                    self.waiting.push_back(Waiting {
                        from,
                        statement,
                        reply,
                        until,
                    });
                } else {
                    self.execute(from, statement, &reply);
                }
            }
            Work::Describe(statement, declared, reply) => {
                let view = self.view(from);
                let _ = reply.send(self.db.describe(&statement, &declared, view));
            }
            Work::Disconnect => {
                self.waiting.retain(|w| w.from != from);
                if self.owner == Some(from) {
                    // Cannot fail: the owner has a transaction open.
                    let _ = self.db.run(Statement::Rollback);
                    self.owner = None;
                }
            }
        }
    }

    /// Runs what no longer has to wait, and gives up on what waited too long.
    fn run_waiting(&mut self) {
        let mut i = 0;
        while let Some(waiting) = self.waiting.get(i) {
            let must_wait = self.must_wait(waiting.from, &waiting.statement);
            if must_wait && waiting.until > Instant::now() {
                i += 1;
                continue;
            }
            let Some(next) = self.waiting.remove(i) else {
                return;
            };
            if must_wait {
                let _ = next.reply.send(Finished {
                    result: Err(Error::Busy),
                    columns: None,
                    in_transaction: false,
                });
            } else {
                self.execute(next.from, next.statement, &next.reply);
            }
        }
    }

    fn view(&self, from: ConnectionId) -> View {
        match self.owner {
            Some(owner) if owner != from => View::Committed,
            _ => View::Latest,
        }
    }

    fn must_wait(&self, from: ConnectionId, statement: &Statement) -> bool {
        let is_free = matches!(
            statement,
            Statement::Select(_)
                | Statement::Explain(_)
                // Without a transaction of their own these are errors.
                | Statement::Commit
                | Statement::Rollback
        );
        self.view(from) == View::Committed && !is_free
    }

    fn execute(&mut self, from: ConnectionId, statement: Statement, reply: &Sender<Finished>) {
        let view = self.view(from);
        {
            let mut running = lock(&self.shared.running);
            *running = Some(from);
            self.shared.cancel_flag.store(false, Ordering::Relaxed);
        }
        let columns = match &statement {
            Statement::Select(_)
            | Statement::Explain(_)
            | Statement::Insert {
                returning: Some(_), ..
            } => self.db.describe(&statement, &[], view),
            _ => Ok(Description {
                parameters: Vec::new(),
                columns: None,
            }),
        };
        let (columns, result) = match columns {
            Err(e) => (None, Err(e)),
            Ok(description) => {
                let result = match (view, &statement) {
                    (View::Latest, _) => self.db.run(statement),
                    (View::Committed, Statement::Commit | Statement::Rollback) => {
                        Err(Error::Query("no transaction is open".into()))
                    }
                    (View::Committed, _) => self.db.run_outside(statement),
                };
                (description.columns, result)
            }
        };
        {
            // Also clears a late request to cancel, so it cannot hit anything
            // that the database does between two statements.
            let mut running = lock(&self.shared.running);
            *running = None;
            self.shared.cancel_flag.store(false, Ordering::Relaxed);
        }
        if view == View::Latest {
            self.owner = self.db.in_transaction().then_some(from);
        }
        // If the client is gone, its `Disconnect` is already on the way.
        let _ = reply.send(Finished {
            result,
            columns,
            in_transaction: self.owner == Some(from),
        });
    }
}
