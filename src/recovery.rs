use crate::ews::{PROVEN, is_early};
use crate::{App, log};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_secs(1);

fn delays() -> Vec<Duration> {
    // Tests only.
    let test = std::env::var("EWSBRIDGE_TEST_LOGIN_RETRY").ok();
    let secs: Vec<u64> = match test {
        Some(v) => v.split(',').filter_map(|x| x.parse().ok()).take(2).collect(),
        None => vec![15 * 60, 60 * 60],
    };
    secs.into_iter().map(Duration::from_secs).collect()
}

fn notify(urgency: &str, body: &str) {
    let mut c = if cfg!(target_os = "macos") {
        let mut c = Command::new("osascript");
        c.args(["-e", "on run a"])
            .args([
                "-e",
                "display notification (item 1 of a) with title \"ewsbridge\"",
            ])
            .args(["-e", "end run", body]);
        c
    } else {
        let mut c = Command::new("notify-send");
        c.args(["--app-name=ewsbridge", "--urgency", urgency, "ewsbridge", body]);
        c
    };
    let r = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut c) = r {
        std::thread::spawn(move || c.wait());
    }
}

fn stopped() {
    log::warn("login", format_args!("stopped until the user intervenes"));
    notify(
        "critical",
        "Exchange rejects the login, so mail and calendar are stopped. Run `ewsbridge doctor`.",
    );
}

/// Only a password that has worked since startup is tried again, and never by client requests: one
/// login request after each delay, then the block stays until the user removes it.
pub fn serve(app: Arc<App>) {
    let file = app.data.join("login-blocked");
    loop {
        while !file.exists() {
            std::thread::sleep(TICK);
        }
        let mut left = if PROVEN.swap(false, Ordering::SeqCst) {
            delays()
        } else {
            vec![]
        };
        if left.is_empty() {
            stopped();
        } else {
            let m = left[0].as_secs() / 60;
            log::warn("login", format_args!("rejected, next attempt in {m} minutes"));
            notify(
                "normal",
                &format!("Exchange rejected the login. Mail is paused; next attempt in {m} minutes."),
            );
        }
        let mut since = Instant::now();
        while file.exists() {
            std::thread::sleep(TICK);
            if left.first().is_none_or(|d| since.elapsed() < *d) || !file.exists() {
                continue;
            }
            let delay = left.remove(0);
            match app.ews().and_then(|mut e| e.try_login()) {
                Ok(()) => {
                    if let Err(e) = std::fs::remove_file(&file)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        log::warn("login", format_args!("cannot remove login-blocked: {e}"));
                    }
                }
                Err(e) if is_early(&e) => {
                    log::warn("login", format_args!("attempt did not reach the login: {e:#}"));
                    left.insert(0, delay);
                }
                Err(e) => {
                    log::warn("login", format_args!("attempt failed: {e:#}"));
                    match left.first() {
                        Some(d) => log::warn(
                            "login",
                            format_args!("last attempt in {} minutes", d.as_secs() / 60),
                        ),
                        None => stopped(),
                    }
                }
            }
            since = Instant::now();
        }
        log::info("login", format_args!("unblocked"));
        notify(
            "normal",
            "Login is no longer blocked. Mail and calendar continue.",
        );
    }
}
