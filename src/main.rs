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
const USAGE: &str = "usage: vsleep [--format TEXT] DURATION";
const TRY_HELP: &str = "Try 'vsleep --help' for more information.";
const HELP: &str = concat!(
    "vsleep ",
    env!("CARGO_PKG_VERSION"),
    "
Sleep for DURATION while showing a countdown on the terminal.

usage: vsleep [--format TEXT] DURATION

DURATION is a number of seconds, optionally followed by a unit:
s (seconds), m (minutes), h (hours) or d (days). Decimals are allowed,
e.g. 10, 2.5, 90s, 5m, 1.5h, 1d.

Options:
  --format TEXT  countdown text; {} is replaced by the time left,
                 e.g. --format 'Sleeping for {}...'
  --help         show this help and exit
  --version      show the version and exit"
);

/// Placeholder in `--format` that is replaced by the time left.
const PLACEHOLDER: &str = "{}";

const CLEAR_LINE: &str = "\r\x1b[2K";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";

/// Signals that terminate the countdown (after cleaning up the terminal).
const TERMINATING: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

struct Display {
    enabled: bool,
    deadline: Instant,
    format: String,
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
        let line = self
            .format
            .replace(PLACEHOLDER, &format_remaining(remaining));
        let text = format!("{CLEAR_LINE}{HIDE_CURSOR}{line}");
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

#[derive(Debug, PartialEq)]
struct Args {
    duration: Duration,
    format: String,
}

#[derive(Debug, PartialEq)]
enum Command {
    Sleep(Args),
    Help,
    Version,
}

#[derive(Debug, PartialEq)]
enum ArgsError {
    /// No arguments at all: show the version along with the usage.
    Empty,
    /// Wrong number of arguments: show the usage.
    Usage,
    /// Any other problem, with a message.
    Invalid(String),
}

/// Parses the arguments after the program name. `--format` may come before or
/// after the duration, as `--format TEXT` or `--format=TEXT`. `--help` and
/// `--version` win wherever they appear, as in GNU tools.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Command, ArgsError> {
    let mut args = args.into_iter().peekable();
    if args.peek().is_none() {
        return Err(ArgsError::Empty);
    }
    let mut format = None;
    let mut durations = Vec::new();
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--format=") {
            format = Some(value.to_owned());
        } else if arg == "--format" {
            let value = args
                .next()
                .ok_or(ArgsError::Invalid("--format needs a value".into()))?;
            format = Some(value);
        } else if arg == "--help" {
            return Ok(Command::Help);
        } else if arg == "--version" {
            return Ok(Command::Version);
        } else if arg.starts_with("--") {
            return Err(ArgsError::Invalid(format!("unknown option: {arg}")));
        } else {
            durations.push(arg);
        }
    }
    let [duration] = durations.as_slice() else {
        return Err(ArgsError::Usage);
    };
    let duration = parse_duration(duration)
        .ok_or_else(|| ArgsError::Invalid(format!("invalid duration: {duration}")))?;
    Ok(Command::Sleep(Args {
        duration,
        format: format.unwrap_or_else(|| PLACEHOLDER.to_owned()),
    }))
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

    thread::spawn(move || {
        loop {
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
        }
    });
}

/// Reports a command-line error on stderr and returns the exit code for it.
fn args_error(err: ArgsError) -> ExitCode {
    match err {
        ArgsError::Empty => eprintln!("vsleep {VERSION}\n{USAGE}\n{TRY_HELP}"),
        ArgsError::Usage => eprintln!("{USAGE}\n{TRY_HELP}"),
        ArgsError::Invalid(msg) => eprintln!("vsleep: {msg}\n{TRY_HELP}"),
    }
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Command::Sleep(args)) => args,
        Ok(Command::Help) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("vsleep {VERSION}");
            return ExitCode::SUCCESS;
        }
        Err(err) => return args_error(err),
    };
    let Some(deadline) = Instant::now().checked_add(args.duration) else {
        return args_error(ArgsError::Invalid("duration too large".into()));
    };

    let display = Arc::new(Mutex::new(Display {
        enabled: io::stderr().is_terminal(),
        deadline,
        format: args.format,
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

    fn parse(args: &[&str]) -> Result<Command, ArgsError> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    fn ok(secs: u64, format: &str) -> Result<Command, ArgsError> {
        Ok(Command::Sleep(Args {
            duration: Duration::from_secs(secs),
            format: format.into(),
        }))
    }

    #[test]
    fn parses_help_and_version() {
        assert_eq!(parse(&["--help"]), Ok(Command::Help));
        assert_eq!(parse(&["--version"]), Ok(Command::Version));
        // They win over anything else on the command line, even invalid input.
        assert_eq!(parse(&["5", "--help"]), Ok(Command::Help));
        assert_eq!(parse(&["abc", "--version"]), Ok(Command::Version));
        // ...except as the value of --format.
        assert_eq!(parse(&["--format", "--help", "5"]), ok(5, "--help"));
    }

    #[test]
    fn parses_args() {
        assert_eq!(parse(&["5"]), ok(5, "{}"));
        assert_eq!(
            parse(&["--format", "Sleeping for {}...", "5"]),
            ok(5, "Sleeping for {}...")
        );
        assert_eq!(parse(&["5", "--format", "{} left"]), ok(5, "{} left"));
        assert_eq!(parse(&["--format=wait {}", "1m"]), ok(60, "wait {}"));
        assert_eq!(parse(&["--format=", "5"]), ok(5, ""));
        assert_eq!(parse(&[]), Err(ArgsError::Empty));
        assert_eq!(parse(&["--format", "x"]), Err(ArgsError::Usage));
        assert_eq!(parse(&["1", "2"]), Err(ArgsError::Usage));
        assert_eq!(
            parse(&["5", "--format"]),
            Err(ArgsError::Invalid("--format needs a value".into()))
        );
        assert_eq!(
            parse(&["--fmt", "5"]),
            Err(ArgsError::Invalid("unknown option: --fmt".into()))
        );
        assert_eq!(
            parse(&["abc"]),
            Err(ArgsError::Invalid("invalid duration: abc".into()))
        );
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
        assert_eq!(
            f(2 * 604800 + 3 * 86400 + 4 * 3600 + 5 * 60 + 30),
            "2w3d4h5m30s"
        );
    }
}
