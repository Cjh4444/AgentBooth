//! Agent text to terminal rows: sanitizing, wrapping, markdown and copy boxes.

use std::{ops::Range, sync::Arc};

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub type Spans = Vec<(String, Style)>;

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Copy(Arc<str>),
    /// Open or fold one entry, or the group of calls it is in.
    Toggle(usize),
    Group(usize),
    /// Show the subagents an entry stands for.
    Subagents(usize),
}

/// One terminal row. `content` is the column range holding real text, so a
/// selection leaves out borders and bullets. `join` is what stood between this
/// row and the one above when a long line was wrapped; `None` is a new line.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub spans: Spans,
    pub content: Range<usize>,
    pub join: Option<&'static str>,
    /// What a row that was cut leaves out after its content.
    pub rest: String,
    pub hits: Vec<(Range<usize>, Action)>,
}

impl Row {
    pub fn new(spans: Spans) -> Self {
        let width = spans_width(&spans);
        Self { spans, content: 0..width, ..Self::default() }
    }

    /// Put `prefix` in front, keeping it out of the selectable content.
    pub fn indent(&mut self, prefix: Spans) {
        let by = spans_width(&prefix);
        self.spans.splice(0..0, prefix);
        self.content = self.content.start + by..self.content.end + by;
        for (cols, _) in &mut self.hits {
            *cols = cols.start + by..cols.end + by;
        }
    }

    /// The content between two columns.
    pub fn slice(&self, cols: Range<usize>) -> String {
        let all = cols.clone();
        let cols = cols.start.max(self.content.start)..cols.end.min(self.content.end);
        let (mut out, mut at) = (String::new(), 0);
        for g in self.spans.iter().flat_map(|(s, _)| s.graphemes(true)) {
            if cols.contains(&at) {
                out.push_str(g);
            }
            at += g.width();
        }
        // The … stands for the rest, so selecting it copies that.
        if all.contains(&self.content.end) {
            out.push_str(&self.rest);
        }
        out
    }
}

pub fn spans_width(spans: &Spans) -> usize {
    spans.iter().map(|(s, _)| s.width()).sum()
}

/// The only way agent text may enter the program. Removes escape sequences,
/// control characters and characters that hide or reorder text.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\t' => out.push(c),
            '\u{1b}' => match chars.next() {
                Some('[') => while chars.next().is_some_and(|c| !('\u{40}'..='\u{7e}').contains(&c)) {},
                // String sequences run to BEL or ESC \. Stop at a newline so an
                // unfinished one can't swallow the rest of the text.
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(&c) = chars.peek() {
                        if c == '\n' {
                            break;
                        }
                        chars.next();
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                Some('\n') => out.push('\n'),
                _ => {}
            },
            c if c.is_control() => {}
            '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' => {}
            '\u{e0000}'..='\u{e007f}' => {}
            c => out.push(c),
        }
    }
    out
}

pub fn one_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Wrap one logical line. `words` breaks at spaces where it can.
pub fn wrap(spans: &Spans, width: usize, words: bool) -> Vec<Row> {
    let width = width.max(1);
    let cells: Vec<(&str, Style, usize)> =
        spans.iter().flat_map(|(s, style)| s.graphemes(true).map(|g| (g, *style, g.width()))).collect();
    let (mut rows, mut start, mut join) = (Vec::new(), 0, None);
    loop {
        let (mut end, mut used, mut space) = (start, 0, None);
        while end < cells.len() && (used + cells[end].2 <= width || end == start) {
            if cells[end].0 == " " {
                space = Some(end);
            }
            used += cells[end].2;
            end += 1;
        }
        let (cut, next, next_join) = if end == cells.len() {
            (end, end, "")
        } else if words && cells[end].0 == " " {
            (end, end + 1, " ")
        } else if let Some(at) = space.filter(|&at| words && at > start) {
            (at, at + 1, " ")
        } else {
            (end, end, "")
        };
        let mut line: Spans = Vec::new();
        for (g, style, _) in &cells[start..cut] {
            match line.last_mut() {
                Some((s, last)) if last == style => s.push_str(g),
                _ => line.push(((*g).to_owned(), *style)),
            }
        }
        rows.push(Row { join, ..Row::new(line) });
        if end == cells.len() {
            return rows;
        }
        (start, join) = (next, Some(next_join));
    }
}

pub fn plain(text: &str, style: Style, width: usize) -> Vec<Row> {
    text.split('\n').flat_map(|l| wrap(&vec![(l.replace('\t', "    "), style)], width, true)).collect()
}

pub fn lines(count: usize) -> String {
    format!("{count} line{}", if count == 1 { "" } else { "s" })
}

pub fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

pub const COPY: &str = "[ Copy ]";

/// A bordered block whose button copies `source` exactly.
pub fn copy_box(label: &str, source: &str, width: usize) -> Vec<Row> {
    let width = width.max(COPY.len() + 8);
    let inner = width - 4;
    let border = dim();
    let room = width - COPY.len() - 6;
    let label: String = if label.width() + 2 <= room { label.to_owned() } else { String::new() };
    let left = if label.is_empty() { "╭─".to_owned() } else { format!("╭─ {label} ") };
    let fill = width - left.width() - COPY.len() - 4;
    let at = left.width() + fill + 1;
    let mut top = Row::new(vec![
        (left, border),
        (format!("{} ", "─".repeat(fill)), border),
        (COPY.to_owned(), Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        (" ─╮".to_owned(), border),
    ]);
    top.content = 0..0;
    top.hits.push((at..at + COPY.len(), Action::Copy(source.into())));
    let mut rows = vec![top];
    for line in source.split('\n') {
        for mut row in wrap(&vec![(line.replace('\t', "    "), Style::new())], inner, false) {
            let pad = inner.saturating_sub(row.content.end);
            row.spans.push((format!("{} │", " ".repeat(pad)), border));
            row.indent(vec![("│ ".to_owned(), border)]);
            rows.push(row);
        }
    }
    let mut bottom = Row::new(vec![(format!("╰{}╯", "─".repeat(width - 2)), border)]);
    bottom.content = 0..0;
    rows.push(bottom);
    rows
}

#[derive(Default)]
struct Md {
    rows: Vec<Row>,
    line: Spans,
    styles: Vec<Style>,
    lists: Vec<Option<u64>>,
    /// Prefix for the next row (a bullet) and for the rows after it.
    prefix: Vec<(Spans, Spans)>,
    code: Option<(String, String)>,
    link: Option<(String, usize)>,
    table: Option<Vec<Vec<Spans>>>,
    width: usize,
}

impl Md {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }
    fn push_style(&mut self, f: impl FnOnce(Style) -> Style) {
        self.styles.push(f(self.style()));
    }
    fn room(&self) -> usize {
        self.width.saturating_sub(self.prefix.iter().map(|(_, rest)| spans_width(rest)).sum()).max(4)
    }
    fn emit(&mut self, rows: Vec<Row>) {
        for mut row in rows {
            let mut lead = Spans::new();
            for (first, rest) in &mut self.prefix {
                lead.append(&mut std::mem::replace(first, rest.clone()));
            }
            row.indent(lead);
            self.rows.push(row);
        }
    }
    fn flush(&mut self) {
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.emit(wrap(&line, self.room(), true));
        }
    }
    fn gap(&mut self) {
        self.flush();
        if self.lists.is_empty() && self.rows.last().is_some_and(|r| !r.spans.is_empty()) {
            self.rows.push(Row::default());
        }
    }
    fn table(&mut self, table: Vec<Vec<Spans>>) {
        let columns = table.iter().map(Vec::len).max().unwrap_or(0);
        let widths: Vec<usize> =
            (0..columns).map(|c| table.iter().filter_map(|r| r.get(c)).map(spans_width).max().unwrap_or(0)).collect();
        let fits = widths.iter().sum::<usize>() + 3 * columns.saturating_sub(1) <= self.room();
        for (n, cells) in table.into_iter().enumerate() {
            let mut line = Spans::new();
            for (c, mut cell) in cells.into_iter().enumerate() {
                if c > 0 {
                    line.push((" │ ".to_owned(), dim()));
                }
                let pad = widths[c] - spans_width(&cell);
                line.append(&mut cell);
                if fits && c + 1 < columns {
                    line.push((" ".repeat(pad), Style::new()));
                }
            }
            self.emit(wrap(&line, self.room(), true));
            if n == 0 && fits {
                let rule = widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("─┼─");
                let mut row = Row::new(vec![(rule, dim())]);
                row.content = 0..0;
                self.emit(vec![row]);
            }
        }
    }
}

const OPTIONS: Options = Options::ENABLE_TABLES.union(Options::ENABLE_STRIKETHROUGH).union(Options::ENABLE_TASKLISTS);

/// Render already cleaned markdown. The parser turns entities such as `&#27;` into characters, so
/// what may hold one is cleaned again. Code has none, and its copy must stay as it was.
pub fn markdown(source: &str, width: usize) -> Vec<Row> {
    let mut m = Md { width, ..Md::default() };
    for event in Parser::new_ext(source, OPTIONS) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    if m.line.is_empty() {
                        m.gap();
                    }
                }
                Tag::Heading { level, .. } => {
                    m.gap();
                    m.push_style(|s| {
                        let s = s.add_modifier(Modifier::BOLD);
                        if level <= HeadingLevel::H2 { s.fg(Color::Magenta) } else { s }
                    });
                }
                Tag::BlockQuote(_) => {
                    m.gap();
                    let bar = vec![("▌ ".to_owned(), dim())];
                    m.prefix.push((bar.clone(), bar));
                }
                Tag::CodeBlock(kind) => {
                    m.gap();
                    let label = match kind {
                        CodeBlockKind::Fenced(l) => one_line(l.split([' ', ',']).next().unwrap_or("")),
                        CodeBlockKind::Indented => String::new(),
                    };
                    m.code = Some((label, String::new()));
                }
                Tag::List(start) => {
                    m.gap();
                    m.lists.push(start);
                }
                Tag::Item => {
                    m.flush();
                    let mark = match m.lists.last_mut() {
                        Some(Some(n)) => {
                            *n += 1;
                            format!("{}. ", *n - 1)
                        }
                        _ => "• ".to_owned(),
                    };
                    let rest = " ".repeat(mark.width());
                    m.prefix.push((vec![(mark, Style::new().fg(Color::Cyan))], vec![(rest, Style::new())]));
                }
                Tag::Emphasis => m.push_style(|s| s.add_modifier(Modifier::ITALIC)),
                Tag::Strong => m.push_style(|s| s.add_modifier(Modifier::BOLD)),
                Tag::Strikethrough => m.push_style(|s| s.add_modifier(Modifier::CROSSED_OUT)),
                Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                    m.link = Some((one_line(&dest_url), m.line.len()));
                    m.push_style(|s| s.add_modifier(Modifier::UNDERLINED));
                }
                Tag::Table(_) => {
                    m.gap();
                    m.table = Some(Vec::new());
                }
                Tag::TableHead | Tag::TableRow => {
                    if let Some(t) = &mut m.table {
                        t.push(Vec::new());
                    }
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => m.flush(),
                TagEnd::Heading(_) => {
                    m.flush();
                    m.styles.pop();
                }
                TagEnd::BlockQuote(_) => {
                    m.flush();
                    m.prefix.pop();
                }
                TagEnd::CodeBlock => {
                    if let Some((label, code)) = m.code.take() {
                        let rows = copy_box(&label, code.strip_suffix('\n').unwrap_or(&code), m.room());
                        m.emit(rows);
                    }
                }
                TagEnd::List(_) => {
                    m.flush();
                    m.lists.pop();
                }
                TagEnd::Item => {
                    m.flush();
                    m.prefix.pop();
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    m.styles.pop();
                }
                TagEnd::Link | TagEnd::Image => {
                    m.styles.pop();
                    // Always show where a link goes when its text says something else.
                    if let Some((url, from)) = m.link.take() {
                        let shown: String = m.line.iter().skip(from).map(|(s, _)| s.as_str()).collect();
                        if shown != url {
                            m.line.push((format!(" ({url})"), dim()));
                        }
                    }
                }
                TagEnd::TableCell => {
                    let cell = std::mem::take(&mut m.line);
                    if let Some(row) = m.table.as_mut().and_then(|t| t.last_mut()) {
                        row.push(cell);
                    }
                }
                TagEnd::Table => {
                    if let Some(table) = m.table.take() {
                        m.table(table);
                    }
                }
                _ => {}
            },
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => match &mut m.code {
                Some((_, code)) => code.push_str(&t),
                None => {
                    let style = m.style();
                    m.line.push((clean(&t).replace('\n', " ").replace('\t', "    "), style));
                }
            },
            Event::Code(t) => {
                let style = m.style().fg(Color::Yellow);
                m.line.push((t.to_string(), style));
            }
            Event::SoftBreak => m.line.push((" ".to_owned(), Style::new())),
            Event::HardBreak => m.flush(),
            Event::Rule => {
                m.gap();
                let rule = "─".repeat(m.room());
                m.emit(vec![Row::new(vec![(rule, dim())])]);
            }
            Event::TaskListMarker(done) => m.line.push((if done { "☑ " } else { "☐ " }.to_owned(), Style::new())),
            _ => {}
        }
    }
    m.flush();
    m.rows
}

/// Markdown as one clean line of plain text, for a preview.
pub fn unmarked(source: &str) -> String {
    let inline = |tag| matches!(tag, TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link);
    let mut out = String::new();
    for event in Parser::new_ext(&clean(source), OPTIONS) {
        match event {
            // One part at a time, so a code written as an entity can't swallow what follows it.
            Event::Text(t) | Event::Code(t) | Event::Html(t) | Event::InlineHtml(t) => out.push_str(&clean(&t)),
            Event::Start(tag) if inline(tag.to_end()) => {}
            Event::End(tag) if inline(tag) => {}
            _ => out.push(' '),
        }
    }
    one_line(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_has_no_marks_and_runs_no_words_together() {
        let source = "# Title\n**Bo**ld and `co de`, [a link](http://x)\nnext\n\n- one\n  - two\n\n```sh\nls *.rs\n```\n| a | b |\n|---|---|\n| 1 | 2 |\n\n1 < 2 * 3";
        assert_eq!(unmarked(source), "Title Bold and co de, a link next one two ls *.rs a b 1 2 1 < 2 * 3");
        assert_eq!(unmarked("a\u{1b}[31mb &#27;]0;x &#x202e;c **unfinished"), "ab ]0;x c **unfinished");
    }

    #[test]
    fn codes_written_as_entities_are_cleaned_too() {
        let source = "a&#27;[2J&#x202e;b [c](http://x/&#x202e;y&#27;)\n\n~~~ l&#x202e;&#27;\nraw &#27;\n~~~\n\n| t&#x202e; |\n|---|";
        let rows = markdown(source, 60);
        let text = shown(&rows).join("\n");
        assert!(!text.contains(['\u{1b}', '\u{202e}']), "{text:?}");
        assert!(
            text.contains("a[2Jb c (http://x/y)") && text.contains("─ l ─") && text.contains("raw &#27;"),
            "{text}"
        );
    }

    fn shown(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| r.spans.iter().map(|(s, _)| s.as_str()).collect()).collect()
    }

    #[test]
    fn clean_removes_anything_the_terminal_would_act_on() {
        assert_eq!(clean("a\x1b[31mb\x1b[0m\x1b]52;c;ZXZpbA==\x07c\x1b]0;t\x1b\\d\re\u{9b}31m"), "abcde31m");
        assert_eq!(clean("safe\u{202e}txt\u{200b}\u{e0041}"), "safetxt");
        assert_eq!(clean("\x1b]0;unfinished\nnext line"), "\nnext line");
        assert_eq!(clean("a:\n\tb"), "a:\n\tb");
    }

    #[test]
    fn copy_button_keeps_the_source_in_a_narrow_window() {
        let long = format!("curl {}\n\tindented  twice ", "x".repeat(300));
        let rows = markdown(&format!("Run:\n\n```sh\n{long}\n```\n"), 40);
        let copied = rows.iter().flat_map(|r| &r.hits).map(|(_, a)| a.clone()).collect::<Vec<_>>();
        assert_eq!(copied, [Action::Copy(long.as_str().into())]);
        assert!(shown(&rows).iter().all(|r| r.width() <= 40), "{:#?}", shown(&rows));
        let (row, cols) = rows.iter().find_map(|r| r.hits.first().map(|h| (r, h.0.clone()))).unwrap();
        let line: String = row.spans.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(line.chars().skip(cols.start).take(cols.len()).collect::<String>(), COPY);
    }

    #[test]
    fn wrapped_rows_join_back_to_the_original() {
        let text = "one two  three verylongwordthatmustbecut four";
        for width in 1..50 {
            let rows = wrap(&vec![(text.to_owned(), Style::new())], width, true);
            let joined: String =
                rows.iter().map(|r| format!("{}{}", r.join.unwrap_or(""), r.slice(0..usize::MAX))).collect();
            assert_eq!(joined, text, "width {width}");
        }
    }

    #[test]
    fn markdown_blocks() {
        let rows = markdown(
            "# T\nhi **b** `c`\n\n- one\n- two\n  1. x\n\n| a | bb |\n|---|---|\n| 1 | 2 |\n\n[go](http://x)",
            60,
        );
        let text = shown(&rows).join("\n");
        for want in ["T\n\nhi b c", "• one\n• two\n  1. x", "a │ bb\n──┼───\n1 │ 2", "go (http://x)"]
        {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
    }
}
