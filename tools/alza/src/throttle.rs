use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// Lets `burst` requests out back to back, then one per `interval`; an idle period restores the burst.
pub struct Throttle {
    interval: Duration,
    allowance: Duration,
    next_slot: Mutex<Instant>,
}

impl Throttle {
    pub fn new(interval: Duration, burst: u32) -> Self {
        Self { interval, allowance: interval * burst.saturating_sub(1), next_slot: Mutex::new(Instant::now()) }
    }

    pub async fn acquire(&self) {
        // The lock is held across the sleep so waiters leave in arrival order.
        let mut next_slot = self.next_slot.lock().await;
        let slot = (*next_slot).max(Instant::now());
        *next_slot = slot + self.interval;
        if let Some(start) = slot.checked_sub(self.allowance) {
            tokio::time::sleep_until(start).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn elapsed_per_acquire(throttle: &Throttle, n: usize) -> Vec<u64> {
        let start = Instant::now();
        let mut out = Vec::new();
        for _ in 0..n {
            throttle.acquire().await;
            out.push(start.elapsed().as_millis() as u64);
        }
        out
    }

    #[tokio::test(start_paused = true)]
    async fn burst_goes_out_at_once_then_one_per_interval() {
        let throttle = Throttle::new(Duration::from_millis(300), 3);
        assert_eq!(elapsed_per_acquire(&throttle, 6).await, vec![0, 0, 0, 300, 600, 900]);
    }

    #[tokio::test(start_paused = true)]
    async fn burst_of_one_spaces_every_request() {
        let throttle = Throttle::new(Duration::from_millis(300), 1);
        assert_eq!(elapsed_per_acquire(&throttle, 3).await, vec![0, 300, 600]);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_time_restores_the_burst() {
        let throttle = Throttle::new(Duration::from_millis(300), 2);
        assert_eq!(elapsed_per_acquire(&throttle, 3).await, vec![0, 0, 300]);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(elapsed_per_acquire(&throttle, 3).await, vec![0, 0, 300]);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_interval_never_waits() {
        let throttle = Throttle::new(Duration::ZERO, 1);
        assert_eq!(elapsed_per_acquire(&throttle, 4).await, vec![0, 0, 0, 0]);
    }
}
