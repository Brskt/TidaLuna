use std::time::Instant;

/// The smallest burst a bucket keeps: one byte, the unit `try_consume` takes. Under it no
/// request is ever granted a byte, and a serving pass spins on bites of zero.
const MIN_BURST: f64 = 1.0;

pub(super) struct TokenBucket {
    pub(super) tokens: f64,
    burst: f64,
    pub(super) rate: f64, // bytes/sec
    last_refill: Instant,
}

impl TokenBucket {
    pub(super) fn new(rate: f64, burst: f64) -> Self {
        let mut bucket = Self {
            tokens: 0.0,
            burst: MIN_BURST,
            rate,
            last_refill: Instant::now(),
        };
        bucket.retune(rate, burst);
        bucket.tokens = bucket.burst; // start full
        bucket
    }

    /// The one writer of `burst`, which it holds at `MIN_BURST` or more.
    pub(super) fn retune(&mut self, rate: f64, burst: f64) {
        self.rate = rate;
        self.burst = burst.max(MIN_BURST);
    }

    pub(super) fn burst(&self) -> f64 {
        self.burst
    }

    pub(super) fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + self.rate * elapsed).min(self.burst);
    }

    /// Grants when the full requested amount is available.
    /// Callers must ensure requested <= burst to avoid deadlock.
    pub(super) fn try_consume(&mut self, requested: u32) -> bool {
        if self.tokens >= requested as f64 {
            self.tokens -= requested as f64;
            true
        } else {
            false
        }
    }
}
