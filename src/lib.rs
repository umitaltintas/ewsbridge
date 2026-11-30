mod cache;
mod config;
mod dav;
mod doctor;
mod ews;
mod ics;
mod imap;
mod log;
mod mime;
mod proto;
mod recovery;
mod search;
mod smtp;
mod store;
use anyhow::{Context, Result, bail};
use std::{
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzz {
    use crate::{dav, ews, ics, mime, proto, search::Key};

    pub fn imap(s: &str) {
        proto::tokens(s);
        proto::set(s, 100);
        proto::from_utf7(s);
        let _ = Key::parse(s);
    }
    pub fn mime(b: &[u8]) {
        let p = mime::Part::parse(b);
        p.structure(b, false);
        p.structure(b, true);
        for s in ["1", "1.1", "2.HEADER", "1.2.TEXT", "1.MIME", "TEXT", "HEADER"] {
            p.section(b, s);
        }
        mime::meta(b);
    }
    pub fn outgoing(b: &[u8]) {
        let rcpt = ["a@example.com".to_string()];
        if let Ok(o) = mime::outgoing(b, &rcpt) {
            let again = mime::outgoing(&o.mime, &rcpt);
            assert!(again.is_ok(), "output is not acceptable input");
        }
    }
    pub fn calendar(s: &str) {
        ics::parse_utc(s).map(ics::iso);
        dav::fuzz(s);
        let a = ews::Appointment {
            uid: s.into(),
            subject: s.into(),
            location: s.into(),
            ..Default::default()
        };
        let x = ics::event(&a).replace("\r\n ", "");
        assert_eq!(x.matches("\r\n").count(), 12 + extra(&a));
        assert_eq!(x.matches("\nBEGIN:").count(), 1);
    }
    fn extra(a: &ews::Appointment) -> usize {
        let filled = |s: &str| usize::from(!s.trim().is_empty());
        filled(&a.uid) + filled(&a.subject) + filled(&a.location)
    }
}

const USAGE: &str = "\
Usage: ewsbridge <command>

Commands:
  set-password    Store the Exchange password in the keyring (prompts)
  init            Create the local IMAP password in the keyring
  show-token      Print the local IMAP password
  doctor          Check the setup; makes at most one login attempt
  sync            Sync all folders once and print counts
  serve           Run the IMAP server (default)

Settings come from ~/.config/ewsbridge/config.toml or EWSBRIDGE_CONFIG. Environment
variables named after each setting, such as EWSBRIDGE_URL, take precedence:
  url        EWS endpoint, https only (required)
  user       Exchange login, e.g. DOMAIN\\user (required)
  listen     Loopback IMAP address [127.0.0.1:2143]
  smtp       Loopback address for sending mail [off]
  caldav     Loopback address for the read-only calendar [off]
  write      Writable folders, * for all [none]
  data       Data directory [~/.local/share/ewsbridge]
  move_from  Folders messages may only be moved out of [none]
  merge_copies  Send per-recipient tracking copies from Mailspring as one message [false]
  cache_mb   Body cache limit [200]
";

pub struct App {
    url: String,
    user: String,
    password: String,
    pub token: String,
    pub data: PathBuf,
    pub write: Vec<String>,
    pub cache_limit: u64,
    pub smtp: Option<String>,
    pub caldav: Option<String>,
    pub merge_copies: bool,
    pub move_from: Vec<String>,
}

impl App {
    pub fn ews(&self) -> Result<ews::Ews> {
        ews::Ews::new(ews::Config {
            url: self.url.clone(),
            user: self.user.clone(),
            password: self.password.clone(),
            lock_file: self.data.join("login-blocked"),
        })
    }
    pub fn token_ok(&self, x: &str) -> bool {
        let t = self.token.as_bytes();
        x.len() == t.len() && x.bytes().zip(t).fold(0, |a, (x, y)| a | (x ^ y)) == 0
    }
    pub fn store(&self) -> Result<store::Store> {
        store::Store::open(&self.data.join("ewsbridge.db"))
    }
}

fn secret_tool(args: &[&str]) -> Command {
    let mut c = Command::new("secret-tool");
    c.args(args);
    c
}

fn lookup(account: &str) -> Result<Option<String>> {
    let o = secret_tool(&["lookup", "service", "ewsbridge", "account", account])
        .output()
        .context("cannot run secret-tool (libsecret)")?;
    Ok(Some(String::from_utf8(o.stdout)?).filter(|s| !s.is_empty()))
}

fn set_password() -> Result<()> {
    let label = "--label=ewsbridge: Exchange password";
    let s = secret_tool(&["store", label, "service", "ewsbridge", "account", "exchange"]).status()?;
    if !s.success() {
        bail!("secret-tool failed");
    }
    Ok(())
}

pub fn random_hex() -> Result<String> {
    let mut b = [0u8; 24];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn init() -> Result<()> {
    if lookup("imap")?.is_some() {
        println!("A local IMAP password already exists; see `ewsbridge show-token`.");
        return Ok(());
    }
    let token = random_hex()?;
    let label = "--label=ewsbridge: local IMAP password";
    let mut c = secret_tool(&["store", label, "service", "ewsbridge", "account", "imap"])
        .stdin(Stdio::piped())
        .spawn()?;
    c.stdin.take().context("stdin")?.write_all(token.as_bytes())?;
    if !c.wait()?.success() {
        bail!("secret-tool failed");
    }
    println!("Created. Show it with `ewsbridge show-token`.");
    Ok(())
}

fn load() -> Result<(Arc<App>, String)> {
    let c = config::load()?;
    std::fs::create_dir_all(c.data.join("cache"))?;
    std::fs::set_permissions(&c.data, std::fs::Permissions::from_mode(0o700))?;
    let app = App {
        url: c.url,
        user: c.user,
        password: lookup("exchange")?.context("no password in the keyring; run `ewsbridge set-password`")?,
        token: lookup("imap")?.context("no local password in the keyring; run `ewsbridge init`")?,
        write: c.write,
        cache_limit: u64::from(c.cache_mb) << 20,
        smtp: c.smtp,
        caldav: c.caldav,
        merge_copies: c.merge_copies,
        move_from: c.move_from,
        data: c.data,
    };
    cache::prune(&app.data.join("cache"), app.cache_limit)?;
    Ok((Arc::new(app), c.listen))
}

fn sync(app: &App) -> Result<()> {
    let (mut e, mut s, t) = (app.ews()?, app.store()?, Instant::now());
    let folders = e.folders()?;
    s.set_folders(&folders)?;
    for (path, _) in s.folders()? {
        let Some((n, id, _)) = s.find(&path)? else {
            continue;
        };
        s.sync(&mut e, n, &id, |_| Ok(()))?;
        let kb = ews::BYTES.load(Ordering::Relaxed) / 1024;
        println!(
            "{path}: {} messages, {:.0?}, {kb} KB",
            s.rows(n)?.len(),
            t.elapsed()
        );
    }
    Ok(())
}

fn exclusive(app: &App) -> Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(app.data.join("lock"))?;
    if f.try_lock().is_err() {
        bail!("another ewsbridge is using {}", app.data.display());
    }
    Ok(f)
}

pub fn run() -> Result<()> {
    // SAFETY: called before any thread exists; only tunes the allocator so that large
    // buffers go back to the OS and arenas do not pile up per thread.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    // SAFETY: umask cannot fail and has no memory effects.
    unsafe {
        libc::umask(0o077);
    }
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "serve".into());
    match cmd.as_str() {
        "-h" | "--help" | "help" => print!("{USAGE}"),
        "-V" | "--version" => println!("ewsbridge {}", env!("CARGO_PKG_VERSION")),
        "set-password" => set_password()?,
        "init" => init()?,
        "show-token" => println!("{}", lookup("imap")?.context("run `ewsbridge init` first")?),
        "doctor" => {
            if !doctor::run()? {
                std::process::exit(1)
            }
        }
        "sync" | "serve" => {
            let (app, addr) = load()?;
            let _lock = exclusive(&app)?;
            if cmd == "sync" {
                sync(&app)?;
            } else {
                if let Some(a) = app.smtp.clone() {
                    let (l, app) = (smtp::bind(&a)?, app.clone());
                    log::info("bridge", format_args!("SMTP {a} (sending enabled)"));
                    std::thread::spawn(move || smtp::serve(app, l));
                }
                if let Some(a) = app.caldav.clone() {
                    let (l, app) = (smtp::bind(&a)?, app.clone());
                    log::info("bridge", format_args!("CalDAV {a} (read-only)"));
                    std::thread::spawn(move || dav::serve(app, l));
                }
                let recovering = app.clone();
                std::thread::spawn(move || recovery::serve(recovering));
                imap::serve(app, &addr)?;
            }
        }
        x => bail!("unknown command: {x} (try --help)"),
    }
    Ok(())
}
