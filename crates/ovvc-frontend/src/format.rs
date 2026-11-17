//! Small text formatters that must read the same in every frontend.

pub use ovvc_core::human_size;

/// The bundled monospace faces have no emoji glyphs, so the common reactions
/// fall back to their IRC shortcode. Exotic emoji still render as tofu, which
/// is no worse than any other terminal.
pub fn reaction_label(emoji: &str) -> String {
    match emoji {
        "\u{1f44d}" => "+1".to_string(),
        "\u{1f44e}" => "-1".to_string(),
        "\u{1f602}" => ":joy:".to_string(),
        "\u{1f389}" => ":tada:".to_string(),
        "\u{2764}\u{fe0f}" | "\u{2764}" => "<3".to_string(),
        other => other.to_string(),
    }
}

/// The date part of the transcript's day rules. UTC on purpose: every peer
/// sees the same rule for the same signed timestamp.
pub fn format_date(timestamp: u64) -> String {
    let Ok(seconds) = i64::try_from(timestamp) else {
        return "---- -- --".to_string();
    };
    match time::OffsetDateTime::from_unix_timestamp(seconds) {
        Ok(time) => format!(
            "{:04}-{:02}-{:02}",
            time.year(),
            u8::from(time.month()),
            time.day()
        ),
        Err(_) => "---- -- --".to_string(),
    }
}

/// Truncate `text` to `max` characters, keeping the ellipsis inside the
/// budget. Text that already fits is returned unchanged.
pub fn elide(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    if max <= 3 {
        return text.chars().take(max).collect();
    }
    let mut out: String = text.chars().take(max - 3).collect();
    out.push_str("...");
    out
}

/// Render a minutes-past-midnight value as `HH:MM`.
pub fn format_minute(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// Parse `HH:MM` into minutes past midnight, rejecting nonsense.
pub fn parse_minute(text: &str) -> Option<u16> {
    let (hours, minutes) = text.trim().split_once(':')?;
    let hours: u16 = hours.trim().parse().ok()?;
    let minutes: u16 = minutes.trim().parse().ok()?;
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_reactions_become_shortcodes() {
        assert_eq!(reaction_label("\u{1f44d}"), "+1");
        assert_eq!(reaction_label("\u{1f44e}"), "-1");
        assert_eq!(reaction_label("\u{1f602}"), ":joy:");
        assert_eq!(reaction_label("\u{1f389}"), ":tada:");
        assert_eq!(reaction_label("\u{2764}\u{fe0f}"), "<3");
        assert_eq!(reaction_label("\u{2764}"), "<3");
        assert_eq!(reaction_label("\u{1f984}"), "\u{1f984}");
    }

    #[test]
    fn dates_are_utc_and_stable() {
        // 2024-03-05T12:00:00Z
        assert_eq!(format_date(1_709_640_000), "2024-03-05");
        assert_eq!(format_date(i64::MAX as u64), "---- -- --");
    }

    #[test]
    fn elide_keeps_the_ellipsis_inside_the_budget() {
        assert_eq!(elide("hello", 10), "hello");
        assert_eq!(elide("hello world", 8), "hello...");
        assert_eq!(elide("hello", 3), "hel");
        assert_eq!(elide("hello", 0), "");
    }

    #[test]
    fn minutes_format_and_parse() {
        assert_eq!(format_minute(0), "00:00");
        assert_eq!(format_minute(23 * 60 + 59), "23:59");
        assert_eq!(parse_minute("23:59"), Some(23 * 60 + 59));
        assert_eq!(parse_minute(" 7:05 "), Some(7 * 60 + 5));
        assert_eq!(parse_minute("24:00"), None);
        assert_eq!(parse_minute("12:60"), None);
        assert_eq!(parse_minute("noon"), None);
    }
}
