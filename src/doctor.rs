use crate::{config, ews, lookup};
use anyhow::Result;
use std::net::{TcpListener, ToSocketAddrs};

struct Report {
    failed: bool,
}

impl Report {
    fn ok(&self, what: &str) {
        println!("ok    {what}");
    }
    fn note(&self, what: &str) {
        println!("note  {what}");
    }
    fn fail(&mut self, what: &str, hint: &str) {
        self.failed = true;
        println!("FAIL  {what}\n      {hint}");
    }
}

pub fn run() -> Result<bool> {
    let mut r = Report { failed: false };
    let path = config::path(&|k| std::env::var(k).ok());
    match &path {
        Some(p) if p.exists() => r.ok(&format!("configuration file {}", p.display())),
        _ => r.note("no configuration file, using environment variables only"),
    }
    let c = match config::load() {
        Ok(c) => c,
        Err(e) => {
            r.fail(&format!("configuration: {e:#}"), "See docs/configuration.md.");
            return Ok(false);
        }
    };
    r.ok("configuration is valid");
    if curl::Version::get().feature_ntlm() {
        r.ok("NTLM support");
    } else {
        r.fail(
            "this build has no NTLM support",
            "Build from a checkout, see the README.",
        );
    }
    for (what, addr) in [
        ("IMAP", Some(&c.listen)),
        ("SMTP", c.smtp.as_ref()),
        ("CalDAV", c.caldav.as_ref()),
    ] {
        let Some(a) = addr else {
            r.note(&format!("{what} is off"));
            continue;
        };
        match a.to_socket_addrs().ok().and_then(|mut x| x.next()) {
            Some(s) if !s.ip().is_loopback() => r.fail(
                &format!("{what} address {a} is not loopback"),
                "Use 127.0.0.1 and a port.",
            ),
            Some(s) => match TcpListener::bind(s) {
                Ok(_) => r.ok(&format!("{what} address {a} is free")),
                Err(_) => r.note(&format!(
                    "{what} address {a} is in use (fine if ewsbridge is running)"
                )),
            },
            None => r.fail(
                &format!("{what} address {a} is invalid"),
                "Use 127.0.0.1 and a port.",
            ),
        }
    }
    match lookup("imap") {
        Ok(Some(_)) => r.ok("local password is in the keyring"),
        Ok(None) => r.fail("no local password in the keyring", "Run `ewsbridge init`."),
        Err(e) => r.fail(
            &format!("keyring: {e:#}"),
            "Install libsecret and unlock the keyring.",
        ),
    }
    let password = match lookup("exchange") {
        Ok(Some(p)) => {
            r.ok("Exchange password is in the keyring");
            Some(p)
        }
        Ok(None) => {
            r.fail(
                "no Exchange password in the keyring",
                "Run `ewsbridge set-password`.",
            );
            None
        }
        Err(_) => None,
    };
    let lock_file = c.data.join("login-blocked");
    let blocked = lock_file.exists();
    if blocked {
        r.fail(
            "login is blocked because Exchange rejected the password",
            &format!(
                "If the password changed, run `ewsbridge set-password`. Then delete {} and restart.",
                lock_file.display()
            ),
        );
    }
    let mut e = ews::Ews::new(ews::Config {
        url: c.url.clone(),
        user: c.user.clone(),
        password: password.clone().unwrap_or_default(),
        lock_file,
    })?;
    match e.probe() {
        Ok((401, true)) => r.ok("server is reachable over verified TLS and offers NTLM"),
        Ok((401, false)) => r.fail(
            "server does not offer NTLM",
            "ewsbridge cannot log in to this server.",
        ),
        Ok((code, _)) => r.fail(
            &format!("server answered HTTP {code} instead of asking for a login"),
            "Check the url. It usually ends in /EWS/Exchange.asmx.",
        ),
        Err(x) => {
            r.fail(
                &format!("cannot reach the server: {x:#}"),
                "Check the url, DNS, VPN, proxy and certificates.",
            );
            return Ok(false);
        }
    }
    if blocked || password.is_none() || r.failed {
        r.note("login was not attempted because of the problems above");
        return Ok(!r.failed);
    }
    match e.folders() {
        Ok(f) => {
            r.ok(&format!("login works, {} mail folders", f.len()));
            let paths = crate::store::paths(&f);
            for w in c.write.iter().filter(|w| *w != "*") {
                if paths.contains(w) {
                    r.ok(&format!("writable folder {w}"));
                } else {
                    r.fail(
                        &format!("writable folder {w} does not exist"),
                        "Names are case-sensitive. `ewsbridge sync` lists them.",
                    );
                }
            }
            if c.write.iter().any(|w| w == "*") {
                r.note("every folder is writable");
            } else if c.write.is_empty() {
                r.note("no folder is writable");
            }
        }
        Err(x) => r.fail(
            &format!("login failed: {x:#}"),
            "Check user and password. Do not retry often, accounts can lock.",
        ),
    }
    Ok(!r.failed)
}
