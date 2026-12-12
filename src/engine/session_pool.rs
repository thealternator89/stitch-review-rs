use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{Notify, watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPoolCancelled;

impl fmt::Display for SessionPoolCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Session pool acquire cancelled")
    }
}

impl std::error::Error for SessionPoolCancelled {}

#[derive(Debug, Clone, Copy)]
struct PoolState {
    capacity: usize,
    in_use: usize,
}

type ChangeListener = Arc<dyn Fn(usize, usize) + Send + Sync>;

/// Dynamically resizable global concurrency pool bounding total concurrent Copilot sessions.
pub struct SessionPool {
    state: Arc<StdMutex<PoolState>>,
    notify: Arc<Notify>,
    on_change: Option<ChangeListener>,
}

impl SessionPool {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Arc::new(StdMutex::new(PoolState {
                capacity: capacity.max(1),
                in_use: 0,
            })),
            notify: Arc::new(Notify::new()),
            on_change: None,
        }
    }

    pub fn with_change_listener(capacity: usize, on_change: ChangeListener) -> Self {
        Self {
            state: Arc::new(StdMutex::new(PoolState {
                capacity: capacity.max(1),
                in_use: 0,
            })),
            notify: Arc::new(Notify::new()),
            on_change: Some(on_change),
        }
    }

    #[allow(dead_code)]
    pub fn capacity(&self) -> usize {
        self.state.lock().expect("SessionPool mutex poisoned").capacity
    }

    #[allow(dead_code)]
    pub fn in_use(&self) -> usize {
        self.state.lock().expect("SessionPool mutex poisoned").in_use
    }

    pub fn snapshot(&self) -> (usize, usize) {
        let guard = self.state.lock().expect("SessionPool mutex poisoned");
        (guard.in_use, guard.capacity)
    }

    pub fn set_capacity(&self, new_capacity: usize) {
        let clamped = new_capacity.max(1);
        let changed = {
            let mut guard = self.state.lock().expect("SessionPool mutex poisoned");
            if guard.capacity == clamped {
                None
            } else {
                guard.capacity = clamped;
                Some((guard.in_use, guard.capacity))
            }
        };
        if let Some((in_use, capacity)) = changed {
            self.notify.notify_waiters();
            if let Some(ref cb) = self.on_change {
                cb(in_use, capacity);
            }
        }
    }

    pub async fn acquire(
        &self,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<SessionPermit, SessionPoolCancelled> {
        let mut cancel_closed = false;

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if *cancel_rx.borrow_and_update() {
                return Err(SessionPoolCancelled);
            }

            let acquired = {
                let mut guard = self.state.lock().expect("SessionPool mutex poisoned");
                if guard.in_use < guard.capacity {
                    guard.in_use += 1;
                    Some((guard.in_use, guard.capacity))
                } else {
                    None
                }
            };

            if let Some((in_use, capacity)) = acquired {
                if let Some(ref cb) = self.on_change {
                    cb(in_use, capacity);
                }
                return Ok(SessionPermit {
                    state: self.state.clone(),
                    notify: self.notify.clone(),
                    on_change: self.on_change.clone(),
                });
            }

            tokio::select! {
                biased;
                changed = cancel_rx.changed(), if !cancel_closed => {
                    match changed {
                        Ok(()) => {
                            if *cancel_rx.borrow_and_update() {
                                return Err(SessionPoolCancelled);
                            }
                        }
                        Err(_) => {
                            cancel_closed = true;
                        }
                    }
                }
                _ = &mut notified => {}
            }
        }
    }
}

/// RAII guard for one active Copilot session slot in `SessionPool`.
pub struct SessionPermit {
    state: Arc<StdMutex<PoolState>>,
    notify: Arc<Notify>,
    on_change: Option<ChangeListener>,
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        let (in_use, capacity) = {
            let mut guard = self.state.lock().expect("SessionPool mutex poisoned");
            guard.in_use = guard.in_use.saturating_sub(1);
            (guard.in_use, guard.capacity)
        };
        if in_use < capacity {
            self.notify.notify_one();
        }
        if let Some(ref cb) = self.on_change {
            cb(in_use, capacity);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn bounds_concurrency_and_supports_dynamic_resize() {
        let pool = Arc::new(SessionPool::new(2));
        let (_cancel_tx, mut rx1) = watch::channel(false);
        let mut rx2 = rx1.clone();
        let mut rx3 = rx1.clone();
        let mut rx4 = rx1.clone();

        let p1 = pool.acquire(&mut rx1).await.unwrap();
        let p2 = pool.acquire(&mut rx2).await.unwrap();
        assert_eq!(pool.snapshot(), (2, 2));

        let acquired_count = Arc::new(AtomicUsize::new(0));
        let pool_c1 = pool.clone();
        let ac1 = acquired_count.clone();
        let h1 = tokio::spawn(async move {
            let permit = pool_c1.acquire(&mut rx3).await.unwrap();
            ac1.fetch_add(1, Ordering::SeqCst);
            permit
        });

        let pool_c2 = pool.clone();
        let ac2 = acquired_count.clone();
        let h2 = tokio::spawn(async move {
            let permit = pool_c2.acquire(&mut rx4).await.unwrap();
            ac2.fetch_add(1, Ordering::SeqCst);
            permit
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(acquired_count.load(Ordering::SeqCst), 0);

        // Resizing G from 2 -> 4 immediately unblocks both waiting tasks.
        pool.set_capacity(4);
        let p3 = tokio::time::timeout(Duration::from_secs(1), h1)
            .await
            .unwrap()
            .unwrap();
        let p4 = tokio::time::timeout(Duration::from_secs(1), h2)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(acquired_count.load(Ordering::SeqCst), 2);
        assert_eq!(pool.snapshot(), (4, 4));

        // Resizing G down to 1 while 4 permits are in use lets them finish naturally,
        // while a new waiter stays blocked until in_use drops below 1.
        pool.set_capacity(1);
        assert_eq!(pool.snapshot(), (4, 1));

        let mut rx5 = rx1.clone();
        let pool_c3 = pool.clone();
        let h3 = tokio::spawn(async move { pool_c3.acquire(&mut rx5).await });

        drop(p1);
        drop(p2);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(pool.snapshot(), (2, 1));
        assert!(!h3.is_finished());

        drop(p3);
        assert!(!h3.is_finished());

        drop(p4);
        let p5 = tokio::time::timeout(Duration::from_secs(1), h3)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(pool.snapshot(), (1, 1));
        drop(p5);
        assert_eq!(pool.snapshot(), (0, 1));
    }

    #[tokio::test]
    async fn cancellation_unblocks_waiter_without_leaking_permits() {
        let pool = Arc::new(SessionPool::new(1));
        let (_hold_tx, mut hold_rx) = watch::channel(false);
        let permit = pool.acquire(&mut hold_rx).await.unwrap();

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let pool_clone = pool.clone();
        let waiter = tokio::spawn(async move { pool_clone.acquire(&mut cancel_rx).await });

        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());

        cancel_tx.send(true).unwrap();
        let res = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(res, Err(SessionPoolCancelled)));
        assert_eq!(pool.snapshot(), (1, 1));

        drop(permit);
        assert_eq!(pool.snapshot(), (0, 1));
    }
}
