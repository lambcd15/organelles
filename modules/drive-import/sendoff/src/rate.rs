//! Time-adjusted EMA (§ display): α = 1 − exp(−Δt/τ) weights by elapsed time,
//! not event count, so bursts of small completions don't skew the estimate.

pub struct RateEma {
    rate: f64,
    tau_secs: f64,
    primed: bool,
}

impl RateEma {
    pub fn new(tau_secs: f64) -> Self {
        Self {
            rate: 0.0,
            tau_secs,
            primed: false,
        }
    }

    pub fn sample(&mut self, dt_secs: f64, bytes: u64) {
        if dt_secs <= 0.0 {
            return;
        }
        let instant = bytes as f64 / dt_secs;
        // First sample primes directly; thereafter time-adjusted blending.
        if !self.primed {
            self.rate = instant;
            self.primed = true;
            return;
        }
        let alpha = 1.0 - (-dt_secs / self.tau_secs).exp();
        self.rate = alpha * instant + (1.0 - alpha) * self.rate;
    }

    pub fn rate_bytes_per_sec(&self) -> f64 {
        self.rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converges_to_constant_rate() {
        let mut ema = RateEma::new(3.0);
        for _ in 0..100 {
            ema.sample(0.1, 10_000_000);
        } // 100 MB/s in 0.1 s ticks
        assert!((ema.rate_bytes_per_sec() - 100e6).abs() / 100e6 < 0.01);
    }

    #[test]
    fn chunking_invariance() {
        // Same byte stream chopped differently → same estimate (± tolerance).
        // Constant-rate inputs converge similarly under any normalised EMA, so
        // this alone doesn't pin the time-adjusted mechanism; kept as a
        // coarse sanity check alongside `alpha_follows_elapsed_time`.
        let mut a = RateEma::new(3.0);
        let mut b = RateEma::new(3.0);
        for _ in 0..600 {
            a.sample(0.05, 5_000_000);
        } // 100 MB/s, fine ticks
        for _ in 0..30 {
            b.sample(1.0, 100_000_000);
        } // 100 MB/s, coarse ticks
        let (ra, rb) = (a.rate_bytes_per_sec(), b.rate_bytes_per_sec());
        assert!((ra - rb).abs() / ra < 0.05, "{ra} vs {rb}");
    }

    #[test]
    fn alpha_follows_elapsed_time() {
        // Pins the Δt-weighted blend directly: prime at 100 MB/s, then take
        // one dt == τ sample at 50 MB/s and check the exact alpha-weighted mix.
        let mut ema = RateEma::new(3.0);
        ema.sample(1.0, 100_000_000);
        ema.sample(3.0, 150_000_000);
        let alpha = 1.0 - (-1.0f64).exp();
        let expected = alpha * 50e6 + (1.0 - alpha) * 100e6;
        let actual = ema.rate_bytes_per_sec();
        assert!((actual - expected).abs() / expected < 1e-6, "{actual} vs {expected}");
    }

    #[test]
    fn zero_or_negative_dt_is_ignored() {
        let mut ema = RateEma::new(3.0);
        ema.sample(1.0, 100_000_000);
        ema.sample(0.0, 999_000_000);
        ema.sample(-1.0, 999_000_000);
        assert_eq!(ema.rate_bytes_per_sec(), 100e6, "non-positive dt must not perturb rate");
    }

    #[test]
    fn stall_decays_toward_zero() {
        let mut ema = RateEma::new(3.0);
        ema.sample(1.0, 100_000_000);
        for _ in 0..10 {
            ema.sample(1.0, 0);
        } // 10 s of zero-rate timer frames
        assert!(ema.rate_bytes_per_sec() < 5e6, "decayed after stall");
    }
}
