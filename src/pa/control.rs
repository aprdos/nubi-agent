//! The person's replies that steer nudges (plan K-PA §7.6): `done 3`,
//! `snooze 3 2d`, `stop 3`, `stop all`, `resume`. Parsed by code before any
//! turn; anything else is an ordinary message.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Done(u64),
    /// Item number and for how long, in ms.
    Snooze(u64, u64),
    Stop(u64),
    StopAll,
    Resume,
}

/// Longest snooze accepted: a longer one is a typo more often than a plan.
const MAX_SNOOZE_MS: u64 = 90 * 24 * 3600 * 1000;

/// The whole message must be the command (case and a leading `#` on the
/// number don't matter); anything around it makes it an ordinary message.
pub fn parse(text: &str) -> Option<Control> {
    let lower = text.trim().trim_end_matches(['.', '!']).to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let num = |w: &str| -> Option<u64> {
        let w = w.strip_prefix('#').unwrap_or(w);
        if w.is_empty() || w.len() > 9 || !w.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        w.parse().ok().filter(|n| *n > 0)
    };
    match words.as_slice() {
        ["stop", "all"] => Some(Control::StopAll),
        ["resume"] => Some(Control::Resume),
        ["done", n] => num(n).map(Control::Done),
        ["stop", n] => num(n).map(Control::Stop),
        ["snooze", n, d] => Some(Control::Snooze(num(n)?, duration(d)?)),
        _ => None,
    }
}

/// `30m`, `3h`, `2d`, `1w`.
fn duration(s: &str) -> Option<u64> {
    let (n, unit) = s.split_at(s.len().checked_sub(1)?);
    if n.is_empty() || n.len() > 4 || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = n.parse().ok().filter(|n| *n > 0)?;
    let unit_ms = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => return None,
    };
    Some(n * unit_ms).filter(|ms| *ms <= MAX_SNOOZE_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_commands() {
        assert_eq!(parse("done 3"), Some(Control::Done(3)));
        assert_eq!(parse("  Done #12. "), Some(Control::Done(12)));
        assert_eq!(parse("stop 3"), Some(Control::Stop(3)));
        assert_eq!(parse("STOP ALL"), Some(Control::StopAll));
        assert_eq!(parse("resume"), Some(Control::Resume));
        assert_eq!(
            parse("snooze 3 2d"),
            Some(Control::Snooze(3, 2 * 86_400_000))
        );
        assert_eq!(
            parse("snooze #4 3h"),
            Some(Control::Snooze(4, 3 * 3_600_000))
        );
        assert_eq!(
            parse("snooze 4 1w"),
            Some(Control::Snooze(4, 7 * 86_400_000))
        );
    }

    #[test]
    fn anything_else_is_an_ordinary_message() {
        for text in [
            "",
            "done",
            "done with the report 3",
            "I'm done 3 times over",
            "done 0",
            "done -1",
            "done three",
            "stop",
            "stop everything",
            "snooze 3",
            "snooze 3 2",
            "snooze 3 2y",
            "snooze 3 0d",
            "snooze 3 200d",
            "resume 3",
            "done 99999999999",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }
}
