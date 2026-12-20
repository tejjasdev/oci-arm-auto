//! The retry loop: launch, and on a "come back later" answer wait and try again.

use std::time::Duration;

use crate::api::{Api as _, Instance, LaunchDetails};
use oci_request_signer::Client;
use oci_request_signer::{Error, Result};

/// Why an attempt is worth repeating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReason {
    /// "Out of host capacity" — the reason this tool exists.
    OutOfCapacity,
    /// HTTP 429.
    Throttled,
    /// Any other 5xx.
    ServerError,
    /// No answer at all. The request may or may not have reached OCI.
    Network,
}

/// Shortest wait the catcher will ever sleep between two attempts.
pub const MIN_INTERVAL: Duration = Duration::from_secs(60);
/// Default wait between attempts, before jitter.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(180);
/// Default jitter: each wait is the interval times a random factor in `1 ± 0.25`.
pub const DEFAULT_JITTER: f64 = 0.25;
/// Longest wait backoff can grow to (before jitter).
pub const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);

/// Decide whether `error` is worth retrying. `None` means stop.
///
/// The status code does the work: 4xx means the request itself is wrong (bad OCID, auth,
/// `LimitExceeded`) and will be just as wrong next time, while 5xx, 429 and network errors are
/// OCI's side and pass. The one exception is a capacity message on a 4xx, which OCI has used.
///
/// A *successful* answer we could not read is not retried: the instance may exist already, and
/// resending the same request would just return it again, forever.
pub fn classify(error: &Error) -> Option<RetryReason> {
    match error {
        Error::Transport(message) if is_unreadable_answer(message) => None,
        Error::Transport(_) => Some(RetryReason::Network),
        Error::Api(api) => {
            let message = api.message.to_ascii_lowercase();
            if message.contains("out of host capacity") || message.contains("out of capacity") {
                Some(RetryReason::OutOfCapacity)
            } else if api.status == 429 {
                Some(RetryReason::Throttled)
            } else if api.status >= 500 {
                Some(RetryReason::ServerError)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// True for the transport errors that mean "OCI answered, but we could not read it".
pub fn is_unreadable_answer(message: &str) -> bool {
    message.starts_with("unexpected response") || message.starts_with("non-UTF-8 response")
}

/// How long to sleep before the next attempt.
///
/// - Capacity answers (the normal case): the base interval.
/// - Anything else that is not a real "no" (429, 5xx, network): the interval doubled for every
///   such error in a row, up to `plan.max_backoff`, and never less than `Retry-After`.
/// - Then jitter, so the requests do not arrive on a fixed beat, and the hard floor.
///
/// `unit` is a random number in `[0, 1)`.
pub fn next_wait(
    reason: RetryReason,
    streak: u32,
    retry_after: Option<Duration>,
    plan: &Plan,
    unit: f64,
) -> Duration {
    let mut wait = plan.interval;
    if reason != RetryReason::OutOfCapacity {
        let factor = 2u32.saturating_pow(streak.min(16));
        wait = wait
            .saturating_mul(factor)
            .min(plan.max_backoff.max(plan.interval));
        if let Some(asked) = retry_after {
            wait = wait.max(asked);
        }
    }
    let jitter = plan.jitter.clamp(0.0, 0.9);
    let scale = 1.0 - jitter + 2.0 * jitter * unit.clamp(0.0, 1.0);
    wait.mul_f64(scale).max(plan.min_wait)
}

/// Something that can launch an instance — the OCI client, or a fake in tests.
pub trait Launcher {
    /// One `LaunchInstance` call.
    fn launch(&self, details: &LaunchDetails, retry_token: &str) -> Result<Instance>;
}

impl Launcher for Client {
    fn launch(&self, details: &LaunchDetails, retry_token: &str) -> Result<Instance> {
        self.launch_instance(details, retry_token)
    }
}

/// What to launch and how patiently.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Launch request; its availability domain is overwritten from `availability_domains`.
    pub details: LaunchDetails,
    /// Availability domains to rotate through, one per attempt.
    pub availability_domains: Vec<String>,
    /// Base wait between attempts.
    pub interval: Duration,
    /// Random spread of each wait, as a fraction: `0.25` waits `interval * (0.75..1.25)`.
    pub jitter: f64,
    /// Longest wait that backing off after 429 / 5xx / network errors may reach.
    pub max_backoff: Duration,
    /// No wait is ever shorter than this, whatever the settings say.
    pub min_wait: Duration,
    /// Give up after this many attempts; `None` keeps going.
    pub max_attempts: Option<u64>,
}

/// Progress, for the caller to display.
#[derive(Debug)]
pub enum Event<'a> {
    /// About to call `LaunchInstance`.
    Attempt {
        /// 1-based attempt number.
        number: u64,
        /// Availability domain of this attempt.
        availability_domain: &'a str,
    },
    /// The attempt failed but will be retried after `wait`.
    Retrying {
        /// The error OCI (or the network) gave.
        error: &'a Error,
        /// Why it is retryable.
        reason: RetryReason,
        /// How long until the next attempt.
        wait: Duration,
    },
}

/// What the loop needs from the outside world, so tests can run it instantly.
pub trait Environment {
    /// Report progress.
    fn event(&mut self, event: Event<'_>);
    /// Wait between attempts.
    fn sleep(&mut self, duration: Duration);
    /// A fresh `opc-retry-token`.
    fn new_token(&mut self) -> String;
    /// A random number in `[0, 1)`, for jitter.
    fn random_unit(&mut self) -> f64;
}

/// Launch until it works, a fatal error comes back, or `max_attempts` runs out.
pub fn run(launcher: &impl Launcher, plan: &Plan, env: &mut impl Environment) -> Result<Instance> {
    assert!(
        !plan.availability_domains.is_empty(),
        "a plan needs at least one availability domain"
    );
    let mut details = plan.details.clone();
    let mut ad_index = 0;
    let mut token = env.new_token();
    let mut attempt = 0;
    // Errors in a row that were not a plain "no capacity": drives the backoff.
    let mut streak: u32 = 0;

    loop {
        attempt += 1;
        details
            .availability_domain
            .clone_from(&plan.availability_domains[ad_index]);
        env.event(Event::Attempt {
            number: attempt,
            availability_domain: &details.availability_domain,
        });

        let error = match launcher.launch(&details, &token) {
            Ok(instance) => return Ok(instance),
            Err(error) => error,
        };
        let Some(reason) = classify(&error) else {
            return Err(error);
        };
        if plan.max_attempts.is_some_and(|max| attempt >= max) {
            return Err(error);
        }

        // After a network error the launch may have gone through without us hearing back.
        // Resending the identical request with the same token lets OCI hand back that
        // instance instead of creating a second one. Anything else got a definite "no", so
        // move on to the next AD with a new token.
        if reason != RetryReason::Network {
            ad_index = (ad_index + 1) % plan.availability_domains.len();
            token = env.new_token();
        }

        streak = if reason == RetryReason::OutOfCapacity {
            0
        } else {
            streak.saturating_add(1)
        };
        let retry_after = match &error {
            Error::Api(api) => api.retry_after,
            _ => None,
        };
        let wait = next_wait(reason, streak, retry_after, plan, env.random_unit());

        env.event(Event::Retrying {
            error: &error,
            reason,
            wait,
        });
        env.sleep(wait);
    }
}

/// A random `opc-retry-token`.
pub fn random_token() -> String {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the OS random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A random number in `[0, 1)`.
pub fn random_unit() -> f64 {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = [0u8; 8];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the OS random source is available");
    (u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};

    use super::*;
    use crate::api::{A1_FLEX, ShapeConfig, SourceDetails, VnicDetails};
    use oci_request_signer::ApiError;

    fn api(status: u16, code: &str, message: &str) -> Error {
        Error::Api(ApiError::new(status, code, message))
    }

    fn capacity() -> Error {
        api(500, "InternalError", "Out of host capacity.")
    }

    fn instance() -> Instance {
        Instance {
            id: "ocid1.instance.oc1..caught".into(),
            display_name: None,
            lifecycle_state: Some("PROVISIONING".into()),
            region: None,
        }
    }

    /// Replays scripted results and records what it was asked.
    struct FakeLauncher {
        results: RefCell<VecDeque<Result<Instance>>>,
        calls: RefCell<Vec<(String, String)>>,
    }

    impl FakeLauncher {
        fn new(results: Vec<Result<Instance>>) -> Self {
            Self {
                results: RefCell::new(results.into()),
                calls: RefCell::default(),
            }
        }
    }

    impl Launcher for FakeLauncher {
        fn launch(&self, details: &LaunchDetails, token: &str) -> Result<Instance> {
            self.calls
                .borrow_mut()
                .push((details.availability_domain.clone(), token.to_owned()));
            self.results
                .borrow_mut()
                .pop_front()
                .expect("unscripted call")
        }
    }

    #[derive(Default)]
    struct FakeEnv {
        sleeps: Vec<Duration>,
        tokens: u32,
        unit: Option<f64>,
    }

    impl Environment for FakeEnv {
        fn event(&mut self, _: Event<'_>) {}
        fn sleep(&mut self, d: Duration) {
            self.sleeps.push(d);
        }
        fn new_token(&mut self) -> String {
            self.tokens += 1;
            format!("t{}", self.tokens)
        }
        fn random_unit(&mut self) -> f64 {
            // 0.5 is "no jitter": the scale is exactly 1.
            self.unit.unwrap_or(0.5)
        }
    }

    fn plan(ads: &[&str]) -> Plan {
        Plan {
            details: LaunchDetails {
                availability_domain: String::new(),
                compartment_id: "c".into(),
                display_name: "d".into(),
                shape: A1_FLEX.into(),
                shape_config: ShapeConfig {
                    ocpus: 2.0,
                    memory_in_gbs: 12.0,
                },
                source_details: SourceDetails {
                    source_type: "image".into(),
                    image_id: "i".into(),
                    boot_volume_size_in_gbs: None,
                },
                create_vnic_details: VnicDetails {
                    subnet_id: "s".into(),
                    assign_public_ip: true,
                },
                metadata: BTreeMap::new(),
            },
            availability_domains: ads.iter().map(|s| s.to_string()).collect(),
            interval: Duration::from_secs(300),
            jitter: DEFAULT_JITTER,
            max_backoff: MAX_BACKOFF,
            min_wait: Duration::ZERO,
            max_attempts: None,
        }
    }

    #[test]
    fn classifies_by_status() {
        assert_eq!(classify(&capacity()), Some(RetryReason::OutOfCapacity));
        assert_eq!(
            classify(&api(400, "InvalidParameter", "Out of capacity for shape")),
            Some(RetryReason::OutOfCapacity)
        );
        assert_eq!(
            classify(&api(429, "TooManyRequests", "slow down")),
            Some(RetryReason::Throttled)
        );
        assert_eq!(
            classify(&api(502, "Http502", "<html>")),
            Some(RetryReason::ServerError)
        );
        assert_eq!(
            classify(&Error::Transport("reset".into())),
            Some(RetryReason::Network)
        );
        for fatal in [
            api(400, "LimitExceeded", "standard-a1-core-count"),
            api(401, "NotAuthenticated", "bad signature"),
            api(404, "NotAuthorizedOrNotFound", "nope"),
            api(400, "InvalidParameter", "bad image"),
        ] {
            assert_eq!(classify(&fatal), None, "{fatal}");
        }
    }

    #[test]
    fn retries_capacity_errors_rotating_ads_until_success() {
        let launcher = FakeLauncher::new(vec![Err(capacity()), Err(capacity()), Ok(instance())]);
        let mut env = FakeEnv::default();
        let got = run(&launcher, &plan(&["AD-1", "AD-2"]), &mut env).unwrap();

        assert_eq!(got.id, "ocid1.instance.oc1..caught");
        let calls = launcher.calls.borrow();
        let ads: Vec<_> = calls.iter().map(|(ad, _)| ad.as_str()).collect();
        assert_eq!(ads, ["AD-1", "AD-2", "AD-1"]);
        let tokens: Vec<_> = calls.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(tokens, ["t1", "t2", "t3"]);
        assert_eq!(env.sleeps, [Duration::from_secs(300); 2]);
    }

    #[test]
    fn network_errors_resend_the_same_request() {
        let launcher = FakeLauncher::new(vec![
            Err(Error::Transport("timed out".into())),
            Ok(instance()),
        ]);
        run(&launcher, &plan(&["AD-1", "AD-2"]), &mut FakeEnv::default()).unwrap();
        let calls = launcher.calls.borrow();
        assert_eq!(calls[0], calls[1], "same AD and same retry token");
    }

    #[test]
    fn stops_on_fatal_errors() {
        let launcher = FakeLauncher::new(vec![
            Err(capacity()),
            Err(api(400, "LimitExceeded", "too many cores")),
        ]);
        let mut env = FakeEnv::default();
        let err = run(&launcher, &plan(&["AD-1"]), &mut env).unwrap_err();
        assert!(err.to_string().contains("LimitExceeded"));
        assert_eq!(env.sleeps.len(), 1);
    }

    #[test]
    fn honours_max_attempts() {
        let launcher = FakeLauncher::new(vec![Err(capacity()), Err(capacity())]);
        let mut p = plan(&["AD-1"]);
        p.max_attempts = Some(2);
        let mut env = FakeEnv::default();
        let err = run(&launcher, &p, &mut env).unwrap_err();
        assert!(matches!(err, Error::Api(_)));
        assert_eq!(launcher.calls.borrow().len(), 2);
        assert_eq!(env.sleeps.len(), 1);
    }

    #[test]
    fn unreadable_success_answers_stop_the_loop() {
        for message in [
            "unexpected response from iaas: missing field `id`",
            "non-UTF-8 response from iaas: invalid utf-8",
        ] {
            assert_eq!(
                classify(&Error::Transport(message.into())),
                None,
                "{message}"
            );
        }
        let launcher = FakeLauncher::new(vec![Err(Error::Transport(
            "unexpected response from iaas: eof".into(),
        ))]);
        let mut env = FakeEnv::default();
        assert!(run(&launcher, &plan(&["AD-1"]), &mut env).is_err());
        assert!(env.sleeps.is_empty(), "must not wait and resend");
    }

    #[test]
    fn capacity_waits_the_base_interval_with_jitter() {
        let p = plan(&["AD-1"]);
        let base = p.interval;
        let wait = |unit| next_wait(RetryReason::OutOfCapacity, 0, None, &p, unit);
        assert_eq!(wait(0.5), base);
        assert_eq!(wait(0.0), base.mul_f64(0.75));
        assert!(wait(0.999_999) < base.mul_f64(1.25));
        assert!(wait(0.999_999) > base.mul_f64(1.24));
        // Capacity never backs off, whatever the streak.
        assert_eq!(
            next_wait(RetryReason::OutOfCapacity, 9, None, &p, 0.5),
            base
        );
    }

    #[test]
    fn throttling_backs_off_and_is_capped() {
        let p = plan(&["AD-1"]);
        let at = |streak| next_wait(RetryReason::Throttled, streak, None, &p, 0.5);
        assert_eq!(at(1), Duration::from_secs(600));
        assert_eq!(at(2), Duration::from_secs(1200));
        assert_eq!(at(3), MAX_BACKOFF, "1800s cap");
        assert_eq!(at(40), MAX_BACKOFF, "no overflow");
    }

    #[test]
    fn retry_after_is_a_minimum() {
        let p = plan(&["AD-1"]);
        let asked = Duration::from_secs(3600);
        assert_eq!(
            next_wait(RetryReason::Throttled, 1, Some(asked), &p, 0.5),
            asked
        );
    }

    #[test]
    fn nothing_waits_less_than_the_floor() {
        let mut p = plan(&["AD-1"]);
        p.interval = Duration::from_secs(60);
        p.min_wait = MIN_INTERVAL;
        // Jitter alone would give 45 s.
        assert_eq!(
            next_wait(RetryReason::OutOfCapacity, 0, None, &p, 0.0),
            MIN_INTERVAL
        );
    }

    #[test]
    fn a_throttle_streak_resets_after_a_capacity_answer() {
        let throttled = || api(429, "TooManyRequests", "slow down");
        let launcher = FakeLauncher::new(vec![
            Err(throttled()),
            Err(throttled()),
            Err(capacity()),
            Err(throttled()),
            Ok(instance()),
        ]);
        let mut env = FakeEnv::default();
        run(&launcher, &plan(&["AD-1"]), &mut env).unwrap();
        let secs: Vec<_> = env.sleeps.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, [600, 1200, 300, 600]);
    }

    #[test]
    fn random_units_are_in_range() {
        for _ in 0..1000 {
            let u = random_unit();
            assert!((0.0..1.0).contains(&u), "{u}");
        }
    }

    #[test]
    fn random_tokens_differ() {
        let a = random_token();
        assert_eq!(a.len(), 32);
        assert_ne!(a, random_token());
    }
}
