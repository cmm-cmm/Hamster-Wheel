//! Room for a new connection when `server.max_connections` are open.
//!
//! A connection with nothing in flight costs a slot until it asks for
//! something or `header_read_timeout` ends it, so a server could be full of
//! browsers that keep a connection for later, or of clients that never send
//! anything, while the next visitor waits. When the server is full and someone
//! is waiting, the connection that has been idle the longest ends instead, as
//! nginx does when its connections run out.
//!
//! The accept loop asks (`ask`) and the connections answer (`Room::left`).
//! They wait on one [`Notify`], which wakes them in the order they began to
//! wait. A connection that is busy, or was a moment ago, passes the question
//! on and goes to the back of the queue: the second-chance rule of a page
//! cache. Nothing is counted or locked per request beyond the connection's own
//! [`Activity`].

use std::{
    pin::pin,
    sync::atomic::{AtomicIsize, AtomicU64, Ordering},
    time::Duration,
};

use tokio::{
    sync::Notify,
    time::{Instant, timeout},
};

use crate::http2::Activity;

/// A connection is left alone for this long after it opened or finished a
/// request. A client that opens many connections at once and then uses them
/// gets to do so, and so does a browser between two requests of one page.
const QUIET: Duration = Duration::from_secs(1);

/// How often the accept loop asks again while a connection waits for room.
pub(crate) const ASK_AGAIN: Duration = Duration::from_millis(250);

/// What an HTTP/1.1 connection that gave its place may take to end. One with
/// nothing to write ends at once; a slow client's last response can be written
/// by the application and still be on its way.
pub(crate) const LEAVE_AFTER_WRITING: Duration = Duration::from_secs(10);

/// The same for HTTP/2 and HTTP/3, where even an idle connection first says
/// goodbye and waits for the client's answer.
pub(crate) const LEAVE_AFTER_GOODBYE: Duration = Duration::from_secs(2);

/// Between two log lines about a full server.
const NOTICE_PERIOD: Duration = Duration::from_mins(1);

#[derive(Debug)]
pub(crate) struct Room {
    question: Notify,
    quiet: Duration,
    /// Connections that may still pass the current question on, so that one
    /// question does not go round a busy server for ever. Below zero: none.
    passes: AtomicIsize,
    gave_way: AtomicU64,
}

impl Default for Room {
    fn default() -> Self {
        Self::with_quiet(QUIET)
    }
}

impl Room {
    fn with_quiet(quiet: Duration) -> Self {
        Self {
            question: Notify::new(),
            quiet,
            passes: AtomicIsize::new(0),
            gave_way: AtomicU64::new(0),
        }
    }

    /// Asks the connections, `open` of them, whether one can end.
    pub(crate) fn ask(&self, open: usize) {
        self.passes.store(
            isize::try_from(open).unwrap_or(isize::MAX),
            Ordering::Relaxed,
        );
        self.question.notify_one();
    }

    /// Completes when this connection should end to make room: it has had
    /// nothing in flight for [`QUIET`] and no other has waited longer.
    pub(crate) async fn needed_by(&self, activity: &Activity) {
        let mut quiet_since = Instant::now();
        let mut begun = activity.begun();
        let mut question = pin!(self.question.notified());
        loop {
            question.as_mut().await;
            let now = Instant::now();
            if activity.is_active() || activity.begun() != begun {
                begun = activity.begun();
                quiet_since = now;
            } else if now.duration_since(quiet_since) >= self.quiet {
                self.gave_way.fetch_add(1, Ordering::Relaxed);
                return;
            }
            // Back in the queue before the question goes on, so that the
            // next to hear it is another connection.
            question.set(self.question.notified());
            question.as_mut().enable();
            if self.passes.fetch_sub(1, Ordering::Relaxed) > 0 {
                self.question.notify_one();
            }
        }
    }

    /// Connections that ended to make room since the server started.
    pub(crate) fn gave_way(&self) -> u64 {
        self.gave_way.load(Ordering::Relaxed)
    }
}

/// Lets a connection that gives its place finish what it still has to write.
pub(crate) async fn leave<F: Future>(connection: F, limit: Duration) {
    let _ = timeout(limit, connection).await;
}

/// Says that the server is full, at most once per [`NOTICE_PERIOD`].
#[derive(Debug, Default)]
pub(crate) struct FullNotice {
    last: Option<Instant>,
}

impl FullNotice {
    pub(crate) fn report(&mut self, max_connections: usize, room: &Room) {
        let now = Instant::now();
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < NOTICE_PERIOD)
        {
            return;
        }
        self.last = Some(now);
        log_warn!(
            "all {max_connections} connections are in use (server.max_connections); idle ones end to make room, {} so far; reported at most once per {} s",
            room.gave_way(),
            NOTICE_PERIOD.as_secs()
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::time::sleep;

    use super::*;

    fn connection(room: &Arc<Room>, activity: &Arc<Activity>) -> tokio::task::JoinHandle<()> {
        let (room, activity) = (Arc::clone(room), Arc::clone(activity));
        tokio::spawn(async move { room.needed_by(&activity).await })
    }

    /// Long enough for a question to go round.
    const ROUND: Duration = Duration::from_millis(30);
    const SHORT: Duration = Duration::from_millis(200);

    #[tokio::test]
    async fn the_connection_idle_the_longest_gives_way() {
        let room = Arc::new(Room::with_quiet(SHORT));
        let activities: Vec<_> = (0..4).map(|_| Arc::new(Activity::default())).collect();
        let mut tasks = Vec::new();
        for activity in &activities {
            tasks.push(connection(&room, activity));
            tokio::task::yield_now().await;
        }
        let ended = |tasks: &[tokio::task::JoinHandle<()>]| {
            tasks
                .iter()
                .map(|task| task.is_finished())
                .collect::<Vec<_>>()
        };
        // None has been quiet for long enough, and the question ends.
        room.ask(4);
        sleep(ROUND).await;
        assert_eq!(ended(&tasks), [false; 4]);

        // The first is busy and the second was used since: the third goes.
        let busy = activities[0].begin();
        drop(activities[1].begin());
        sleep(SHORT).await;
        room.ask(4);
        sleep(ROUND).await;
        assert_eq!(ended(&tasks), [false, false, true, false]);
        assert_eq!(room.gave_way(), 1);

        // One question makes one place.
        room.ask(3);
        sleep(ROUND).await;
        assert_eq!(ended(&tasks), [false, false, true, true]);

        // A busy connection stays however often it is asked.
        sleep(SHORT).await;
        for _ in 0..3 {
            room.ask(2);
            sleep(ROUND).await;
        }
        assert_eq!(ended(&tasks), [false, true, true, true]);
        drop(busy);
        sleep(SHORT).await;
        room.ask(1);
        sleep(ROUND).await;
        assert_eq!(ended(&tasks), [true; 4]);
    }
}
