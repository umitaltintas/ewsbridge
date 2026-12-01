use anyhow::{Context, Result, bail};
use std::io::Write;
use std::process::{Command, Stdio};

fn feed(mut c: Command, input: &str) -> Result<bool> {
    let mut c = c.stdin(Stdio::piped()).stdout(Stdio::null()).spawn()?;
    c.stdin.take().context("stdin")?.write_all(input.as_bytes())?;
    Ok(c.wait()?.success())
}

#[cfg(not(target_os = "macos"))]
mod sys {
    use super::*;

    pub const HELP: &str = "Install libsecret and unlock the keyring.";

    fn tool(args: &[&str]) -> Command {
        let mut c = Command::new("secret-tool");
        c.args(args);
        c
    }

    pub fn lookup(account: &str) -> Result<Option<String>> {
        let o = tool(&["lookup", "service", "ewsbridge", "account", account])
            .output()
            .context("cannot run secret-tool (libsecret)")?;
        Ok(Some(String::from_utf8(o.stdout)?).filter(|s| !s.is_empty()))
    }

    pub fn prompt(account: &str, label: &str) -> Result<()> {
        let label = format!("--label={label}");
        let mut c = tool(&["store", &label, "service", "ewsbridge", "account", account]);
        if !c.status()?.success() {
            bail!("secret-tool failed");
        }
        Ok(())
    }

    pub fn store(account: &str, label: &str, value: &str) -> Result<()> {
        let label = format!("--label={label}");
        let c = tool(&["store", &label, "service", "ewsbridge", "account", account]);
        if !feed(c, value)? {
            bail!("secret-tool failed");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    pub const HELP: &str = "Unlock the login keychain and run this in the graphical session.";
    const NOT_FOUND: i32 = 44;

    pub fn lookup(account: &str) -> Result<Option<String>> {
        let o = Command::new("security")
            .args(["find-generic-password", "-s", "ewsbridge", "-a", account, "-w"])
            .stderr(Stdio::null())
            .output()
            .context("cannot run security")?;
        match o.status.code() {
            Some(0) => {}
            Some(NOT_FOUND) => return Ok(None),
            c => bail!("cannot read the keychain (security exited with {c:?})"),
        }
        // `security -w` prints non-ASCII values as hex, so values are stored as base64.
        let v = STANDARD
            .decode(o.stdout.trim_ascii_end())
            .ok()
            .context("the keychain item was not written by ewsbridge")?;
        Ok(Some(String::from_utf8(v)?).filter(|s| !s.is_empty()))
    }

    pub fn store(account: &str, _label: &str, value: &str) -> Result<()> {
        let mut c = Command::new("security");
        c.arg("-i");
        let v = STANDARD.encode(value);
        feed(
            c,
            &format!("add-generic-password -U -s ewsbridge -a {account} -w {v}\n"),
        )?;
        // `security -i` reports success even if its command failed.
        if lookup(account)?.as_deref() != Some(value) {
            bail!("cannot write to the keychain");
        }
        Ok(())
    }

    fn echo(on: bool) -> bool {
        let mode = if on { "echo" } else { "-echo" };
        Command::new("stty").arg(mode).status().is_ok_and(|s| s.success())
    }

    pub fn prompt(account: &str, label: &str) -> Result<()> {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() || !echo(false) {
            bail!("set-password needs a terminal");
        }
        eprint!("Password: ");
        let mut s = String::new();
        let r = std::io::stdin().read_line(&mut s);
        echo(true);
        eprintln!();
        r?;
        let s = s.trim_end_matches(['\r', '\n']);
        if s.is_empty() {
            bail!("empty password");
        }
        store(account, label, s)
    }
}

pub use sys::*;
