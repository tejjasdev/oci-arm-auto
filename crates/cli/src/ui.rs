//! Terminal output.

use std::io::{IsTerminal as _, Write as _};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oci_arm_catcher_core::{Environment, Event, RetryReason, catcher};

/// Prints progress, counts down between attempts, and notifies on the way out.
pub struct Console {
    started: Instant,
    interactive: bool,
}

impl Console {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            interactive: std::io::stdout().is_terminal(),
        }
    }

    /// `[<UTC time> +hh:mm:ss]`: the wall clock for matching a log line to the outside world,
    /// and the time since start for how long the hunt has been running.
    fn stamp(&self) -> String {
        let s = self.started.elapsed().as_secs();
        format!(
            "[{} +{:02}:{:02}:{:02}]",
            utc_now(),
            s / 3600,
            s / 60 % 60,
            s % 60
        )
    }
}

impl Environment for Console {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Attempt {
                number,
                availability_domain,
            } => println!(
                "{} Attempt #{number}  {}",
                dim(&self.stamp()),
                dim(&format!("({availability_domain})"))
            ),
            Event::Retrying {
                error,
                reason,
                wait,
            } => {
                let label = match reason {
                    RetryReason::OutOfCapacity => "no capacity yet",
                    RetryReason::Throttled => "throttled",
                    RetryReason::ServerError => "OCI server error",
                    RetryReason::Network => "network error, resending the same request",
                };
                // "Code: message" -> code in red, so a new kind of error stands out.
                let text = error.to_string();
                let line = match text.split_once(": ") {
                    Some((code, message)) => format!("{}: {message}", red(code)),
                    None => red(&text),
                };
                println!(
                    "  -> {line}  {}",
                    dim(&format!("[{label}, next try in {}]", human(wait)))
                );
            }
        }
    }

    fn sleep(&mut self, duration: Duration) {
        if !self.interactive {
            std::thread::sleep(duration);
            return;
        }
        let end = Instant::now() + duration;
        let mut out = std::io::stdout();
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            let s = left.as_secs();
            let _ = write!(
                out,
                "\r  {}",
                yellow(&format!("... next attempt in {:02}:{:02} ", s / 60, s % 60))
            );
            let _ = out.flush();
            std::thread::sleep(left.min(Duration::from_secs(1)));
        }
        let _ = write!(out, "\r\x1b[K");
        let _ = out.flush();
    }

    fn new_token(&mut self) -> String {
        catcher::random_token()
    }

    fn random_unit(&mut self) -> f64 {
        catcher::random_unit()
    }
}

/// `3m12s`, `45s`.
pub fn human(duration: Duration) -> String {
    let s = duration.as_secs();
    if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// The current time as `2026-12-20 07:20:11Z`.
pub fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_utc(secs)
}

fn format_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (H. Hinnant), valid for the whole range we care about.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// ANSI styling only on a terminal, and never with `NO_COLOR` set (https://no-color.org).
fn color() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
    })
}

fn paint(code: &str, text: &str) -> String {
    if color() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub fn dim(text: &str) -> String {
    paint("2", text)
}

pub fn red(text: &str) -> String {
    paint("31", text)
}

pub fn yellow(text: &str) -> String {
    paint("33", text)
}

pub fn green(text: &str) -> String {
    paint("1;32", text)
}

/// Print an error and its causes to stderr.
pub fn report_error(error: &anyhow::Error) {
    eprintln!("error: {error}");
    for cause in error.chain().skip(1) {
        eprintln!("  caused by: {cause}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_timestamps() {
        assert_eq!(format_utc(0), "1970-01-01 00:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29 00:00:00Z");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14 22:13:20Z");
        assert_eq!(format_utc(1_797_726_011), "2026-12-20 00:20:11Z");
    }

    #[test]
    fn formats_waits() {
        assert_eq!(human(Duration::from_secs(45)), "45s");
        assert_eq!(human(Duration::from_secs(192)), "3m12s");
    }
}
