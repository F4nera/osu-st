use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use tokio::sync::Notify;

pub const CONCURRENCY: usize = 4;
const WINDOW: Duration = Duration::from_secs(60);
const REQUESTS_PER_WINDOW: usize = 60;
const REFILL: Duration = Duration::from_secs(1);
const BURST: usize = 4;
const POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
pub struct Selection {
    cancelled: AtomicBool,
    changed: Notify,
}

impl Selection {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.changed.notify_waiters();
        queue().wake.notify_all();
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub async fn superseded(&self) {
        let changed = self.changed.notified();
        if !self.cancelled() {
            changed.await;
        }
    }
}

pub struct Work<'a> {
    selection: Option<&'a Selection>,
    deadline: Instant,
    sent: AtomicUsize,
    queue_ms: AtomicU64,
    score_hits: AtomicUsize,
    missing_hits: AtomicUsize,
}

impl<'a> Work<'a> {
    pub fn new(selection: Option<&'a Selection>) -> Self {
        Self {
            selection,
            deadline: Instant::now() + Duration::from_secs(55),
            sent: AtomicUsize::new(0),
            queue_ms: AtomicU64::new(0),
            score_hits: AtomicUsize::new(0),
            missing_hits: AtomicUsize::new(0),
        }
    }

    pub fn check(&self) -> Result<()> {
        if self.selection.is_some_and(Selection::cancelled) {
            bail!("osu! API request superseded");
        }
        if Instant::now() >= self.deadline {
            bail!("osu! API request deadline expired");
        }
        Ok(())
    }

    pub fn timeout(&self) -> Duration {
        self.deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(15))
            .max(Duration::from_millis(1))
    }

    pub fn sent(&self) -> usize {
        self.sent.load(Ordering::Relaxed)
    }

    pub fn queue_ms(&self) -> u64 {
        self.queue_ms.load(Ordering::Relaxed)
    }

    pub fn record_score_hit(&self, present: bool) {
        let hits = if present {
            &self.score_hits
        } else {
            &self.missing_hits
        };
        hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn score_hits(&self) -> (usize, usize) {
        (
            self.score_hits.load(Ordering::Relaxed),
            self.missing_hits.load(Ordering::Relaxed),
        )
    }
}

struct Budget {
    starts: VecDeque<Instant>,
    tokens: usize,
    refill_at: Instant,
    cooldown: Instant,
    active: usize,
    interactive_waiting: usize,
}

impl Budget {
    fn new(now: Instant) -> Self {
        Self {
            starts: VecDeque::new(),
            tokens: BURST,
            refill_at: now + REFILL,
            cooldown: now,
            active: 0,
            interactive_waiting: 0,
        }
    }

    fn take(&mut self, now: Instant, interactive: bool) -> bool {
        while self
            .starts
            .front()
            .is_some_and(|start| now.duration_since(*start) >= WINDOW)
        {
            self.starts.pop_front();
        }
        if now >= self.refill_at {
            let intervals =
                (now.duration_since(self.refill_at).as_secs() + 1).min(BURST as u64) as usize;
            self.tokens = (self.tokens + intervals).min(BURST);
            self.refill_at = now + REFILL;
        }
        if self.active >= CONCURRENCY
            || (!interactive && self.interactive_waiting > 0)
            || now < self.cooldown
            || self.tokens == 0
            || self.starts.len() >= REQUESTS_PER_WINDOW
        {
            return false;
        }
        self.starts.push_back(now);
        self.tokens -= 1;
        self.active += 1;
        true
    }
}

struct Queue {
    budget: Mutex<Budget>,
    wake: Condvar,
}

fn queue() -> &'static Queue {
    static QUEUE: OnceLock<Queue> = OnceLock::new();
    QUEUE.get_or_init(|| Queue {
        budget: Mutex::new(Budget::new(Instant::now())),
        wake: Condvar::new(),
    })
}

pub struct Permit;

pub fn acquire(work: &Work<'_>) -> Result<Permit> {
    let started = Instant::now();
    let queue = queue();
    let interactive = work.selection.is_some();
    let mut budget = queue.budget.lock().unwrap();
    budget.interactive_waiting += usize::from(interactive);
    let permit = loop {
        if let Err(error) = work.check() {
            break Err(error);
        }
        if budget.take(Instant::now(), interactive) {
            work.sent.fetch_add(1, Ordering::Relaxed);
            break Ok(Permit);
        }
        budget = queue.wake.wait_timeout(budget, POLL).unwrap().0;
    };
    budget.interactive_waiting -= usize::from(interactive);
    work.queue_ms
        .fetch_add(started.elapsed().as_millis() as u64, Ordering::Relaxed);
    queue.wake.notify_all();
    permit
}

pub fn cool_down(delay: Duration) {
    let queue = queue();
    let mut budget = queue.budget.lock().unwrap();
    if let Some(until) = Instant::now().checked_add(delay) {
        if until >= budget.cooldown {
            budget.cooldown = until;
            budget.tokens = 0;
            budget.refill_at = until;
        }
    }
    queue.wake.notify_all();
}

impl Drop for Permit {
    fn drop(&mut self) {
        let queue = queue();
        queue.budget.lock().unwrap().active -= 1;
        queue.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_caps_concurrency_and_rolling_starts() {
        let now = Instant::now();
        let mut budget = Budget::new(now);
        for _ in 0..CONCURRENCY {
            assert!(budget.take(now, false));
        }
        assert!(!budget.take(now + REFILL, false));
        budget.active = 0;
        for second in 1..=56 {
            assert!(budget.take(now + Duration::from_secs(second), false));
            budget.active -= 1;
        }
        assert_eq!(budget.starts.len(), REQUESTS_PER_WINDOW);
        assert!(!budget.take(now + Duration::from_secs(59), false));
        assert!(budget.take(now + WINDOW, false));
    }

    #[test]
    fn cooldown_and_interactive_waiters_precede_background_work() {
        let now = Instant::now();
        let mut budget = Budget::new(now);
        budget.interactive_waiting = 1;
        assert!(!budget.take(now, false));
        budget.cooldown = now + Duration::from_secs(5);
        budget.refill_at = budget.cooldown;
        budget.tokens = 0;
        assert!(!budget.take(now + REFILL, true));
        assert!(budget.take(budget.cooldown, true));
        assert!(!budget.take(budget.cooldown, true));
    }

    #[tokio::test]
    async fn superseded_work_does_not_take_a_slot() {
        let selection = Selection::default();
        let work = Work::new(Some(&selection));
        selection.cancel();
        selection.superseded().await;
        assert!(acquire(&work).is_err());
        assert_eq!(work.sent(), 0);
    }
}
