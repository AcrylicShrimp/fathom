use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

pub fn char_display_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

pub fn truncate_display_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_string();
    }
    let ellipsis_w = 1usize;
    let target = max_width.saturating_sub(ellipsis_w);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = char_display_width(ch);
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

pub fn wrap_display_lines(text: &str, max_width: usize) -> Vec<String> {
    let width = max_width.max(1);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut used = 0usize;
        for ch in raw_line.chars() {
            let w = char_display_width(ch).min(width);
            if used > 0 && used + w > width {
                out.push(current);
                current = String::new();
                used = 0;
            }
            current.push(ch);
            used += w;
        }
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextEditor {
    text: String,
    cursor: usize,
}

impl TextEditor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self { text, cursor }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn insert_char(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(prev_idx..self.cursor);
            self.cursor = prev_idx;
        }
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    pub fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev_idx;
        }
    }

    pub fn move_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub fn move_home(&mut self) {
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |pos| pos + 1);
        self.cursor = line_start;
    }

    pub fn move_end(&mut self) {
        let line_end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |rel| self.cursor + rel);
        self.cursor = line_end;
    }

    pub fn move_up(&mut self) {
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |pos| pos + 1);
        if line_start == 0 {
            return;
        }
        let target_col = display_width(&self.text[line_start..self.cursor]);
        let prev_end = line_start - 1;
        let prev_start = self.text[..prev_end].rfind('\n').map_or(0, |pos| pos + 1);
        self.cursor =
            byte_offset_for_display_col(&self.text[prev_start..prev_end], target_col) + prev_start;
    }

    pub fn move_down(&mut self) {
        let Some(rel_nl) = self.text[self.cursor..].find('\n') else {
            return;
        };
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |pos| pos + 1);
        let target_col = display_width(&self.text[line_start..self.cursor]);
        let next_start = self.cursor + rel_nl + 1;
        let next_end = self.text[next_start..]
            .find('\n')
            .map_or(self.text.len(), |rel| next_start + rel);
        self.cursor =
            byte_offset_for_display_col(&self.text[next_start..next_end], target_col) + next_start;
    }

    pub fn clear_to_line_start(&mut self) {
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |pos| pos + 1);
        if line_start < self.cursor {
            self.text.drain(line_start..self.cursor);
            self.cursor = line_start;
        }
    }

    pub fn delete_prev_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prefix = &self.text[..self.cursor];
        let trimmed = prefix.trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
        let cut_at = trimmed
            .rfind(|c: char| c.is_whitespace())
            .map_or(0, |pos| pos + 1);
        let target = if cut_at == self.cursor && self.cursor > 0 {
            prefix.char_indices().next_back().map_or(0, |(idx, _)| idx)
        } else {
            cut_at
        };
        self.text.drain(target..self.cursor);
        self.cursor = target;
    }

    pub fn render_lines_and_cursor(&self, inner_width: u16) -> (Vec<String>, u16, u16) {
        layout_editor(&self.text, self.cursor, inner_width, false)
    }

    pub fn render_masked_lines_and_cursor(&self, inner_width: u16) -> (Vec<String>, u16, u16) {
        layout_editor(&self.text, self.cursor, inner_width, true)
    }
}

fn byte_offset_for_display_col(line: &str, target_col: usize) -> usize {
    let mut used = 0usize;
    for (idx, ch) in line.char_indices() {
        let w = char_display_width(ch);
        if used + w > target_col {
            return idx;
        }
        used += w;
    }
    line.len()
}

fn layout_editor(
    text: &str,
    cursor: usize,
    inner_width: u16,
    masked: bool,
) -> (Vec<String>, u16, u16) {
    let width = usize::from(inner_width.max(1));
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut col = 0usize;
    let mut cursor_pos: Option<(u16, u16)> = None;

    for (idx, raw_ch) in text.char_indices() {
        if idx == cursor && cursor_pos.is_none() {
            cursor_pos = Some((
                col.min(u16::MAX as usize) as u16,
                lines.len().min(u16::MAX as usize) as u16,
            ));
        }

        if raw_ch == '\n' {
            lines.push(current);
            current = String::new();
            col = 0;
            continue;
        }

        let ch = if masked { '*' } else { raw_ch };
        let w = char_display_width(ch).min(width);
        if col > 0 && col + w > width {
            lines.push(current);
            current = String::new();
            col = 0;
            if idx == cursor {
                cursor_pos = Some((0, lines.len().min(u16::MAX as usize) as u16));
            }
        }
        current.push(ch);
        col += w;
    }

    if cursor_pos.is_none() {
        if col >= width && width > 0 {
            lines.push(current);
            current = String::new();
            col = 0;
        }
        cursor_pos = Some((
            col.min(u16::MAX as usize) as u16,
            lines.len().min(u16::MAX as usize) as u16,
        ));
    }

    lines.push(current);
    let (cx, cy) = cursor_pos.unwrap_or((0, 0));
    (lines, cx, cy)
}

pub fn render_markdown_lines(text: &str, width: usize, base_style: Style) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut in_code_block = false;
    let code_style = Style::default().fg(Color::Cyan);
    let fence_style = Style::default().fg(Color::DarkGray);

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") {
            in_code_block = !in_code_block;
            let label = if in_code_block {
                let lang = trimmed.trim_start_matches('`').trim();
                if lang.is_empty() {
                    "┌─ code".to_string()
                } else {
                    format!("┌─ {lang}")
                }
            } else {
                "└─".to_string()
            };
            out.push(Line::from(Span::styled(
                truncate_display_width(&label, width),
                fence_style,
            )));
            continue;
        }

        if in_code_block {
            for wrapped in wrap_display_lines(raw_line, width.saturating_sub(2).max(1)) {
                out.push(Line::from(vec![
                    Span::styled("│ ", fence_style),
                    Span::styled(wrapped, code_style),
                ]));
            }
            continue;
        }

        if raw_line.is_empty() {
            out.push(Line::from(String::new()));
            continue;
        }

        if trimmed.starts_with("### ") || trimmed.starts_with("## ") || trimmed.starts_with("# ") {
            let heading = trimmed.trim_start_matches('#').trim_start();
            let heading_style = base_style.fg(Color::LightCyan).add_modifier(Modifier::BOLD);
            for wrapped in wrap_display_lines(heading, width) {
                out.push(Line::from(Span::styled(wrapped, heading_style)));
            }
            continue;
        }

        if let Some((prefix, rest)) = split_bullet_prefix(raw_line) {
            let prefix_w = display_width(prefix);
            let cont_prefix = " ".repeat(prefix_w);
            let spans = parse_inline_spans(rest, base_style);
            let wrapped = wrap_styled_spans(&spans, width.saturating_sub(prefix_w).max(1));
            for (idx, line_spans) in wrapped.into_iter().enumerate() {
                let mut full = Vec::with_capacity(line_spans.len() + 1);
                let marker = if idx == 0 {
                    prefix.to_string()
                } else {
                    cont_prefix.clone()
                };
                full.push(Span::styled(marker, Style::default().fg(Color::DarkGray)));
                full.extend(line_spans);
                out.push(Line::from(full));
            }
            continue;
        }

        let spans = parse_inline_spans(raw_line, base_style);
        for line_spans in wrap_styled_spans(&spans, width) {
            out.push(Line::from(line_spans));
        }
    }

    if out.is_empty() {
        out.push(Line::from(String::new()));
    }
    out
}

fn split_bullet_prefix(line: &str) -> Option<(&str, &str)> {
    let leading_spaces = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[leading_spaces..];
    for marker in ["- ", "* ", "+ "] {
        if rest.starts_with(marker) {
            let prefix_len = leading_spaces + marker.len();
            return Some((&line[..prefix_len], &line[prefix_len..]));
        }
    }
    None
}

fn parse_inline_spans(line: &str, base_style: Style) -> Vec<(String, Style)> {
    let mut out = Vec::new();
    let mut rest = line;
    let code_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let bold_style = base_style.add_modifier(Modifier::BOLD);
    let mention_style = Style::default()
        .fg(Color::LightMagenta)
        .add_modifier(Modifier::BOLD);

    while !rest.is_empty() {
        if let Some(after_tick) = rest.strip_prefix('`')
            && let Some(end_tick) = after_tick.find('`')
            && end_tick > 0
        {
            let code = &after_tick[..end_tick];
            out.push((code.to_string(), code_style));
            rest = &after_tick[end_tick + 1..];
            continue;
        }

        if let Some(after_bold) = rest.strip_prefix("**")
            && let Some(end_bold) = after_bold.find("**")
            && end_bold > 0
        {
            let inner = &after_bold[..end_bold];
            out.push((inner.to_string(), bold_style));
            rest = &after_bold[end_bold + 2..];
            continue;
        }

        if rest.starts_with('@') && (out.is_empty() || ends_with_separator(&out)) {
            let after_at = &rest[1..];
            let mention_len = after_at
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
                .count();
            if mention_len > 0 {
                let mention = &rest[..1 + mention_len];
                out.push((mention.to_string(), mention_style));
                rest = &rest[1 + mention_len..];
                continue;
            }
        }

        let next_special = find_next_special(rest).unwrap_or(rest.len());
        let cut = if next_special == 0 {
            rest.chars().next().map_or(1, char::len_utf8)
        } else {
            next_special
        };
        out.push((rest[..cut].to_string(), base_style));
        rest = &rest[cut..];
    }

    out
}

fn ends_with_separator(spans: &[(String, Style)]) -> bool {
    spans
        .last()
        .and_then(|(text, _)| text.chars().next_back())
        .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
}

fn find_next_special(s: &str) -> Option<usize> {
    s.char_indices()
        .skip(1)
        .find(|(_, ch)| matches!(ch, '`' | '*' | '@'))
        .map(|(idx, _)| idx)
}

fn wrap_styled_spans(spans: &[(String, Style)], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current_line: Vec<Span<'static>> = Vec::new();
    let mut current_text = String::new();
    let mut current_style: Option<Style> = None;
    let mut col = 0usize;

    let flush_segment =
        |line: &mut Vec<Span<'static>>, text: &mut String, style: &Option<Style>| {
            if !text.is_empty()
                && let Some(st) = style
            {
                line.push(Span::styled(std::mem::take(text), *st));
            }
        };

    for (segment, style) in spans {
        for ch in segment.chars() {
            let w = char_display_width(ch).min(width);
            if col > 0 && col + w > width {
                flush_segment(&mut current_line, &mut current_text, &current_style);
                lines.push(std::mem::take(&mut current_line));
                col = 0;
            }
            if current_style != Some(*style) {
                flush_segment(&mut current_line, &mut current_text, &current_style);
                current_style = Some(*style);
            }
            current_text.push(ch);
            col += w;
        }
    }

    flush_segment(&mut current_line, &mut current_text, &current_style);
    if !current_line.is_empty() || lines.is_empty() {
        lines.push(current_line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_tracks_cursor_for_korean_and_multiline_text() {
        let mut editor = TextEditor::new();
        for ch in "안녕a하세요".chars() {
            editor.insert_char(ch);
        }
        // Width 6: "안녕a" = 2+2+1 = 5 cols (next '하' width 2 > 1 remaining -> wraps!)
        // Line 0: "안녕a", Line 1: "하세요" (width 6) -> cursor at end of line 1 wraps or col 6.
        let (lines, cx, cy) = editor.render_lines_and_cursor(6);
        assert_eq!(lines, vec!["안녕a", "하세요", ""]);
        assert_eq!((cx, cy), (0, 2));

        // Move left twice from end ("안녕a하|세요") -> at '세' on line 1, col 2.
        editor.move_left();
        editor.move_left();
        let (lines2, cx2, cy2) = editor.render_lines_and_cursor(8);
        assert_eq!(lines2, vec!["안녕a하", "세요"]);
        assert_eq!((cx2, cy2), (0, 1));

        editor.backspace();
        assert_eq!(editor.as_str(), "안녕a세요");

        editor.insert_newline();
        editor.insert_char('!');
        let (lines3, cx3, cy3) = editor.render_lines_and_cursor(20);
        assert_eq!(lines3, vec!["안녕a", "!세요"]);
        assert_eq!((cx3, cy3), (1, 1));

        editor.move_up();
        assert_eq!(editor.render_lines_and_cursor(20).2, 0);
        editor.move_down();
        assert_eq!(editor.render_lines_and_cursor(20).2, 1);
    }

    #[test]
    fn truncates_korean_without_splitting_chars_or_exceeding_width() {
        let s = "한글테스트ABC";
        let truncated = truncate_display_width(s, 6);
        assert_eq!(truncated, "한글…");
        assert!(display_width(&truncated) <= 6);
    }

    #[test]
    fn renders_markdown_mentions_code_and_bullets() {
        let md = "Hello @fathom, check **this** and `shell__run`:\n- 한글 항목\n```rust\nfn main() {}\n```";
        let lines = render_markdown_lines(md, 45, Style::default());
        let plain: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(
            plain,
            vec![
                "Hello @fathom, check this and shell__run:",
                "- 한글 항목",
                "┌─ rust",
                "│ fn main() {}",
                "└─",
            ]
        );
    }
}
