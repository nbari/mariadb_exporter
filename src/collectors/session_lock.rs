//! Keeps a connection outside the pool from taking a session a scrape needs.
//!
//! The pool has three sessions and the documented account may have three
//! (`MAX_USER_CONNECTIONS 3`). A connection outside the pool, such as the one that tries
//! renewed TLS files, is a fourth: opened while a scrape is opening the pool's sessions,
//! the server refuses whichever comes last, and that can be a collector's.
//!
//! So a scrape holds this lock while it collects, and the other connection is opened
//! under the same lock. It then meets only sessions that are there already: it fits
//! beside them, or it is the one the server refuses. A scrape that arrives meanwhile
//! waits for it, but not for long: past the patience it was given, the connection is
//! given up, because a scrape has a deadline of its own and a server that is slow to
//! accept a new connection may still answer on the ones the pool has.

use std::{
    future::Future,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{
    sync::{Mutex, MutexGuard, watch},
    time::{Instant, sleep_until},
};

/// The lock a scrape holds while it collects.
#[derive(Debug)]
pub struct SessionLock {
    lock: Mutex<()>,
    /// The scrapes that wait for the lock and since when, the one that has waited
    /// longest first.
    scrapes_waiting: watch::Sender<Vec<(u64, Instant)>>,
    /// Tells the waiting scrapes apart.
    scrapes: AtomicU64,
}

impl Default for SessionLock {
    fn default() -> Self {
        Self {
            lock: Mutex::new(()),
            scrapes_waiting: watch::Sender::new(Vec::new()),
            scrapes: AtomicU64::new(0),
        }
    }
}

impl SessionLock {
    /// Waits until no connection outside the pool is open. Hold the result while the
    /// scrape collects.
    pub async fn for_a_scrape(&self) -> MutexGuard<'_, ()> {
        let scrape = self.scrapes.fetch_add(1, Ordering::Relaxed);
        self.scrapes_waiting
            .send_modify(|waiting| waiting.push((scrape, Instant::now())));
        let _waiting = Waiting(&self.scrapes_waiting, scrape);
        self.lock.lock().await
    }

    /// Runs `open`, which opens and closes a connection outside the pool, while no
    /// scrape collects.
    ///
    /// Returns `None` when a scrape has waited `patience` for it: `open` is dropped
    /// then, and with it the connection. Each scrape is given its own patience: one
    /// that is aborted while it waits does not leave the time it waited to the next.
    pub async fn outside_a_scrape<F: Future>(
        &self,
        patience: Duration,
        open: F,
    ) -> Option<F::Output> {
        let _sessions = self.lock.lock().await;
        let a_scrape_has_waited = async {
            let mut waiting = self.scrapes_waiting.subscribe();
            loop {
                let longest = waiting
                    .borrow_and_update()
                    .first()
                    .and_then(|(_, since)| since.checked_add(patience));
                let changed = match longest {
                    Some(until) => tokio::select! {
                        () = sleep_until(until) => return,
                        changed = waiting.changed() => changed,
                    },
                    None => waiting.changed().await,
                };
                // The sender is `self`'s, so it is there; without it nothing waits.
                if changed.is_err() {
                    return std::future::pending().await;
                }
            }
        };
        tokio::select! {
            output = open => Some(output),
            () = a_scrape_has_waited => None,
        }
    }
}

/// Counts a scrape as waiting until it is dropped: when the scrape has the lock, and
/// when it is aborted before that.
struct Waiting<'a>(&'a watch::Sender<Vec<(u64, Instant)>>, u64);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0
            .send_modify(|waiting| waiting.retain(|(scrape, _)| *scrape != self.1));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::{
        future::pending,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    use tokio::time::{sleep, timeout};

    const LONG: Duration = Duration::from_secs(3600);

    /// Lets the spawned tasks run as far as they can. Time is paused in these tests.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_connection_is_not_opened_during_a_scrape() {
        let sessions = Arc::new(SessionLock::default());
        let scrape = sessions.for_a_scrape().await;

        let opened = Arc::new(AtomicBool::new(false));
        let (lock, flag) = (Arc::clone(&sessions), Arc::clone(&opened));
        let connection = tokio::spawn(async move {
            lock.outside_a_scrape(LONG, async { flag.store(true, Ordering::Relaxed) })
                .await
        });
        sleep(Duration::from_secs(60)).await;
        assert!(!opened.load(Ordering::Relaxed), "opened during the scrape");

        drop(scrape);
        assert_eq!(connection.await.unwrap(), Some(()));
        assert!(opened.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn a_scrape_waits_for_a_connection_that_is_quick() {
        let sessions = Arc::new(SessionLock::default());
        let lock = Arc::clone(&sessions);
        let connection = tokio::spawn(async move {
            lock.outside_a_scrape(Duration::from_secs(1), sleep(Duration::from_millis(300)))
                .await
        });
        settle().await;

        let asked = Instant::now();
        let scrape = sessions.for_a_scrape().await;
        assert_eq!(asked.elapsed(), Duration::from_millis(300));
        assert_eq!(connection.await.unwrap(), Some(()), "it was given up");
        drop(scrape);
    }

    /// A server that is slow to accept a new connection must not cost a scrape its
    /// deadline: the pool's sessions may still answer.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_is_slow_gives_way_to_a_scrape() {
        let sessions = Arc::new(SessionLock::default());
        let lock = Arc::clone(&sessions);
        let connection = tokio::spawn(async move {
            lock.outside_a_scrape(Duration::from_secs(1), pending::<()>())
                .await
        });
        // The patience is counted from when the scrape asks, not from when the
        // connection was begun.
        sleep(Duration::from_secs(30)).await;
        assert!(!connection.is_finished(), "given up with no scrape waiting");

        let asked = Instant::now();
        let scrape = sessions.for_a_scrape().await;
        assert_eq!(asked.elapsed(), Duration::from_secs(1));
        assert_eq!(connection.await.unwrap(), None);
        drop(scrape);
    }

    /// A scrape that was aborted while it waited no longer counts as waiting.
    #[tokio::test(start_paused = true)]
    async fn a_scrape_that_gave_up_waiting_does_not_end_the_connection() {
        let sessions = Arc::new(SessionLock::default());
        let lock = Arc::clone(&sessions);
        let connection = tokio::spawn(async move {
            lock.outside_a_scrape(Duration::from_secs(1), sleep(Duration::from_secs(10)))
                .await
        });
        settle().await;

        let waited = timeout(Duration::from_millis(500), sessions.for_a_scrape()).await;
        assert!(waited.is_err(), "the scrape had the lock");
        assert_eq!(connection.await.unwrap(), Some(()), "it was given up");
    }

    /// Each scrape has its own patience. A scrape's deadline aborts it, and the next
    /// one may be waiting before the aborted one is gone.
    #[tokio::test(start_paused = true)]
    async fn a_scrape_does_not_inherit_the_time_another_one_waited() {
        let sessions = Arc::new(SessionLock::default());
        let lock = Arc::clone(&sessions);
        let began = Instant::now();
        let connection = tokio::spawn(async move {
            lock.outside_a_scrape(Duration::from_secs(1), pending::<()>())
                .await
        });
        settle().await;

        let lock = Arc::clone(&sessions);
        let first = tokio::spawn(async move { drop(lock.for_a_scrape().await) });
        sleep(Duration::from_millis(600)).await;
        let lock = Arc::clone(&sessions);
        let second = tokio::spawn(async move {
            drop(lock.for_a_scrape().await);
            Instant::now()
        });
        settle().await;
        first.abort();

        sleep(Duration::from_millis(400)).await;
        assert!(
            !connection.is_finished(),
            "given up for a scrape that had waited 400 ms"
        );
        assert_eq!(connection.await.unwrap(), None);
        assert_eq!(
            second.await.unwrap().duration_since(began),
            Duration::from_millis(1600)
        );
    }
}
