use crate::ews::{Appointment, Attendee};

pub fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        yoe + era * 400 + i64::from(m <= 2),
        m,
        doy - (153 * mp + 2) / 5 + 1,
    )
}

/// Accepts `20260131T235900Z` and `2026-01-31T23:59:00Z`.
pub fn parse_utc(s: &str) -> Option<i64> {
    let d = s.strip_suffix('Z')?.replace(['-', ':'], "");
    let (date, time) = d.split_once('T')?;
    let time = time.split('.').next()?;
    if date.len() != 8 || time.len() != 6 || !d.is_ascii() {
        return None;
    }
    let n = |x: &str| {
        x.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| x.parse::<i64>().ok())
            .flatten()
    };
    let (y, m, dd) = (n(&date[..4])?, n(&date[4..6])?, n(&date[6..])?);
    let (h, mi, s) = (n(&time[..2])?, n(&time[2..4])?, n(&time[4..])?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&dd) || h > 24 || mi > 59 || s > 60 {
        return None;
    }
    Some(days(y, m, dd) * 86400 + h * 3600 + mi * 60 + s)
}

fn stamp(t: i64) -> String {
    let ((y, m, d), s) = (civil(t.div_euclid(86400)), t.rem_euclid(86400));
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

pub fn iso(t: i64) -> String {
    let x = stamp(t);
    format!(
        "{}-{}-{}T{}:{}:{}Z",
        &x[..4],
        &x[4..6],
        &x[6..8],
        &x[9..11],
        &x[11..13],
        &x[13..15]
    )
}

fn offset(t: i64) -> i64 {
    let t: libc::time_t = t;
    // SAFETY: tm is plain old data for which all zeroes is valid, and both pointers outlive the call.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return 0;
        }
        tm.tm_gmtoff
    }
}

/// Exchange gives all-day events as midnight in the organizer's zone; the nearest local midnight is that day.
fn date(t: i64, offset: i64) -> i64 {
    (t + offset + 43200).div_euclid(86400)
}

fn date_text(day: i64) -> String {
    let (y, m, d) = civil(day);
    format!("{y:04}{m:02}{d:02}")
}

fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    for c in s.trim_end().chars() {
        match c {
            '\\' | ';' | ',' => o.extend(['\\', c]),
            '\n' => o.push_str("\\n"),
            c if c.is_control() && c != '\t' => {}
            c => o.push(c),
        }
    }
    o
}

fn param(s: &str) -> String {
    s.chars().filter(|c| *c != '"' && !c.is_control()).collect()
}

struct Out(String);

impl Out {
    fn line(&mut self, l: &str) {
        let mut n = 0;
        for c in l.chars() {
            if n + c.len_utf8() > 75 {
                self.0.push_str("\r\n ");
                n = 1;
            }
            n += c.len_utf8();
            self.0.push(c);
        }
        self.0.push_str("\r\n");
    }
    fn text(&mut self, k: &str, v: &str) {
        if !v.trim().is_empty() {
            self.line(&format!("{k}:{}", escape(v)));
        }
    }
    fn person(&mut self, k: &str, p: &Attendee, extra: &str) {
        let ok = |c: char| c.is_ascii_alphanumeric() || "@.!#$%&'*+-/=?^_`{|}~".contains(c);
        if p.email.contains('@') && p.email.chars().all(ok) {
            let cn = param(&p.name);
            let cn = if cn.is_empty() {
                cn
            } else {
                format!(";CN=\"{cn}\"")
            };
            self.line(&format!("{k}{cn}{extra}:mailto:{}", p.email));
        }
    }
}

pub fn event(a: &Appointment) -> String {
    event_at(a, offset)
}

fn event_at(a: &Appointment, offset: impl Fn(i64) -> i64) -> String {
    let mut o = Out(String::new());
    o.line("BEGIN:VCALENDAR");
    o.line("VERSION:2.0");
    o.line("PRODID:-//ewsbridge//EN");
    o.line("BEGIN:VEVENT");
    let uid = if a.uid.is_empty() { &a.id } else { &a.uid };
    // Occurrences are separate resources, and a UID may appear in only one resource per calendar.
    let uid = match a.recurring {
        true => format!("{uid}-{}", stamp(a.original)),
        false => uid.clone(),
    };
    o.text("UID", &uid);
    o.line(&format!("DTSTAMP:{}", stamp(a.modified)));
    if a.all_day {
        let s = date(a.start, offset(a.start));
        let e = date(a.end, offset(a.end)).max(s + 1);
        o.line(&format!("DTSTART;VALUE=DATE:{}", date_text(s)));
        o.line(&format!("DTEND;VALUE=DATE:{}", date_text(e)));
    } else {
        o.line(&format!("DTSTART:{}", stamp(a.start)));
        o.line(&format!("DTEND:{}", stamp(a.end.max(a.start))));
    }
    o.text("SUMMARY", &a.subject);
    o.text("LOCATION", &a.location);
    o.text("DESCRIPTION", &a.body);
    o.line(match (a.cancelled, a.response.as_str()) {
        (true, _) => "STATUS:CANCELLED",
        (_, "Tentative") => "STATUS:TENTATIVE",
        _ => "STATUS:CONFIRMED",
    });
    o.line(match a.show_as.as_str() {
        "Free" | "WorkingElsewhere" => "TRANSP:TRANSPARENT",
        _ => "TRANSP:OPAQUE",
    });
    o.line(match a.sensitivity.as_str() {
        "Private" | "Personal" => "CLASS:PRIVATE",
        "Confidential" => "CLASS:CONFIDENTIAL",
        _ => "CLASS:PUBLIC",
    });
    if !a.attendees.is_empty() {
        o.person("ORGANIZER", &a.organizer, "");
    }
    for p in &a.attendees {
        let stat = match p.response.as_str() {
            "Accept" | "Organizer" => "ACCEPTED",
            "Decline" => "DECLINED",
            "Tentative" => "TENTATIVE",
            _ => "NEEDS-ACTION",
        };
        let role = if p.required { "REQ" } else { "OPT" };
        o.person(
            "ATTENDEE",
            p,
            &format!(";ROLE={role}-PARTICIPANT;PARTSTAT={stat}"),
        );
    }
    if let Some(m) = a.reminder {
        o.line("BEGIN:VALARM");
        o.line("ACTION:DISPLAY");
        o.line("DESCRIPTION:Reminder");
        o.line(&format!("TRIGGER:-PT{m}M"));
        o.line("END:VALARM");
    }
    o.line("END:VEVENT");
    o.line("END:VCALENDAR");
    o.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> i64 {
        parse_utc(s).unwrap()
    }

    #[test]
    fn times() {
        assert_eq!(at("19700101T000000Z"), 0);
        assert_eq!(at("2026-02-28T23:59:59Z"), at("20260301T000000Z") - 1);
        assert_eq!(at("2026-02-28T23:59:59.123Z"), at("20260228T235959Z"));
        for s in ["20240229T123456Z", "19991231T235959Z", "20000301T000000Z"] {
            assert_eq!(stamp(at(s)), s);
        }
        assert_eq!(iso(at("20260102T030405Z")), "2026-01-02T03:04:05Z");
        for bad in [
            "",
            "Z",
            "20260101",
            "20261301T000000Z",
            "2026010\u{e9}T00000Z",
            "+2260101T000000Z",
            "20260101T000000",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }

    fn appointment() -> Appointment {
        Appointment {
            id: "i".into(),
            uid: "u".into(),
            start: at("20260315T210000Z"),
            end: at("20260316T210000Z"),
            modified: at("20260101T000000Z"),
            ..Default::default()
        }
    }

    #[test]
    fn all_day_uses_the_local_date() {
        let mut a = appointment();
        a.all_day = true;
        let x = event_at(&a, |_| 3 * 3600);
        assert!(x.contains("DTSTART;VALUE=DATE:20260316\r\nDTEND;VALUE=DATE:20260317\r\n"));
        (a.start, a.end) = (at("20260316T000000Z"), at("20260317T000000Z"));
        for h in [-8, 0, 3, 11] {
            let x = event_at(&a, |_| h * 3600);
            assert!(
                x.contains("DATE:20260316\r\nDTEND;VALUE=DATE:20260317"),
                "{h} {x}"
            );
        }
    }

    #[test]
    fn text_cannot_inject_properties() {
        let mut a = appointment();
        a.subject = "a;b,c\\d\r\nATTENDEE:mailto:x@y\rz\u{1}\u{85}".into();
        a.organizer = Attendee {
            name: "N\"\r\nX:1".into(),
            email: "o@example.com\r\nX:1".into(),
            ..Default::default()
        };
        a.attendees = vec![
            a.organizer.clone(),
            Attendee {
                name: "Ü\";X=1:\r\nY:2".into(),
                email: "p@example.com".into(),
                ..Default::default()
            },
        ];
        let x = event(&a);
        assert!(
            x.contains("SUMMARY:a\\;b\\,c\\\\d\\nATTENDEE:mailto:x@y\\nz\r\n"),
            "{x}"
        );
        let flat = x.replace("\r\n ", "");
        assert!(flat.contains("ATTENDEE;CN=\"Ü;X=1:Y:2\";ROLE="), "{flat}");
        assert!(!flat.lines().any(|l| l.starts_with("X:")
            || l.starts_with("Y:")
            || l.starts_with("ATTENDEE:")
            || l.starts_with("ORGANIZER")));
    }

    #[test]
    fn lines_are_folded_between_characters() {
        let mut a = appointment();
        a.subject = "şğ€😀".repeat(60);
        let x = event(&a);
        assert!(x.split("\r\n").all(|l| l.len() <= 75));
        assert!(
            x.replace("\r\n ", "")
                .contains(&format!("SUMMARY:{}\r\n", a.subject))
        );
    }

    #[test]
    fn occurrences_have_their_own_uid() {
        let mut a = appointment();
        a.recurring = true;
        a.original = at("20260314T090000Z");
        assert!(event(&a).contains("UID:u-20260314T090000Z\r\n"));
        a.recurring = false;
        assert!(event(&a).contains("UID:u\r\n"));
    }
}
