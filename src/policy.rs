use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    time::Duration,
};

/// Restart, backoff, and cancellation timeouts for a supervised task.
///
/// | Setting | Default |
/// | --- | --- |
/// | `max_restarts` / `healthy_after` | 5 restarts (6 failures) before a `60s` healthy run |
/// | `base_restart_delay` | `1s` |
/// | `max_restart_delay` | `30s` |
/// | `restart_jitter` | `0.1` |
/// | `stop_timeout` | `5s` |
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskPolicy {
    pub(crate) max_restarts: Option<u32>,
    pub(crate) healthy_after: Duration,
    pub(crate) base_restart_delay: Duration,
    pub(crate) max_restart_delay: Duration,
    pub(crate) restart_jitter: f64,
    pub(crate) stop_timeout: Duration,
}

impl TaskPolicy {
    /// Policy with the defaults listed on [`TaskPolicy`].
    pub const fn new() -> Self {
        Self {
            max_restarts: Some(5),
            healthy_after: Duration::from_secs(60),
            base_restart_delay: Duration::from_secs(1),
            max_restart_delay: Duration::from_secs(30),
            restart_jitter: 0.1,
            stop_timeout: Duration::from_secs(5),
        }
    }

    /// Declares a task [`Dead`](crate::TaskStatus::Dead) once it fails more
    /// than `max_restarts` consecutive times without staying alive for at least
    /// `healthy_after`.
    ///
    /// `max_restarts = 0` disables restarts. Pass [`Duration::MAX`] for
    /// `healthy_after` to enforce a lifetime restart budget that never resets.
    pub const fn with_restart_limit(mut self, max_restarts: u32, healthy_after: Duration) -> Self {
        self.max_restarts = Some(max_restarts);
        self.healthy_after = healthy_after;
        self
    }

    /// Never stop restarting a failing task. `healthy_after` still resets the
    /// backoff delay after a stable run.
    pub const fn with_unlimited_restarts(mut self) -> Self {
        self.max_restarts = None;
        self
    }

    /// Continuous uptime required for a run to reset consecutive failures and
    /// return backoff to `base_restart_delay`.
    pub const fn with_healthy_after(mut self, healthy_after: Duration) -> Self {
        self.healthy_after = healthy_after;
        self
    }

    /// Delay before the first restart; doubles on each consecutive failure.
    ///
    /// Raises `max_restart_delay` if it was smaller than `delay`.
    pub fn with_base_restart_delay(mut self, delay: Duration) -> Self {
        self.base_restart_delay = delay;
        if self.max_restart_delay < delay {
            self.max_restart_delay = delay;
        }
        self
    }

    /// Upper bound on the backoff delay.
    ///
    /// Lowers `base_restart_delay` if it exceeded `delay`.
    pub fn with_max_restart_delay(mut self, delay: Duration) -> Self {
        self.max_restart_delay = delay;
        if self.base_restart_delay > delay {
            self.base_restart_delay = delay;
        }
        self
    }

    /// Randomly shortens each restart delay by up to `fraction` (`0.0..=1.0`)
    /// of itself so tasks failing together do not retry in lockstep.
    ///
    /// # Panics
    ///
    /// Panics if `fraction` is `NaN`.
    pub fn with_restart_jitter(mut self, fraction: f64) -> Self {
        assert!(!fraction.is_nan(), "restart_jitter cannot be NaN");
        self.restart_jitter = fraction.clamp(0.0, 1.0);
        self
    }

    /// Time a cancelled run gets to return before its future is dropped.
    pub const fn with_stop_timeout(mut self, timeout: Duration) -> Self {
        self.stop_timeout = timeout;
        self
    }

    /// Maximum consecutive restarts before the task becomes [`Dead`](crate::TaskStatus::Dead), or `None` if unlimited.
    #[must_use]
    pub const fn max_restarts(&self) -> Option<u32> {
        self.max_restarts
    }

    /// Continuous uptime that resets consecutive failures and backoff.
    #[must_use]
    pub const fn healthy_after(&self) -> Duration {
        self.healthy_after
    }

    /// Initial restart backoff delay.
    #[must_use]
    pub const fn base_restart_delay(&self) -> Duration {
        self.base_restart_delay
    }

    /// Maximum restart backoff delay.
    #[must_use]
    pub const fn max_restart_delay(&self) -> Duration {
        self.max_restart_delay
    }

    /// Jitter fraction in `0.0..=1.0`.
    #[must_use]
    pub const fn restart_jitter(&self) -> f64 {
        self.restart_jitter
    }

    /// Grace period granted after cancellation before dropping the run future.
    #[must_use]
    pub const fn stop_timeout(&self) -> Duration {
        self.stop_timeout
    }

    pub(crate) fn backoff_delay(&self, consecutive_failures: u32) -> Duration {
        let factor = 2u32.saturating_pow(consecutive_failures.min(31));
        let delay = self
            .base_restart_delay
            .saturating_mul(factor)
            .min(self.max_restart_delay);
        jitter(delay, self.restart_jitter)
    }
}

impl Default for TaskPolicy {
    fn default() -> Self {
        Self::new()
    }
}

fn jitter(delay: Duration, fraction: f64) -> Duration {
    if fraction <= 0.0 || delay.is_zero() {
        return delay;
    }
    let bits = RandomState::new().build_hasher().finish() >> 11;
    #[allow(clippy::cast_precision_loss)]
    let draw = (bits as f64) * (1.0 / ((1u64 << 53) as f64));
    let scale = (1.0 - fraction * draw).clamp(0.0, 1.0);
    Duration::try_from_secs_f64(delay.as_secs_f64() * scale).unwrap_or(delay)
}
