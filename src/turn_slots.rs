//! How many turns may run at once, changeable while turns run
//! (K-MULTILOCAL A, durian rv-plan-a M1).
//!
//! A fair [`Semaphore`] whose size can move without a restart. Growing adds
//! permits, so turns already waiting start at once. Shrinking forgets the
//! permits nobody holds and owes the rest: a running turn is never cut, its
//! permit is forgotten when it ends, until the total is back at the limit.

use std::sync::Mutex;
use tokio::sync::{Semaphore, SemaphorePermit};

pub struct TurnSlots {
    sem: Semaphore,
    state: Mutex<State>,
}

struct State {
    /// The limit asked for.
    target: usize,
    /// Permits held by running turns that are forgotten when they end.
    owed: usize,
}

/// One running turn's slot; gives it back (or pays a debt) when dropped.
pub struct TurnSlot<'a> {
    permit: Option<SemaphorePermit<'a>>,
    slots: &'a TurnSlots,
}

impl TurnSlots {
    /// `n` at once, at least 1.
    pub fn new(n: usize) -> Self {
        let n = n.max(1);
        Self {
            sem: Semaphore::new(n),
            state: Mutex::new(State { target: n, owed: 0 }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The limit now.
    pub fn limit(&self) -> usize {
        self.state().target
    }

    /// Move the limit to `n` (at least 1). Returns whether it changed.
    pub fn resize(&self, n: usize) -> bool {
        let n = n.max(1);
        let mut st = self.state();
        if n == st.target {
            return false;
        }
        if n > st.target {
            let mut grow = n - st.target;
            // A debt not paid yet is simply cancelled first.
            let cancel = grow.min(st.owed);
            st.owed -= cancel;
            grow -= cancel;
            self.sem.add_permits(grow);
        } else {
            let shrink = st.target - n;
            let forgot = self.sem.forget_permits(shrink);
            st.owed += shrink - forgot;
        }
        st.target = n;
        true
    }

    pub fn try_acquire(&self) -> Option<TurnSlot<'_>> {
        self.sem.try_acquire().ok().map(|p| self.slot(p))
    }

    /// Waits in arrival order.
    pub async fn acquire(&self) -> TurnSlot<'_> {
        // Never closed.
        let p = self
            .sem
            .acquire()
            .await
            .expect("turn slots are never closed");
        self.slot(p)
    }

    fn slot<'a>(&'a self, permit: SemaphorePermit<'a>) -> TurnSlot<'a> {
        TurnSlot {
            permit: Some(permit),
            slots: self,
        }
    }

    #[cfg(test)]
    fn available(&self) -> usize {
        self.sem.available_permits()
    }
}

impl Drop for TurnSlot<'_> {
    fn drop(&mut self) {
        let Some(p) = self.permit.take() else {
            return;
        };
        // Under the same lock as `resize`, so a shrink and an ending turn
        // never both count the same permit.
        let mut st = self.slots.state();
        if st.owed > 0 {
            st.owed -= 1;
            p.forget();
        } else {
            drop(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn one_to_three_runs_three_at_once() {
        let s = TurnSlots::new(1);
        let a = s.try_acquire().unwrap();
        assert!(s.try_acquire().is_none());
        assert!(s.resize(3));
        let b = s.try_acquire().unwrap();
        let c = s.try_acquire().unwrap();
        assert!(s.try_acquire().is_none(), "3 at most");
        drop((a, b, c));
        assert_eq!(s.available(), 3);
        assert!(!s.resize(3));
    }

    #[test]
    fn three_to_one_lets_running_turns_finish_then_runs_one() {
        let s = TurnSlots::new(3);
        let a = s.try_acquire().unwrap();
        let b = s.try_acquire().unwrap();
        let c = s.try_acquire().unwrap();
        s.resize(1);
        assert_eq!(s.limit(), 1);
        // Nothing is cut; nothing new starts while they run.
        assert!(s.try_acquire().is_none());
        drop(a);
        assert!(s.try_acquire().is_none(), "still two running, owed");
        drop(b);
        assert!(s.try_acquire().is_none(), "one running = the limit");
        drop(c);
        let d = s.try_acquire().unwrap();
        assert!(s.try_acquire().is_none(), "back to one at a time");
        drop(d);
        assert_eq!(s.available(), 1);
    }

    #[test]
    fn shrink_forgets_idle_permits_at_once_and_growing_cancels_debt() {
        let s = TurnSlots::new(4);
        let a = s.try_acquire().unwrap();
        s.resize(2); // 3 idle: 2 forgotten now, none owed
        assert_eq!(s.available(), 1);
        let b = s.try_acquire().unwrap();
        assert!(s.try_acquire().is_none());
        s.resize(1); // 0 idle: 1 owed
        s.resize(3); // cancels the debt, adds 1
        let c = s.try_acquire().unwrap();
        assert!(s.try_acquire().is_none());
        drop((a, b, c));
        assert_eq!(s.available(), 3);
        // Never below one.
        s.resize(0);
        assert_eq!(s.limit(), 1);
        assert_eq!(s.available(), 1);
    }

    #[tokio::test]
    async fn a_waiting_turn_starts_when_the_limit_grows() {
        let s = std::sync::Arc::new(TurnSlots::new(1));
        let held = s.try_acquire().unwrap();
        let waiter = {
            let s = std::sync::Arc::clone(&s);
            tokio::spawn(async move {
                let _slot = s.acquire().await;
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "queued behind the running turn");
        s.resize(2);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("started once the limit grew")
            .unwrap();
        drop(held);
    }
}
