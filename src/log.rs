use std::fmt;

fn clean(s: &str) -> String {
    // Addresses and Message-IDs can appear in errors that quote the server.
    let words: Vec<&str> = s
        .split(' ')
        .map(|w| if w.contains('@') { "[redacted]" } else { w })
        .collect();
    words
        .join(" ")
        .chars()
        .take(400)
        .map(|c| if c.is_control() || c == '"' { '\'' } else { c })
        .collect()
}

fn write(priority: u8, level: &str, area: &str, m: fmt::Arguments) {
    let prefix = match std::env::var_os("JOURNAL_STREAM") {
        Some(_) => format!("<{priority}>"),
        None => String::new(),
    };
    eprintln!(
        "{prefix}level={level} area={area} msg=\"{}\"",
        clean(&m.to_string())
    );
}

pub fn info(area: &str, m: fmt::Arguments) {
    write(6, "info", area, m)
}

pub fn warn(area: &str, m: fmt::Arguments) {
    write(4, "warn", area, m)
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_line_without_addresses() {
        let s = super::clean("bad <x@example.com>\nlevel=\"info\" a@b \u{1b}[0m ok");
        assert_eq!(s, "bad [redacted] [redacted] '[0m ok");
        assert_eq!(super::clean(&"é".repeat(900)).chars().count(), 400);
    }
}
