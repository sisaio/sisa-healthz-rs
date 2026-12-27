//! The registry: the checks, the poller that runs them, and the probes and report that read their
//! latest results.

use std::{
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, PoisonError, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::{FutureExt, future::join_all};
use tokio::{
    sync::Mutex as AsyncMutex,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval, timeout},
};
use tracing::Instrument;

use crate::{
    check::{CheckContext, DynCheck, HealthCheck, NamedCheck, check_fn},
    error::HealthError,
    metrics::METRICS,
    report::{CheckReport, HealthReport, Probe, ProbeLine, ProbeReport},
    result::HealthResult,
    settings::HealthSettings,
    status::Status,
};

/// The names of the registry's own probe lines, which no check may take.
const RESERVED_NAMES: [&str; 3] = ["startup", "shutdown", "poller"];

/// How many poll intervals may pass without new results before the `poller` line fails.
const STALE_INTERVALS: u32 = 3;

/// Whether `name` is non-empty ASCII letters, digits, `-`, `_` and `.`, and not reserved.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !RESERVED_NAMES.contains(&name)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// A check with its options settled at build time.
struct Registered {
    name: Arc<str>,
    tags: Vec<String>,
    timeout: Duration,
    failure: Status,
    check: Box<dyn DynCheck>,
}

impl Registered {
    fn has_tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|own| own == tag)
    }
}

/// One finished run of a check.
#[derive(Debug, Clone)]
struct Outcome {
    result: HealthResult,
    duration: Duration,
}

/// The latest run of every check, in the order the checks were added, and when it finished.
struct Latest {
    outcomes: Vec<Option<Outcome>>,
    completed_at: Instant,
}

struct Inner {
    checks: Vec<Registered>,
    poll_interval: Duration,
    stale_after: Duration,
    wait_for_start: bool,
    started: AtomicBool,
    draining: AtomicBool,
    running: AsyncMutex<()>,
    poller: Mutex<Weak<Poller>>,
    latest: RwLock<Latest>,
}

/// Runs one check under its timeout, catching a panic, and caps the result at the check's
/// failure status.
async fn run_check(registered: &Registered) -> Outcome {
    let context = CheckContext::new(registered.name.clone(), registered.timeout);
    let started = Instant::now();
    let span = tracing::debug_span!("health check", check = %registered.name);
    // A check can panic while creating its future or dropping it after a timeout.
    let checked = AssertUnwindSafe(async {
        let checking = registered.check.check_boxed(&context);
        timeout(registered.timeout, checking).await
    })
    .catch_unwind()
    .instrument(span)
    .await;
    let duration = started.elapsed();

    let result = match checked {
        Ok(Ok(result)) => result,
        Err(_panic) => HealthResult::unhealthy("the check panicked"),
        Ok(Err(_elapsed)) => HealthResult::unhealthy(format!(
            "timed out after {} ms",
            registered.timeout.as_millis()
        )),
    };

    Outcome {
        result: result.capped(registered.failure),
        duration,
    }
}

/// Logs a check's change of status: a warning when it gets worse or starts out unhealthy or
/// degraded, an info line when it gets better. A steady status logs nothing.
fn log_change(name: &str, previous: Option<Status>, outcome: &Outcome) {
    let status = outcome.result.status();
    let unchanged = previous == Some(status) || (previous.is_none() && status == Status::Healthy);

    if unchanged {
        return;
    }

    let description = outcome.result.description().unwrap_or_default();

    if previous.is_some_and(|before| status < before) {
        tracing::info!(check = name, %status, description, "health check improved");
    } else {
        let error = outcome.result.error().unwrap_or_default();

        tracing::warn!(check = name, %status, description, error, "health check got worse");
    }
}

/// The probe line of a check that has run.
fn checked_line(name: &str, result: &HealthResult) -> ProbeLine {
    let description = result.description().unwrap_or_default();

    match result.status() {
        Status::Healthy => ProbeLine::new(name, true, "ok"),
        Status::Degraded => ProbeLine::new(name, true, format!("degraded: {description}")),
        Status::Unhealthy => ProbeLine::new(name, false, format!("failed: {description}")),
    }
}

/// Builds a [`HealthRegistry`]: add checks, then set the options of the one added last.
///
/// `tags`, `report_only`, `timeout` and `failure` apply to the check added just before them.
/// Called before any check, they make [`build`](Self::build) fail with
/// [`HealthError::NoCheck`].
#[derive(Debug, Default)]
pub struct HealthRegistryBuilder {
    settings: HealthSettings,
    checks: Vec<NamedCheck>,
    wait_for_start: bool,
    misuse: Option<HealthError>,
}

impl HealthRegistryBuilder {
    /// Replaces the settings: the poll interval and the default timeout.
    pub fn settings(mut self, settings: HealthSettings) -> Self {
        self.settings = settings;
        self
    }

    /// Adds `check` under `name`, tagged [`READY`](crate::READY), with the default timeout.
    pub fn check(mut self, name: impl Into<String>, check: impl HealthCheck) -> Self {
        self.checks.push(NamedCheck::new(name, check));
        self
    }

    /// Adds a check made from a closure, as [`check_fn`] does.
    pub fn check_fn<F, Fut>(self, name: impl Into<String>, function: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HealthResult> + Send,
    {
        self.check(name, check_fn(function))
    }

    /// Adds a check with its options already set.
    // Not arithmetic, so `std::ops::Add` doesn't fit: this `add` puts a check in the builder.
    #[allow(clippy::should_implement_trait)]
    pub fn add(mut self, check: NamedCheck) -> Self {
        self.checks.push(check);
        self
    }

    /// Adds checks with their options already set, such as a crate's
    /// [`ProvidesHealthChecks::health_checks`](crate::ProvidesHealthChecks::health_checks).
    pub fn extend(mut self, checks: impl IntoIterator<Item = NamedCheck>) -> Self {
        self.checks.extend(checks);
        self
    }

    /// Sets the options of the check added last, or notes the misuse for `build`.
    fn configure_last(
        mut self,
        option: &'static str,
        configure: impl FnOnce(NamedCheck) -> NamedCheck,
    ) -> Self {
        match self.checks.pop() {
            Some(check) => self.checks.push(configure(check)),
            None => {
                self.misuse.get_or_insert(HealthError::NoCheck(option));
            }
        }

        self
    }

    /// Replaces the tags of the check added last, as [`NamedCheck::tags`] does.
    pub fn tags<I, T>(self, tags: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        self.configure_last("tags", |check| check.tags(tags))
    }

    /// Takes the check added last out of every probe, as [`NamedCheck::report_only`] does.
    pub fn report_only(self) -> Self {
        self.configure_last("report_only", NamedCheck::report_only)
    }

    /// Sets the timeout of the check added last, as [`NamedCheck::timeout`] does.
    pub fn timeout(self, timeout: Duration) -> Self {
        self.configure_last("timeout", |check| check.timeout(timeout))
    }

    /// Sets the worst status the check added last reports, as [`NamedCheck::failure`] does.
    pub fn failure(self, status: Status) -> Self {
        self.configure_last("failure", |check| check.failure(status))
    }

    /// Makes `/readyz` fail until [`HealthRegistry::mark_started`] is called, for work the
    /// process must finish before it takes traffic, such as warming a cache. Without it,
    /// `/readyz` waits only for every check's first run.
    pub fn wait_for_start(mut self) -> Self {
        self.wait_for_start = true;
        self
    }

    /// The registry, or why it can't be built: invalid settings, a name that is invalid or taken
    /// twice, a timeout outside 1 ms to 1 hour, a `failure` of [`Status::Healthy`], or an option
    /// set before any check.
    pub fn build(self) -> Result<HealthRegistry, HealthError> {
        if let Some(misuse) = self.misuse {
            return Err(misuse);
        }

        self.settings.validate()?;

        let mut checks: Vec<Registered> = Vec::with_capacity(self.checks.len());

        for check in self.checks {
            if !valid_name(&check.name) {
                return Err(HealthError::InvalidName(check.name));
            }

            if checks.iter().any(|other| *other.name == *check.name) {
                return Err(HealthError::DuplicateName(check.name));
            }

            let timeout = check.timeout.unwrap_or(self.settings.default_timeout());

            if !(Duration::from_millis(1)..=Duration::from_secs(60 * 60)).contains(&timeout) {
                return Err(HealthError::InvalidCheck {
                    name: check.name,
                    reason: format!(
                        "has a timeout of {timeout:?}; use a value from 1 ms to 1 hour"
                    ),
                });
            }

            if check.failure == Status::Healthy {
                return Err(HealthError::InvalidCheck {
                    name: check.name,
                    reason: "has failure Healthy, which would hide every failure; use Degraded or Unhealthy".into(),
                });
            }

            checks.push(Registered {
                name: Arc::from(check.name),
                tags: check.tags,
                timeout,
                failure: check.failure,
                check: check.check,
            });
        }

        let poll_interval = self.settings.poll_interval();
        let longest_timeout = checks
            .iter()
            .map(|check| check.timeout)
            .max()
            .unwrap_or_default();
        let outcomes = checks.iter().map(|_| None).collect();

        Ok(HealthRegistry {
            inner: Arc::new(Inner {
                checks,
                poll_interval,
                stale_after: poll_interval * STALE_INTERVALS + longest_timeout,
                wait_for_start: self.wait_for_start,
                started: AtomicBool::new(false),
                draining: AtomicBool::new(false),
                running: AsyncMutex::new(()),
                poller: Mutex::new(Weak::new()),
                latest: RwLock::new(Latest {
                    outcomes,
                    completed_at: Instant::now(),
                }),
            }),
        })
    }
}

/// The checks of one process, their latest results, and the probes that read them.
///
/// The poller started by [`spawn`](Self::spawn) runs every check side by side on each poll
/// interval. Probes and the report read the latest results and never run a check, so probe
/// traffic costs no database queries. Cloning is cheap and shares everything.
///
/// ```
/// use std::time::Duration;
///
/// use sisa_healthz_core::{HealthRegistry, HealthResult, Probe, Status};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), sisa_healthz_core::HealthError> {
/// let registry = HealthRegistry::builder()
///     .check_fn("database", async || HealthResult::healthy())
///     .timeout(Duration::from_secs(2))
///     .check_fn("search", async || HealthResult::unhealthy("index is rebuilding"))
///     .failure(Status::Degraded)
///     .build()?;
///
/// // A service calls `spawn` instead and keeps the handle; one run is enough here.
/// registry.run().await;
///
/// let readiness = registry.probe(Probe::Ready);
///
/// assert!(readiness.passed());
/// assert_eq!(
///     readiness.to_text(true),
///     "[+]database ok\n[+]search degraded: index is rebuilding\n[+]shutdown ok\n[+]poller ok\nreadyz check passed\n"
/// );
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct HealthRegistry {
    inner: Arc<Inner>,
}

impl HealthRegistry {
    /// Starts building a registry.
    pub fn builder() -> HealthRegistryBuilder {
        HealthRegistryBuilder::default()
    }

    /// Runs every check once, side by side, each under its timeout, and keeps the results for
    /// the probes and the report. Records the metrics and logs each change of status.
    /// Concurrent calls wait in queue order. Check timeouts start after the wait, so they
    /// do not bound the time spent in the queue.
    pub async fn run(&self) {
        let _running = self.inner.running.lock().await;
        let outcomes = join_all(self.inner.checks.iter().map(run_check)).await;
        let previous: Vec<Option<Status>> = self
            .inner
            .latest
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .outcomes
            .iter()
            .map(|before| before.as_ref().map(|outcome| outcome.result.status()))
            .collect();

        // Logged and recorded outside the results lock, so a slow log writer never holds up a probe.
        for ((registered, before), outcome) in self.inner.checks.iter().zip(previous).zip(&outcomes)
        {
            log_change(&registered.name, before, outcome);
            METRICS.record(&registered.name, outcome.result.status(), outcome.duration);
        }

        let mut latest = self
            .inner
            .latest
            .write()
            .unwrap_or_else(PoisonError::into_inner);

        latest.outcomes = outcomes.into_iter().map(Some).collect();
        latest.completed_at = Instant::now();
    }

    /// Schedules a poll now and at each interval. Each poll waits for its turn with [`Self::run`].
    /// Calls on any clone share the task on the original Tokio runtime. Keep that runtime running
    /// until the last handle drops and cancellation completes. A handle cannot move the task to
    /// a different runtime.
    pub fn spawn(&self) -> PollerHandle {
        let mut poller = self
            .inner
            .poller
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = poller.upgrade().filter(|active| !active.task.is_finished()) {
            return PollerHandle { _poller: active };
        }

        let registry = self.clone();

        let task = tokio::spawn(async move {
            let mut ticks = interval(registry.inner.poll_interval);

            // A slow run delays the next one instead of starting a burst to catch up.
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);

            loop {
                ticks.tick().await;
                registry.run().await;
            }
        });

        let active = Arc::new(Poller { task });
        *poller = Arc::downgrade(&active);
        PollerHandle { _poller: active }
    }

    /// Lets `/readyz` pass, for a registry built with
    /// [`wait_for_start`](HealthRegistryBuilder::wait_for_start). Call it once the process has
    /// finished its startup work.
    pub fn mark_started(&self) {
        self.inner.started.store(true, Ordering::Relaxed);
    }

    /// Makes `/readyz` fail from now on, so load balancers stop sending traffic while the process
    /// shuts down. `/livez` is unaffected: a draining process is working as it should, and
    /// restarting it is the one thing that would hurt. Call it first on SIGTERM, wait a few
    /// seconds for the endpoints to update, then stop the server.
    pub fn begin_draining(&self) {
        self.inner.draining.store(true, Ordering::Relaxed);
    }

    /// Whether [`begin_draining`](Self::begin_draining) was called.
    pub fn is_draining(&self) -> bool {
        self.inner.draining.load(Ordering::Relaxed)
    }

    /// The `poller` line: failing once no run has finished for three poll intervals plus the
    /// longest timeout, which means the poller stopped or was never started.
    fn poller_line(&self, latest: &Latest) -> ProbeLine {
        let since = latest.completed_at.elapsed();

        if since > self.inner.stale_after {
            ProbeLine::new(
                "poller",
                false,
                format!(
                    "failed: no results for {} s; is the poller running?",
                    since.as_secs()
                ),
            )
        } else {
            ProbeLine::new("poller", true, "ok")
        }
    }

    /// The answer of `probe`, from the latest results.
    ///
    /// A check that hasn't run yet fails `/readyz` and passes `/livez`, so a starting pod gets no
    /// traffic and isn't restarted either. `/readyz` also fails while draining and, with
    /// [`wait_for_start`](HealthRegistryBuilder::wait_for_start), until started. Both fail once
    /// the results are stale.
    pub fn probe(&self, probe: Probe) -> ProbeReport {
        let latest = self
            .inner
            .latest
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let mut lines = Vec::new();

        for (registered, outcome) in self.inner.checks.iter().zip(&latest.outcomes) {
            if !registered.has_tag(probe.tag()) {
                continue;
            }

            lines.push(match outcome {
                Some(outcome) => checked_line(&registered.name, &outcome.result),
                None => ProbeLine::new(&*registered.name, probe == Probe::Live, "pending"),
            });
        }

        if probe == Probe::Ready {
            if self.inner.wait_for_start {
                lines.push(if self.inner.started.load(Ordering::Relaxed) {
                    ProbeLine::new("startup", true, "ok")
                } else {
                    ProbeLine::new("startup", false, "failed: not started yet")
                });
            }

            lines.push(if self.is_draining() {
                ProbeLine::new("shutdown", false, "failed: draining")
            } else {
                ProbeLine::new("shutdown", true, "ok")
            });
        }

        lines.push(self.poller_line(&latest));

        ProbeReport::new(probe, lines)
    }

    /// Every check's latest result, for the `/health` report. Once the results are stale, the
    /// report is unhealthy and says so, as both probes do.
    pub fn report(&self) -> HealthReport {
        let latest = self
            .inner
            .latest
            .read()
            .unwrap_or_else(PoisonError::into_inner);

        let checks = self
            .inner
            .checks
            .iter()
            .zip(&latest.outcomes)
            .map(|(registered, outcome)| CheckReport {
                name: registered.name.to_string(),
                tags: registered.tags.clone(),
                status: outcome.as_ref().map(|ran| ran.result.status()),
                description: outcome
                    .as_ref()
                    .and_then(|ran| ran.result.description().map(str::to_string)),
                details: outcome
                    .as_ref()
                    .map(|ran| ran.result.details().clone())
                    .unwrap_or_default(),
                duration: outcome.as_ref().map(|ran| ran.duration),
            })
            .collect();

        HealthReport {
            checks,
            draining: self.is_draining(),
            stale: latest.completed_at.elapsed() > self.inner.stale_after,
        }
    }
}

// Shows the checks' names and the probe state, never a result's error.
impl std::fmt::Debug for HealthRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.inner.checks.iter().map(|check| &*check.name).collect();

        formatter
            .debug_struct("HealthRegistry")
            .field("checks", &names)
            .field("poll_interval", &self.inner.poll_interval)
            .field("draining", &self.is_draining())
            .finish_non_exhaustive()
    }
}

// The registry keeps only a weak reference because the task owns a registry clone.
#[derive(Debug)]
struct Poller {
    task: JoinHandle<()>,
}

// Stops the task when the last handle drops.
impl Drop for Poller {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Keeps the shared poller running until the last handle drops.
#[derive(Debug)]
#[must_use = "the poller stops when its last handle drops"]
pub struct PollerHandle {
    _poller: Arc<Poller>,
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::{EventLoopCheck, LIVE};

    fn registry(builder: HealthRegistryBuilder) -> HealthRegistry {
        builder.build().expect("the test builds a valid registry")
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_passes_when_every_check_is_healthy() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("postgres", async || HealthResult::healthy())
                .check_fn("redis", async || HealthResult::healthy()),
        );

        health.run().await;

        assert!(health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn one_unhealthy_check_fails_readiness() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("postgres", async || HealthResult::healthy())
                .check_fn("nats", async || HealthResult::unhealthy("disconnected")),
        );

        health.run().await;

        let readiness = health.probe(Probe::Ready);

        assert!(!readiness.passed());
        assert_eq!(
            readiness.to_text(false),
            "[-]nats failed: disconnected\nreadyz check failed\n"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_degraded_check_keeps_readiness() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("search", async || HealthResult::degraded("rebuilding")),
        );

        health.run().await;

        assert!(health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn failure_degraded_reports_an_unhealthy_check_as_degraded() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("redis", async || {
                    HealthResult::unhealthy("connection refused")
                })
                .failure(Status::Degraded),
        );

        health.run().await;

        assert!(health.probe(Probe::Ready).passed());
        assert_eq!(health.report().status(), Status::Degraded);
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_past_its_timeout_fails() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("slow", async || {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    HealthResult::healthy()
                })
                .timeout(Duration::from_millis(500)),
        );

        health.run().await;

        let readiness = health.probe(Probe::Ready);
        let line = &readiness.lines()[0];

        assert!(!line.passed());
        assert_eq!(line.message(), "failed: timed out after 500 ms");
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_during_timeout_cleanup_does_not_stop_the_poller() {
        struct Guard;

        // Reproduces a check whose cleanup panics on cancellation.
        impl Drop for Guard {
            fn drop(&mut self) {
                panic!("cleanup failed");
            }
        }

        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let health = registry(
            HealthRegistry::builder()
                .check_fn("broken", async || {
                    let _guard = Guard;
                    std::future::pending::<HealthResult>().await
                })
                .timeout(Duration::from_millis(100))
                .check_fn("sibling", move || {
                    counted.fetch_add(1, Ordering::Relaxed);
                    async { HealthResult::healthy() }
                }),
        );

        let _poller = health.spawn();
        tokio::time::sleep(Duration::from_secs(6)).await;

        let readiness = health.probe(Probe::Ready);
        assert_eq!(readiness.lines()[0].message(), "failed: the check panicked");
        assert!(readiness.lines()[1].passed());
        assert_eq!(runs.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_check_fails_without_stopping_the_others() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("broken", async || -> HealthResult {
                    panic!("bug in a check")
                })
                .check_fn("postgres", async || HealthResult::healthy()),
        );

        health.run().await;

        let lines = health.probe(Probe::Ready).lines().to_vec();

        assert_eq!(lines[0].message(), "failed: the check panicked");
        assert!(lines[1].passed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_that_panics_before_its_future_fails_too() {
        let health = registry(
            HealthRegistry::builder()
                // Not an async closure: the panic comes before there is a future to catch it in.
                .check_fn("broken", || -> std::future::Ready<HealthResult> {
                    panic!("bug before the future")
                })
                .check_fn("postgres", async || HealthResult::healthy()),
        );

        health.run().await;

        let lines = health.probe(Probe::Ready).lines().to_vec();

        assert_eq!(lines[0].message(), "failed: the check panicked");
        assert!(lines[1].passed());
    }

    #[tokio::test(start_paused = true)]
    async fn before_the_first_run_readiness_fails_and_liveness_passes() {
        let health = registry(
            HealthRegistry::builder()
                .add(NamedCheck::new("event-loop", EventLoopCheck::default()).tags([LIVE]))
                .check_fn("postgres", async || HealthResult::healthy()),
        );

        assert!(health.probe(Probe::Live).passed());
        assert!(!health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn draining_fails_readiness_but_not_liveness() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("event-loop", async || HealthResult::healthy())
                .tags([LIVE]),
        );

        health.run().await;
        health.begin_draining();

        assert!(health.probe(Probe::Live).passed());
        assert!(!health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_start_holds_readiness_until_started() {
        let health = registry(HealthRegistry::builder().wait_for_start());

        health.run().await;
        assert!(!health.probe(Probe::Ready).passed());

        health.mark_started();
        assert!(health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn stale_results_fail_both_probes() {
        let health = registry(HealthRegistry::builder());

        health.run().await;
        // Default settings: 3 intervals of 5 s, plus no check timeout.
        tokio::time::advance(Duration::from_secs(16)).await;

        assert!(!health.probe(Probe::Live).passed());
        assert!(!health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_report_fails_and_says_why() {
        let health = registry(
            HealthRegistry::builder().check_fn("postgres", async || HealthResult::healthy()),
        );

        health.run().await;
        assert_eq!(health.report().http_status_code(), 200);

        // Default settings: 3 intervals of 5 s, plus the check's 2 s timeout.
        tokio::time::advance(Duration::from_secs(18)).await;

        let report = health.report();
        let json = report.to_json();

        assert!(report.stale());
        assert_eq!(report.http_status_code(), 503);
        assert_eq!(json["status"], "fail");
        assert_eq!(json["checks"]["postgres"][0]["status"], "pass");
        assert_eq!(
            json["notes"][0],
            "stale: no new results; /livez and /readyz fail"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_stale_limit_counts_the_longest_timeout() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("slow", async || HealthResult::healthy())
                .timeout(Duration::from_secs(10)),
        );

        health.run().await;
        // 3 intervals of 5 s, plus the 10 s a poll may take.
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(health.probe(Probe::Ready).passed());

        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(!health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_runs_publish_in_order() {
        let first = AtomicBool::new(true);
        let health = registry(HealthRegistry::builder().check_fn("database", move || {
            let slow = first.swap(false, Ordering::Relaxed);
            async move {
                if slow {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    HealthResult::healthy()
                } else {
                    HealthResult::unhealthy("down")
                }
            }
        }));

        let other = health.clone();
        let mut older = std::pin::pin!(health.run());
        let mut newer = std::pin::pin!(other.run());
        assert!(futures_util::poll!(&mut older).is_pending());
        assert!(futures_util::poll!(&mut newer).is_pending());
        assert_eq!(health.report().checks()[0].status(), None);

        older.await;
        newer.await;
        assert!(!health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn an_overdue_tick_waits_behind_a_queued_manual_run() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("slow", async || {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    HealthResult::healthy()
                })
                .timeout(Duration::from_secs(15)),
        );

        let _poller = health.spawn();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(health.inner.running.try_lock().is_err());

        // The first run ends at 10 s. The tick due at 5 s must give the manual run its turn.
        timeout(Duration::from_secs(21), health.run())
            .await
            .expect("the manual run finishes at 20 s");
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_poll_releases_the_next_run() {
        let health = registry(HealthRegistry::builder().check_fn("slow", async || {
            tokio::time::sleep(Duration::from_secs(1)).await;
            HealthResult::healthy()
        }));

        let mut owner = Box::pin(health.run());
        let mut waiting = std::pin::pin!(health.run());
        assert!(futures_util::poll!(&mut owner).is_pending());
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(owner);

        timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the next run completes");
        assert!(health.probe(Probe::Ready).passed());
    }

    #[test]
    fn a_new_runtime_can_replace_a_stopped_poller_with_an_active_run() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .expect("the test runtime starts")
        };
        let first = AtomicBool::new(true);
        let health = registry(HealthRegistry::builder().check_fn("database", move || {
            let pending = first.swap(false, Ordering::Relaxed);
            async move {
                if pending {
                    std::future::pending::<()>().await;
                }
                HealthResult::healthy()
            }
        }));

        let original = runtime();
        let _old_handle = original.block_on(async {
            let poller = health.spawn();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(health.inner.running.try_lock().is_err());
            poller
        });
        drop(original);

        runtime().block_on(async {
            let _replacement = health.spawn();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(health.probe(Probe::Ready).passed());
        });
    }

    #[tokio::test(start_paused = true)]
    async fn clones_share_one_poller_until_the_last_handle_drops() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let health = registry(HealthRegistry::builder().check_fn("counted", move || {
            counted.fetch_add(1, Ordering::Relaxed);
            async { HealthResult::healthy() }
        }));

        let first = health.spawn();
        let second = health.clone().spawn();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        drop(first);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        drop(second);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(runs.load(Ordering::Relaxed), 2);

        let _restarted = health.spawn();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(runs.load(Ordering::Relaxed), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn the_poller_keeps_the_results_fresh() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let health = registry(HealthRegistry::builder().check_fn("counted", move || {
            counted.fetch_add(1, Ordering::Relaxed);
            async { HealthResult::healthy() }
        }));

        let _poller = health.spawn();
        tokio::time::sleep(Duration::from_secs(60)).await;

        assert!(runs.load(Ordering::Relaxed) >= 12);
        assert!(health.probe(Probe::Ready).passed());
    }

    #[tokio::test(start_paused = true)]
    async fn the_poller_stops_when_its_handle_drops() {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let health = registry(HealthRegistry::builder().check_fn("counted", move || {
            counted.fetch_add(1, Ordering::Relaxed);
            async { HealthResult::healthy() }
        }));

        let poller = health.spawn();
        tokio::time::sleep(Duration::from_secs(12)).await;
        drop(poller);

        let before = runs.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(60)).await;

        assert_eq!(before, 3);
        assert_eq!(runs.load(Ordering::Relaxed), before);
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_never_carries_the_error() {
        let health = registry(HealthRegistry::builder().check_fn("postgres", async || {
            let error = std::io::Error::other("no route to db-1.internal");

            HealthResult::unhealthy("PostgreSQL check failed").with_error(&error)
        }));

        health.run().await;

        let probe = health.probe(Probe::Ready).to_text(true);
        let report = health.report().to_json().to_string();

        assert!(probe.contains("PostgreSQL check failed"));
        assert!(!probe.contains("db-1.internal"));
        assert!(!report.contains("db-1.internal"));
    }

    #[tokio::test(start_paused = true)]
    async fn the_report_says_when_it_drains() {
        let health = registry(HealthRegistry::builder());

        assert_eq!(health.report().to_json().get("notes"), None);

        health.begin_draining();

        assert_eq!(
            health.report().to_json()["notes"][0],
            "draining: /readyz fails"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn report_only_checks_stay_out_of_the_probes() {
        let health = registry(
            HealthRegistry::builder()
                .check_fn("crm-api", async || HealthResult::unhealthy("down"))
                .report_only(),
        );

        health.run().await;

        assert!(health.probe(Probe::Ready).passed());
        assert_eq!(health.report().status(), Status::Unhealthy);
    }

    #[test]
    fn an_option_before_any_check_is_an_error() {
        let built = HealthRegistry::builder()
            .timeout(Duration::from_secs(1))
            .build();

        assert_eq!(built.err(), Some(HealthError::NoCheck("timeout")));
    }

    #[test]
    fn names_must_be_unique() {
        let built = HealthRegistry::builder()
            .check_fn("postgres", async || HealthResult::healthy())
            .check_fn("postgres", async || HealthResult::healthy())
            .build();

        assert_eq!(
            built.err(),
            Some(HealthError::DuplicateName("postgres".into()))
        );
    }

    #[test]
    fn reserved_and_odd_names_are_rejected() {
        for name in ["shutdown", "", "my check", "[x]"] {
            let built = HealthRegistry::builder()
                .check_fn(name, async || HealthResult::healthy())
                .build();

            assert_eq!(built.err(), Some(HealthError::InvalidName(name.into())));
        }
    }

    #[test]
    fn a_failure_of_healthy_is_rejected() {
        let hidden = HealthRegistry::builder()
            .check_fn("cache", async || HealthResult::healthy())
            .failure(Status::Healthy)
            .build();

        assert!(matches!(hidden, Err(HealthError::InvalidCheck { .. })));
    }

    #[test]
    fn check_timeouts_range_from_one_millisecond_to_one_hour() {
        let build = |timeout| {
            HealthRegistry::builder()
                .check_fn("cache", async || HealthResult::healthy())
                .timeout(timeout)
                .build()
        };
        let minimum = Duration::from_millis(1);
        let maximum = Duration::from_secs(3600);
        let step = Duration::from_nanos(1);

        assert!(build(minimum).is_ok());
        assert!(build(maximum).is_ok());
        for invalid in [Duration::ZERO, step, minimum - step, maximum + step] {
            assert!(matches!(
                build(invalid),
                Err(HealthError::InvalidCheck { .. })
            ));
        }
    }
}
