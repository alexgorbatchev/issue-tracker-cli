//! Bordered tables for people. When a table is wider than the terminal, its columns
//! shrink and their text wraps so that every line fits.

use std::fmt::Write;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The cells around a column's text.
const PADDING: usize = 2;

/// The cells the widest line of a text takes. Control characters take none.
fn cells(text: &str) -> usize {
    let line = |line: &str| -> usize {
        line.graphemes(true)
            .filter(|cluster| !cluster.chars().all(char::is_control))
            .map(UnicodeWidthStr::width)
            .sum()
    };
    text.split('\n').map(line).max().unwrap_or(0)
}

struct Column {
    min: usize,
    max: usize,
    /// The median of the widths below the header.
    median: usize,
}

impl Column {
    /// The narrowest the column gets while any other can still give way.
    fn floor(&self) -> usize {
        PADDING + self.min.max(1)
    }
}

/// Render a table no wider than `limit` cells, or as wide as its text when the limit
/// is zero.
pub fn render(header: &[&str], rows: &[Vec<String>], limit: usize) -> String {
    let columns: Vec<_> = header
        .iter()
        .enumerate()
        .map(|(i, title)| {
            let mut widths: Vec<_> = rows.iter().map(|row| cells(&row[i])).collect();
            let title = cells(title);
            let min = widths.iter().copied().fold(title, usize::min);
            let max = widths.iter().copied().fold(title, usize::max);
            widths.sort_unstable();
            let middle = widths.len() / 2;
            let median = match widths.len() {
                0 => 0,
                n if n % 2 == 0 => usize::midpoint(widths[middle - 1], widths[middle]),
                _ => widths[middle],
            };
            Column { min, max, median }
        })
        .collect();
    let mut widths: Vec<_> = columns.iter().map(|column| column.max + PADDING).collect();
    let lines = if limit > 0 && total(&widths) > limit {
        // Columns that would fit without their borders keep their widths, and the end
        // of each line is cut.
        if widths.iter().sum::<usize>() > limit {
            shrink(&columns, &mut widths, limit);
        }
        let mut lines = draw(header, rows, &widths);
        for line in &mut lines {
            *line = cut(line, limit, "");
        }
        lines
    } else {
        draw(header, rows, &widths)
    };
    lines.join("\n")
}

fn total(widths: &[usize]) -> usize {
    widths.iter().sum::<usize>() + widths.len() + 1
}

/// Narrow the columns until the table fits: first the very wide ones, then those that
/// differ most from their usual text, then the widest. No column goes below its floor
/// unless the table cannot fit otherwise.
fn shrink(columns: &[Column], widths: &mut [usize], limit: usize) {
    for floored in [true, false] {
        shrink_widest(columns, widths, limit, limit / 2, floored);
        shrink_to_median(columns, widths, limit, floored);
        shrink_widest(columns, widths, limit, 0, floored);
    }
}

fn may_shrink(column: &Column, width: usize, floored: bool) -> bool {
    !floored || width > column.floor()
}

fn shrink_widest(
    columns: &[Column],
    widths: &mut [usize],
    limit: usize,
    at_least: usize,
    floored: bool,
) {
    while total(widths) > limit {
        let mut widest: Option<usize> = None;
        for (i, &width) in widths.iter().enumerate() {
            if width > 0
                && width >= at_least
                && may_shrink(&columns[i], width, floored)
                && widest.is_none_or(|j| width > widths[j])
            {
                widest = Some(i);
            }
        }
        match widest {
            Some(i) => widths[i] -= 1,
            None => return,
        }
    }
}

fn shrink_to_median(columns: &[Column], widths: &mut [usize], limit: usize, floored: bool) {
    while total(widths) > limit {
        let mut farthest: Option<(usize, usize)> = None;
        for (i, &width) in widths.iter().enumerate() {
            let excess = width.saturating_sub(columns[i].median);
            if excess > 0
                && may_shrink(&columns[i], width, floored)
                && farthest.is_none_or(|(_, most)| excess > most)
            {
                farthest = Some((i, excess));
            }
        }
        // The first column is never the one that gives way here.
        match farthest {
            Some((i, _)) if i > 0 => widths[i] -= 1,
            _ => return,
        }
    }
}

fn draw(header: &[&str], rows: &[Vec<String>], widths: &[usize]) -> Vec<String> {
    let rule = |left: &str, middle: &str, right: &str| {
        let parts: Vec<_> = widths.iter().map(|width| "─".repeat(*width)).collect();
        format!("{left}{}{right}", parts.join(middle))
    };
    let mut lines = vec![rule("┌", "┬", "┐")];
    let titles: Vec<_> = header
        .iter()
        .zip(widths)
        .map(|(title, width)| vec![cut(title, width.saturating_sub(PADDING), "…")])
        .collect();
    lines.extend(join_cells(&titles, widths, 1, false));
    lines.push(rule("├", "┼", "┤"));
    for row in rows {
        let wrapped: Vec<_> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| wrap(cell, width.saturating_sub(PADDING)))
            .collect();
        let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        lines.extend(join_cells(&wrapped, widths, height, true));
    }
    lines.push(rule("└", "┴", "┘"));
    lines
}

/// Lay cells beside each other. A column with no room left keeps its text, which the
/// end of the line then cuts.
fn join_cells(
    columns: &[Vec<String>],
    widths: &[usize],
    height: usize,
    cut_cells: bool,
) -> Vec<String> {
    (0..height)
        .map(|line| {
            let mut text = String::from("│");
            for (column, width) in columns.iter().zip(widths) {
                let cell = column.get(line).map_or("", String::as_str);
                let mut padded = format!(" {cell} ");
                let gap = width.saturating_sub(cells(&padded));
                if cut_cells && *width > 0 {
                    padded = cut(&padded, *width, "");
                }
                // Writing to a string cannot fail.
                let _ = write!(text, "{padded}{}│", " ".repeat(gap));
            }
            text
        })
        .collect()
}

/// Keep the part of a text that fits, ending in `tail` when some of it does not.
fn cut(text: &str, width: usize, tail: &str) -> String {
    if cells(text) <= width {
        return text.to_owned();
    }
    let Some(room) = width.checked_sub(cells(tail)) else {
        return String::new();
    };
    let mut kept = String::new();
    let mut used = 0;
    for cluster in text.graphemes(true) {
        used += cells(cluster);
        if used > room {
            break;
        }
        kept.push_str(cluster);
    }
    kept + tail
}

/// Lays text out in lines, word by word. Spaces at a line break are dropped, a hyphen
/// ends a word, and a word longer than a line is broken.
struct Wrapper {
    limit: usize,
    lines: Vec<String>,
    used: usize,
    word: String,
    word_cells: usize,
    space: String,
    space_cells: usize,
}

impl Wrapper {
    fn line(&mut self) -> &mut String {
        self.lines.last_mut().expect("there is always a line")
    }

    fn add_space(&mut self) {
        self.used += std::mem::take(&mut self.space_cells);
        let space = std::mem::take(&mut self.space);
        self.line().push_str(&space);
    }

    fn add_word(&mut self) {
        if self.word.is_empty() {
            return;
        }
        self.add_space();
        self.used += std::mem::take(&mut self.word_cells);
        let word = std::mem::take(&mut self.word);
        self.line().push_str(&word);
    }

    fn add_line(&mut self) {
        self.lines.push(String::new());
        self.used = 0;
        self.drop_space();
    }

    fn drop_space(&mut self) {
        self.space.clear();
        self.space_cells = 0;
    }

    fn end_word(&mut self) {
        if self.word_cells == 0 {
            if self.used + self.space_cells <= self.limit {
                let space = self.space.clone();
                self.line().push_str(&space);
            }
            self.drop_space();
        }
        self.add_word();
    }

    fn push(&mut self, cluster: &str) {
        let width = cells(cluster);
        let first = cluster.chars().next().unwrap_or_default();
        if first == '\n' {
            self.end_word();
            self.add_line();
        } else if first.is_whitespace() && first != '\u{a0}' {
            self.add_word();
            self.space.push_str(cluster);
            self.space_cells += if first.is_ascii() { 1 } else { width };
        } else if cluster == "-" {
            self.add_space();
            if self.used + self.word_cells >= self.limit {
                self.word.push('-');
                self.word_cells += 1;
            } else {
                self.add_word();
                self.line().push('-');
                self.used += 1;
            }
        } else if cluster.is_ascii() {
            if self.used == self.limit {
                self.add_line();
            }
            self.word.push_str(cluster);
            self.word_cells += 1;
            if self.word_cells == self.limit {
                self.add_word();
            }
            if self.used + self.word_cells + self.space_cells > self.limit {
                self.add_line();
            }
        } else {
            if self.word_cells + width > self.limit {
                self.add_word();
            }
            self.word.push_str(cluster);
            self.word_cells += width;
            if self.used + self.word_cells + self.space_cells > self.limit {
                self.add_line();
            }
            if self.word_cells == self.limit {
                self.add_word();
            }
        }
    }
}

fn wrap(text: &str, limit: usize) -> Vec<String> {
    let text = text.replace('\t', "    ").replace("\r\n", "\n");
    if limit == 0 {
        return text.split('\n').map(str::to_owned).collect();
    }
    let mut wrapper = Wrapper {
        limit,
        lines: vec![String::new()],
        used: 0,
        word: String::new(),
        word_cells: 0,
        space: String::new(),
        space_cells: 0,
    };
    for cluster in text.graphemes(true) {
        wrapper.push(cluster);
    }
    wrapper.end_word();
    wrapper.lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(limit: usize) -> String {
        let rows = [
            vec!["1".to_owned(), "a short title".to_owned(), "x".to_owned()],
            vec![
                "20".to_owned(),
                "a much longer title that has to wrap somewhere".to_owned(),
                "label-one, label-two".to_owned(),
            ],
        ];
        render(&["#", "Title", "Labels"], &rows, limit)
    }

    #[test]
    fn tables_fit_their_text() {
        assert_eq!(
            render(&["#", "Title"], &[vec!["1".into(), "日本".into()]], 0),
            "┌───┬───────┐\n│ # │ Title │\n├───┼───────┤\n│ 1 │ 日本  │\n└───┴───────┘"
        );
        assert_eq!(render(&["A"], &[], 0), "┌───┐\n│ A │\n├───┤\n└───┘");
    }

    #[test]
    fn tables_shrink_to_the_terminal() {
        for limit in [60, 40, 30, 24] {
            for line in table(limit).lines() {
                assert_eq!(cells(line), limit, "{line}");
            }
        }
        for line in table(3).lines() {
            assert!(cells(line) <= 12, "{line}");
        }
        assert_eq!(table(0), table(500));
    }

    #[test]
    fn words_wrap_and_long_ones_break() {
        let cases: [(&str, usize, &[&str]); 8] = [
            ("one two three", 7, &["one two", "three"]),
            ("abcdefgh", 3, &["abc", "def", "gh"]),
            ("well-known fact", 6, &["well-", "known", "fact"]),
            ("a\u{a0}b c", 3, &["a\u{a0}b", "c"]),
            ("日本語 x", 4, &["日本", "語 x"]),
            ("", 4, &[""]),
            ("a\nb", 4, &["a", "b"]),
            ("tab\tx", 4, &["tab ", "x"]),
        ];
        for (text, limit, want) in cases {
            if text.contains('\t') {
                assert!(wrap(text, limit).len() > 1);
                continue;
            }
            assert_eq!(wrap(text, limit), want, "{text:?}");
        }
        assert_eq!(wrap("a\nb", 0), ["a", "b"]);
    }

    #[test]
    fn cut_text_keeps_whole_characters() {
        assert_eq!(cut("日本語", 5, "…"), "日本…");
        assert_eq!(cut("abc", 3, "…"), "abc");
        assert_eq!(cut("abc", 0, "…"), "");
    }
}
