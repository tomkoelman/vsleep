//! vsleep: sleep for a number of seconds while showing a countdown.
//!
//! The countdown is drawn on stderr (only when it is a terminal) and is
//! erased when the sleep finishes or when the process is interrupted.

use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const USAGE: &str = "usage: vsleep SECONDS  (suffixes s, m, h, d allowed)";

const CLEAR_LINE: &str = "\r\x1b[2K";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";

/// Signals that terminate the countdown (after cleaning up the terminal).
const TERMINATING: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

struct Display {
    enabled: bool,
    deadline: Instant,
    /// Set by `finish`; afterwards nothing is drawn, so a signal arriving
    /// between the final erase and process exit cannot leave output behind.
    finished: bool,
    /// True while a countdown is on screen; `erase` is a no-op otherwise, so
    /// a run that never drew (e.g. `vsleep 0`) writes nothing at all.
    drawn: bool,
}

impl Display {
    /// Writes only while we own the terminal: a background job (started with
    /// `&`, or resumed with `bg`) must not draw over or clear the shell prompt.
    /// Returns whether anything was written.
    fn write(&self, s: &str) -> bool {
        if !(self.enabled && is_foreground()) {
            return false;
        }
        let mut err = io::stderr().lock();
        let _ = err.write_all(s.as_bytes());
        let _ = err.flush();
        true
    }

    /// Hides the cursor on every draw, so a job that moves from the background
    /// to the foreground (`fg`) ends up hidden without separate bookkeeping.
    fn draw(&mut self) {
        if self.finished {
            return;
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let text = format!("{CLEAR_LINE}{HIDE_CURSOR}{}", format_remaining(remaining));
        self.drawn |= self.write(&text);
    }

    fn erase(&mut self) {
        if self.drawn {
            self.write(&format!("{CLEAR_LINE}{SHOW_CURSOR}"));
            self.drawn = false;
        }
    }

    fn finish(&mut self) {
        self.erase();
        self.finished = true;
    }
}

/// True when our process group is the foreground group of stderr's terminal.
fn is_foreground() -> bool {
    unsafe { libc::tcgetpgrp(libc::STDERR_FILENO) == libc::getpgrp() }
}

/// Whole seconds left, rounded up, so the display ends on "1s" and never shows "0s".
fn ceil_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

/// Formats like the nice-duration Python module: "2w3d4h5m30s", zero units omitted.
fn format_remaining(d: Duration) -> String {
    compound_duration::format_wdhms(ceil_secs(d))
}

/// Parses "10", "2.5", "90s", "5m", "1.5h", "1d".
fn parse_duration(arg: &str) -> Option<Duration> {
    let (num, mult) = match arg.char_indices().last()? {
        (i, 's') => (&arg[..i], 1.0),
        (i, 'm') => (&arg[..i], 60.0),
        (i, 'h') => (&arg[..i], 3600.0),
        (i, 'd') => (&arg[..i], 86400.0),
        _ => (arg, 1.0),
    };
    let secs = num.parse::<f64>().ok()? * mult;
    Duration::try_from_secs_f64(secs).ok()
}

fn sigset(signals: &[libc::c_int]) -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &sig in signals {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

/// Handles signals synchronously on a dedicated thread. All handled signals are
/// blocked in every other thread, so no async-signal-safety concerns arise.
fn spawn_signal_thread(display: Arc<Mutex<Display>>) {
    let mut all = TERMINATING.to_vec();
    all.push(libc::SIGTSTP);
    let set = sigset(&all);
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }

    thread::spawn(move || loop {
        let mut sig: libc::c_int = 0;
        if unsafe { libc::sigwait(&set, &mut sig) } != 0 {
            continue;
        }
        let mut guard = display.lock().unwrap_or_else(|e| e.into_inner());
        guard.erase();
        if sig == libc::SIGTSTP {
            // Suspend with the terminal clean; redraw once continued (a no-op
            // if continued with `bg`).
            unsafe { libc::kill(libc::getpid(), libc::SIGSTOP) };
            guard.draw();
            continue;
        }
        // Die from the signal itself so the parent shell sees the real cause.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            let one = sigset(&[sig]);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &one, std::ptr::null_mut());
            libc::raise(sig);
            libc::_exit(128 + sig);
        }
    });
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let deadline = match args.as_slice() {
        [_, arg] => match parse_duration(arg).and_then(|d| Instant::now().checked_add(d)) {
            Some(deadline) => deadline,
            None => {
                eprintln!("vsleep: invalid duration: {arg}");
                return ExitCode::from(2);
            }
        },
        [_] => {
            eprintln!("vsleep {VERSION}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let display = Arc::new(Mutex::new(Display {
        enabled: io::stderr().is_terminal(),
        deadline,
        finished: false,
        drawn: false,
    }));
    spawn_signal_thread(Arc::clone(&display));

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        display.lock().unwrap().draw();
        // Sleep until the displayed number would change (or the deadline).
        let next_change = Duration::from_secs(ceil_secs(remaining) - 1);
        thread::sleep(remaining - next_change);
    }

    display.lock().unwrap().finish();
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("10"), Some(Duration::from_secs(10)));
        assert_eq!(parse_duration("2.5"), Some(Duration::from_millis(2500)));
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("1d"), Some(Duration::from_secs(86400)));
        assert_eq!(parse_duration("-1"), None);
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration(""), None);
    }

    #[test]
    fn formats_remaining() {
        let f = |s| format_remaining(Duration::from_secs(s));
        assert_eq!(format_remaining(Duration::from_millis(100)), "1s");
        assert_eq!(format_remaining(Duration::from_millis(59_500)), "1m");
        assert_eq!(f(59), "59s");
        assert_eq!(f(60), "1m");
        assert_eq!(f(90), "1m30s");
        assert_eq!(f(3661), "1h1m1s");
        assert_eq!(f(3 * 86400 + 12 * 60), "3d12m");
        assert_eq!(f(2 * 604800 + 3 * 86400 + 4 * 3600 + 5 * 60 + 30), "2w3d4h5m30s");
    }
}
