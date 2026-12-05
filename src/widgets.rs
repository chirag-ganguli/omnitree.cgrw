//! Small formatting and text-fitting helpers for the UI.
//!
//! The elide functions take a `measure` closure (text -> width in points) so they work
//! with any font and are unit-testable without a GPU context.

const ELLIPSIS: char = '…';

/// `1482910` -> `1,482,910`
pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Percent with one decimal; tiny non-zero shares show as `<0.1%` instead of `0.0%`.
pub fn format_pct(pct: f64) -> String {
    if pct <= 0.0 {
        "0%".into()
    } else if pct < 0.1 {
        "<0.1%".into()
    } else if pct >= 99.95 {
        "100%".into()
    } else {
        format!("{:.1}%", pct)
    }
}

pub fn format_duration_ms(ms: u128) -> String {
    if ms < 1_000 {
        format!("{} ms", ms)
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// Cuts the end of `text` and appends `…` so it fits `max_w`.
pub fn elide_end(text: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> String {
    if max_w <= 0.0 {
        return String::new();
    }
    if measure(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    // Largest prefix length that still fits together with the ellipsis.
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().chain(std::iter::once(&ELLIPSIS)).collect();
        if measure(&candidate) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return if measure("…") <= max_w { ELLIPSIS.to_string() } else { String::new() };
    }
    chars[..lo].iter().chain(std::iter::once(&ELLIPSIS)).collect()
}

/// Keeps the start and the end of `text` (`C:\Windows\…\Backup\file.mui`), which is the
/// useful part of long paths.
pub fn elide_middle(text: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> String {
    if max_w <= 0.0 {
        return String::new();
    }
    if measure(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let build = |keep: usize| -> String {
        // Favour the tail slightly: it holds the most specific folder names.
        let head = keep * 2 / 5;
        let tail = keep - head;
        chars[..head]
            .iter()
            .chain(std::iter::once(&ELLIPSIS))
            .chain(chars[chars.len() - tail..].iter())
            .collect()
    };
    let (mut lo, mut hi) = (0usize, chars.len().saturating_sub(1));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure(&build(mid)) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return if measure("…") <= max_w { ELLIPSIS.to_string() } else { String::new() };
    }
    build(lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monospace stand-in: every char is 10 points wide.
    fn mono(s: &str) -> f32 {
        s.chars().count() as f32 * 10.0
    }

    #[test]
    fn counts_get_thousands_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_482_910), "1,482,910");
        assert_eq!(format_count(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn percentages() {
        assert_eq!(format_pct(0.0), "0%");
        assert_eq!(format_pct(0.04), "<0.1%");
        assert_eq!(format_pct(38.44), "38.4%");
        assert_eq!(format_pct(99.99), "100%");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration_ms(840), "840 ms");
        assert_eq!(format_duration_ms(12_345), "12.3 s");
        assert_eq!(format_duration_ms(125_000), "2m 05s");
    }

    #[test]
    fn elide_end_fits_and_marks_the_cut() {
        assert_eq!(elide_end("short", 100.0, mono), "short");
        let e = elide_end("winresume.efi.mui", 80.0, mono);
        assert!(mono(&e) <= 80.0 && e.ends_with('…') && e.starts_with("winres"), "{e}");
        assert_eq!(elide_end("abc", 10.0, mono), "…");
        assert_eq!(elide_end("abc", 5.0, mono), "");
        assert_eq!(elide_end("abc", 0.0, mono), "");
    }

    #[test]
    fn elide_middle_keeps_both_ends() {
        let p = r"C:\Windows\WinSxS\amd64_microsoft-windows-b..os-loader.resources_31bf3856ad364e35\Backup";
        let e = elide_middle(p, 300.0, mono);
        assert!(mono(&e) <= 300.0, "{e}");
        assert!(e.starts_with(r"C:\Win") && e.ends_with("Backup") && e.contains('…'), "{e}");
        assert_eq!(elide_middle("fits", 100.0, mono), "fits");
    }

    #[test]
    fn elide_handles_multibyte_text() {
        let s = "フォルダ名がとても長いファイル.txt";
        let e = elide_middle(s, 90.0, mono);
        assert!(mono(&e) <= 90.0 && e.contains('…'), "{e}");
        let e = elide_end(s, 50.0, mono);
        assert!(mono(&e) <= 50.0, "{e}");
    }
}
