//! Formatting quantities and tables for people.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::BTreeMap;
use unicode_width::UnicodeWidthStr;

/// The units above bytes, each 1000 times the last.
const UNITS: &[&str] = &["kB", "MB", "GB", "TB", "PB", "EB"];

/// Formats `bytes` with two decimals in the first of [`UNITS`] that keeps
/// the number under 1000 (or else the last), e.g. "0.52 kB" or "130.50 GB".
fn kilobytes_or_more(bytes: f64) -> String {
    let mut value = bytes / 1000.0;
    let mut unit = 0;
    // What would round up to "1000.00" goes to the next unit.
    while value >= 999.995 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

/// Formats a byte count with SI units, e.g. "999 B" or "130.50 GB".
pub fn bytes(bytes: u64) -> String {
    if bytes < 1000 { format!("{bytes} B") } else { kilobytes_or_more(bytes as f64) }
}

/// Formats each of `bytes` in GiB (2^30 bytes, as RAM is counted), rounded
/// to one decimal (a half rounds up), and without the decimal where it's 0:
/// e.g. "61.4", "64", and "0" for less than 0.05 GiB.  Pads each with spaces
/// so that all are as wide as each other and their decimal points line up,
/// as in a column: e.g. "64  " over " 0.5".
pub fn gibibytes_column(bytes: &[u64]) -> Vec<String> {
    let tenths = |bytes: u64| (u128::from(bytes) * 10 + (1 << 29)) >> 30;
    let whole = |bytes: u64| (tenths(bytes) / 10).to_string();
    let decimal = |bytes: u64| if tenths(bytes) % 10 == 0 { String::new() } else { format!(".{}", tenths(bytes) % 10) };
    let whole_width   = bytes.iter().map(|&bytes| whole(bytes).len()).max().unwrap_or(0);
    let decimal_width = bytes.iter().map(|&bytes| decimal(bytes).len()).max().unwrap_or(0);
    bytes.iter().map(|&bytes| format!("{:>whole_width$}{:<decimal_width$}", whole(bytes), decimal(bytes))).collect()
}

/// Formats a rate in bytes per second, in kB/s or more so that every rate
/// has two decimals, e.g. "0.52 kB/s" or "1.39 GB/s".
pub fn rate(bytes_per_sec: f64) -> String {
    assert!(bytes_per_sec.is_finite() && bytes_per_sec >= 0.0, "not a rate: {bytes_per_sec}");
    format!("{}/s", kilobytes_or_more(bytes_per_sec))
}

/// Formats `total` seconds like "1d 2h 3m 4s", leaving out leading zero
/// units.
pub fn seconds(total: u64) -> String {
    let days    = total / 86400;
    let hours   = total / 3600 % 24;
    let minutes = total / 60 % 60;
    let seconds = total % 60;
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, _) => format!("{minutes}m {seconds}s"),
        (0, _, _) => format!("{hours}h {minutes}m {seconds}s"),
        _ => format!("{days}d {hours}h {minutes}m {seconds}s"),
    }
}

/// Formats counters by name, e.g. "csum_errors=3 read_errs=1".
pub fn counters(counters: &BTreeMap<String, u64>) -> String {
    let counts: Vec<_> = counters.iter().map(|(name, count)| format!("{name}={count}")).collect();
    counts.join(" ")
}

/// `text`, cut to at most `max_chars` characters with an ellipsis at the end
/// if it's longer.
pub fn truncate(text: &str, max_chars: usize) -> String {
    assert!(max_chars > 0, "no room for even an ellipsis");
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max_chars - 1).collect();
    cut.push('…');
    cut
}

/// Shows a version's change from `old` to `new` (versions like "6.18.64")
/// as "`old` → `new`".  Where both have the same number of dot-separated
/// parts and the first parts are the same, `new` is shortened to a dot and
/// its parts from the first that differs, as in "6.18.64 → .65" or
/// "6.1.0 → .18.0", which replace as many of `old`'s last parts.  Returns
/// `old` alone if `new` is the same.
pub fn version_change(old: &str, new: &str) -> String {
    if old == new {
        return old.to_string();
    }
    let old_parts: Vec<&str> = old.split('.').collect();
    let new_parts: Vec<&str> = new.split('.').collect();
    let same = old_parts.iter().zip(&new_parts).take_while(|(a, b)| a == b).count();
    if same == 0 || old_parts.len() != new_parts.len() {
        return format!("{old} → {new}");
    }
    format!("{old} → .{}", new_parts[same..].join("."))
}

/// How text looks on a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Dim,
    Red,
    Green,
    Yellow,
}

impl Style {
    /// A table cell showing `text` in this style, flush left.
    pub fn cell(self, text: impl Into<String>) -> Cell {
        Cell { spans: vec![(self, text.into())], align: Align::Left }
    }

    /// `text` in this style, with ANSI escape sequences.
    pub fn paint(self, text: &str) -> String {
        let code = match self {
            Style::Plain  => return text.to_string(),
            Style::Bold   => "1",
            Style::Dim    => "2",
            Style::Red    => "31",
            Style::Green  => "32",
            Style::Yellow => "33",
        };
        format!("\x1b[{code}m{text}\x1b[0m")
    }
}

/// Where a cell's text goes in its column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
    /// Any odd space left over goes on the right.
    Center,
}

/// Text in a table, and how it looks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    /// The text, in pieces that each have a style.
    pub spans: Vec<(Style, String)>,
    pub align: Align,
}

impl Cell {
    /// This cell, aligned as `align` says.
    pub fn aligned(self, align: Align) -> Cell {
        Cell { align, ..self }
    }

    /// This cell with `text` in `style` added at the end.
    pub fn then(mut self, style: Style, text: impl Into<String>) -> Cell {
        self.spans.push((style, text.into()));
        self
    }

    /// How many columns of a terminal the text takes: two for each wide
    /// character, like 界, and none for a combining one.
    fn width(&self) -> usize {
        self.spans.iter().map(|(_, text)| text.width()).sum()
    }
}

/// A cell showing `time` in `zone` to the minute, without the year, like
/// "12-31T23:59", the "T" dim to set apart the date and the time of day.
pub fn minute(time: Timestamp, zone: &TimeZone) -> Cell {
    let zoned = time.to_zoned(zone.clone());
    let date        = zoned.strftime("%m-%d").to_string();
    let time_of_day = zoned.strftime("%H:%M").to_string();
    Style::Plain.cell(date).then(Style::Dim, "T").then(Style::Plain, time_of_day)
}

/// Lays out `rows` of cells in columns, two spaces apart, each cell aligned
/// its own way, and in the cells' styles if `color`.  All rows must have
/// the same number of cells.  Returns a string per row, in the order of
/// `rows`, without trailing spaces or a newline at the end (a cell's own
/// line breaks are kept, though they put the row's later cells out of
/// line).
pub fn table(rows: &[Vec<Cell>], color: bool) -> Vec<String> {
    let columns = rows.first().map_or(0, Vec::len);
    assert!(rows.iter().all(|row| row.len() == columns), "rows have different numbers of cells");
    let widths: Vec<usize> = (0..columns).map(|i| rows.iter().map(|row| row[i].width()).max().unwrap_or(0)).collect();
    let mut lines = Vec::new();
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, &width)| {
                // Padding counts columns, like the widths, and goes outside
                // any escape sequences (none around empty text) so that
                // trim_end can remove it from the end of a row.
                let paint = |(style, text): &(Style, String)| if color && !text.is_empty() { style.paint(text) } else { text.clone() };
                let shown: String = cell.spans.iter().map(paint).collect();
                let padding = width - cell.width();
                let before = match cell.align {
                    Align::Left   => 0,
                    Align::Right  => padding,
                    Align::Center => padding / 2,
                };
                " ".repeat(before) + &shown + &" ".repeat(padding - before)
            })
            .collect();
        lines.push(cells.join("  ").trim_end().to_string());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::tz;

    #[test]
    fn formats() {
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_000), "1.00 kB");
        assert_eq!(bytes(391_560_000_000), "391.56 GB");
        assert_eq!(bytes(999_994), "999.99 kB");
        assert_eq!(bytes(999_999), "1.00 MB");
        assert_eq!(rate(1_389_999.6), "1.39 MB/s");
        assert_eq!(bytes(u64::MAX), "18.45 EB");
        assert_eq!(rate(524.0), "0.52 kB/s");
        assert_eq!(rate(0.0), "0.00 kB/s");
        assert_eq!(gibibytes_column(&[64404612 << 10, 512 << 20, 256 << 30]), [" 61.4", "  0.5", "256  "]);
        // 0.05 GiB is 53687091.2 bytes
        assert_eq!(gibibytes_column(&[53_687_091, 53_687_092, 1 << 30, 0]), ["0  ", "0.1", "1  ", "0  "]);
        assert_eq!(gibibytes_column(&[1 << 30, 64 << 30]), [" 1", "64"]);
        assert_eq!(gibibytes_column(&[(1 << 30) - 1, u64::MAX]), ["          1", "17179869184"]);
        assert_eq!(gibibytes_column(&[]), Vec::<String>::new());
        assert_eq!(seconds(5), "5s");
        assert_eq!(seconds(210), "3m 30s");
        assert_eq!(seconds(3723), "1h 2m 3s");
        assert_eq!(seconds(90061), "1d 1h 1m 1s");
        assert_eq!(truncate("tmux", 4), "tmux");
        assert_eq!(truncate("tmux new", 4), "tmu…");
        assert_eq!(version_change("6.18.64", "6.18.64"), "6.18.64");
        assert_eq!(version_change("6.18.64", "6.18.65"), "6.18.64 → .65");
        assert_eq!(version_change("6.18.64", "6.18.6"), "6.18.64 → .6");
        assert_eq!(version_change("6.1.0", "6.18.0"), "6.1.0 → .18.0");
        assert_eq!(version_change("6.18.64", "6.18.64-rt"), "6.18.64 → .64-rt");
        assert_eq!(version_change("6.18.64-lab.1", "6.18.64-lab.65"), "6.18.64-lab.1 → .65");
        assert_eq!(version_change("6.18.64", "7.0.1"), "6.18.64 → 7.0.1");
        // Where the number of parts changes, a shortened `new` would seem
        // to replace other parts, as ".1" would seem to replace the "18" or
        // ".65" the "1".
        assert_eq!(version_change("6.18", "6.18.1"), "6.18 → 6.18.1");
        assert_eq!(version_change("6.18.64", "6.18"), "6.18.64 → 6.18");
        assert_eq!(version_change("6.18.64-lab.1", "6.18.65"), "6.18.64-lab.1 → 6.18.65");
    }

    #[test]
    fn lays_out_tables() {
        let rows = [vec!["name", "kernel", "okay"], vec!["one", "6.18.54 → 6.18.55", "no"], vec!["three", "", ""]];
        let rows: Vec<Vec<Cell>> = rows.iter().map(|row| row.iter().map(|&text| Style::Plain.cell(text)).collect()).collect();
        assert_eq!(table(&rows, false), ["name   kernel             okay", "one    6.18.54 → 6.18.55  no", "three"]);
        assert_eq!(table(&rows, true), table(&rows, false));
        assert_eq!(table(&[], true), Vec::<String>::new());
        let cell = |text: &str, align| Style::Plain.cell(text).aligned(align);
        let rows = [
            vec![cell("net", Align::Center), cell("load", Align::Left), cell("x", Align::Left)],
            vec![cell("1.5 kB/s", Align::Right), cell("0.5", Align::Right), cell("", Align::Right)],
        ];
        assert_eq!(table(&rows, false), ["  net     load  x", "1.5 kB/s   0.5"]);
        // Wide and combining characters are padded by the columns they take.
        let rows = [vec![cell("/界界", Align::Left), cell("x", Align::Left)], vec![cell("/cafe\u{301}", Align::Left), cell("y", Align::Left)]];
        assert_eq!(table(&rows, false), ["/界界  x", "/cafe\u{301}  y"]);
    }

    #[test]
    fn styles_tables() {
        let rows = [vec![Style::Bold.cell("NAME"), Style::Bold.cell("OKAY")], vec![Style::Plain.cell("three"), Style::Red.cell("no")]];
        assert_eq!(table(&rows, true), ["\x1b[1mNAME\x1b[0m   \x1b[1mOKAY\x1b[0m", "three  \x1b[31mno\x1b[0m"]);
        assert_eq!(table(&rows, false), ["NAME   OKAY", "three  no"]);
        assert_eq!(table(&[vec![Style::Plain.cell("a"), Style::Red.cell("")]], true), ["a"]);
        let rows = [vec![Style::Bold.cell("NET").aligned(Align::Center)], vec![Style::Red.cell("12.50").aligned(Align::Right)], vec![Style::Yellow.cell("1.0").aligned(Align::Right)]];
        assert_eq!(table(&rows, true), [" \x1b[1mNET\x1b[0m", "\x1b[31m12.50\x1b[0m", "  \x1b[33m1.0\x1b[0m"]);
        let rows = [vec![Style::Plain.cell("ab").then(Style::Red, "c").then(Style::Green, ""), Style::Plain.cell("x")], vec![Style::Plain.cell("a"), Style::Plain.cell("y")]];
        assert_eq!(table(&rows, true), ["ab\x1b[31mc\x1b[0m  x", "a    y"]);
    }

    #[test]
    fn shows_minutes() {
        let time: Timestamp = "2026-12-31T22:30:59Z".parse().unwrap();
        let cell = minute(time, &TimeZone::fixed(tz::offset(2)));
        assert_eq!(cell.spans, [(Style::Plain, "01-01".into()), (Style::Dim, "T".into()), (Style::Plain, "00:30".into())]);
        assert_eq!(minute(time, &TimeZone::UTC).spans[2].1, "22:30");
    }
}
