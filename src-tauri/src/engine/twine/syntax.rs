//! Locate literal player text while preserving passage metadata and SugarCube code.

use std::{ops::Range, sync::OnceLock};

use anyhow::{ensure, Result};
use html_escape::{decode_html_entities, encode_text};
use regex::{Regex, RegexBuilder};

use crate::{engine::codes, model::UnitKind};

pub(super) struct Span {
    pub range: Range<usize>,
    pub source: String,
    pub passage: String,
    pub speaker: Option<String>,
    pub kind: UnitKind,
    quote: Option<u8>,
    wiki_label: bool,
    implicit_target: Option<String>,
}

impl Span {
    pub fn pointer(&self) -> String {
        format!("{}:{}", self.range.start, self.range.len())
    }

    pub fn encode(&self, translation: &str) -> Result<String> {
        let mut expected: Vec<_> = variables(&self.source).map(|m| m.as_str()).collect();
        let tokens: Vec<_> = variables(translation).collect();
        let mut actual: Vec<_> = tokens.iter().map(|m| m.as_str()).collect();
        expected.sort_unstable();
        actual.sort_unstable();
        ensure!(expected == actual, "SugarCube variables changed");
        ensure!(!translation.contains('\0'), "translation contains NUL");
        let mut result = String::new();
        if self.wiki_label {
            ensure!(
                !translation.contains(['[', ']', '|', '\r', '\n'])
                    && !translation.contains("->")
                    && !translation.contains("<-"),
                "link label contains SugarCube link syntax"
            );
            result.push_str(translation);
            if let Some(target) = &self.implicit_target {
                result.push('|');
                result.push_str(target);
            }
        } else {
            let mut cursor = 0;
            for token in tokens {
                push_literal(&mut result, &translation[cursor..token.start()]);
                result.push_str(token.as_str());
                cursor = token.end();
            }
            push_literal(&mut result, &translation[cursor..]);
        }
        if let Some(quote) = self.quote {
            result = codes::escape_js_literal(&result, quote);
        }
        Ok(encode_text(&result).into_owned())
    }
}

fn push_literal(output: &mut String, text: &str) {
    // The passage is HTML-decoded before the wikifier runs, so literal text
    // needs its own entity layer to avoid becoming markup or a macro.
    for ch in text.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '[' | ']' | '@' | '$' | '_' | '/' | '\\' | '\'' | '=' | '~' | '^' | '!' | '*' | '#'
            | '|' | '%' | ';' | ':' => {
                use std::fmt::Write;
                write!(output, "&#{};", ch as u32).unwrap();
            }
            _ => output.push(ch),
        }
    }
}

pub(in crate::engine) fn variables(text: &str) -> impl Iterator<Item = regex::Match<'_>> {
    static VARIABLE: OnceLock<Regex> = OnceLock::new();
    let re = VARIABLE.get_or_init(|| {
        Regex::new(r#"[\$_][A-Za-z_$][A-Za-z0-9_$]*(?:\.[A-Za-z_$][A-Za-z0-9_$]*|\[(?:[0-9]+|[\$_][A-Za-z_$][A-Za-z0-9_$]*|"[^"\r\n]*"|'[^'\r\n]*')\])*"#).unwrap()
    });
    re.find_iter(text).filter(move |m| {
        m.start() == 0 || {
            let prev = text.as_bytes()[m.start() - 1];
            !prev.is_ascii_alphanumeric() && !matches!(prev, b'_' | b'$')
        }
    })
}

pub(super) fn extract(data: &str) -> Vec<Span> {
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static ATTR: OnceLock<Regex> = OnceLock::new();
    let blocks = BLOCK.get_or_init(|| {
        // SugarCube user scripts can contain arbitrary strings, including fake tags.
        RegexBuilder::new(r#"<!--.*?-->|<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>|<tw-passagedata\b((?:[^>"']|"[^"]*"|'[^']*')*)>(.*?)</tw-passagedata\s*>"#)
            .case_insensitive(true)
            .dot_matches_new_line(true)
            .build()
            .unwrap()
    });
    let attrs = ATTR
        .get_or_init(|| Regex::new(r#"(?i)\s(name|tags)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());
    let mut spans = Vec::new();
    for capture in blocks.captures_iter(data) {
        let (Some(header), Some(body)) = (capture.get(1), capture.get(2)) else {
            continue;
        };
        let mut name = "";
        let mut tags = "";
        for attr in attrs.captures_iter(header.as_str()) {
            let value = attr.get(2).or_else(|| attr.get(3)).unwrap().as_str();
            if attr[1].eq_ignore_ascii_case("name") {
                name = value;
            } else {
                tags = value;
            }
        }
        let name = decode_html_entities(name);
        let tags = decode_html_entities(tags);
        if name.is_empty()
            || matches!(
                &*name,
                "StoryInit" | "StoryStylesheet" | "StoryJavaScript" | "StorySettings"
            )
            || tags.split_ascii_whitespace().any(|tag| {
                tag.starts_with("Twine.")
                    || matches!(tag, "script" | "stylesheet" | "widget" | "annotation")
            })
        {
            continue;
        }
        let (text, offsets) = decode_passage(body.as_str());
        let mut scanner = Scanner {
            text: &text,
            offsets: &offsets,
            base: body.start(),
            name: &name,
            spans: &mut spans,
            assigned: Vec::new(),
            pending: Vec::new(),
            resolved: Vec::new(),
        };
        scanner.scan(0..text.len(), UnitKind::Dialogue, None);
        scanner.flush_assignments();
    }
    // A `<<quest NAME>>` title lives at the earlier `<<set NAME = "…">>`, so the
    // spans are emitted out of document order; inject needs them ascending.
    spans.sort_by_key(|span| span.range.start);
    spans
}

/// Map the decoded byte boundaries back to the source, including HTML entities.
fn decode_passage(raw: &str) -> (String, Vec<usize>) {
    static ENTITY: OnceLock<Regex> = OnceLock::new();
    let entities = ENTITY.get_or_init(|| Regex::new(r"&[#A-Za-z0-9]+;").unwrap());
    let mut decoded = String::with_capacity(raw.len());
    let mut offsets = Vec::with_capacity(raw.len() + 1);
    let mut cursor = 0;
    for entity in entities.find_iter(raw) {
        let replacement = decode_html_entities(entity.as_str());
        if replacement == entity.as_str() {
            continue;
        }
        decoded.push_str(&raw[cursor..entity.start()]);
        offsets.extend(cursor..entity.start());
        decoded.push_str(&replacement);
        offsets.extend(std::iter::repeat(entity.start()).take(replacement.len()));
        cursor = entity.end();
    }
    decoded.push_str(&raw[cursor..]);
    offsets.extend(cursor..=raw.len());
    (decoded, offsets)
}

struct Scanner<'a> {
    text: &'a str,
    offsets: &'a [usize],
    base: usize,
    name: &'a str,
    spans: &'a mut Vec<Span>,
    /// `<<set NAME = "literal">>` seen so far in this passage: `<<quest NAME>>`
    /// points at the literal, which is text even though a plain `set` is code.
    assigned: Vec<(String, Range<usize>, u8)>,
    /// Every literal assignment in this passage, newest last. Custom menus read
    /// them through `_options`/`<<run>>` helpers, so nothing else points at them.
    pending: Vec<(Range<usize>, u8)>,
    /// Literals already emitted through `assigned`, so repeated references to the
    /// same variable do not create duplicate units.
    resolved: Vec<Range<usize>>,
}

impl Scanner<'_> {
    fn scan(&mut self, range: Range<usize>, kind: UnitKind, quote: Option<u8>) {
        static TOKEN: OnceLock<Regex> = OnceLock::new();
        static RAW_CLOSE: OnceLock<Regex> = OnceLock::new();
        let tokens = TOKEN.get_or_init(|| {
            Regex::new(r"(?i)<!--|/\*|/%|<<|\[\[|\[img\[|</?[a-z]|@@(?:[.#][^;\r\n<]+;)?|https?://[^\s<]+|''|//|__|==|\^\^|~~|\r?\n").unwrap()
        });
        let raw_close = RAW_CLOSE.get_or_init(|| {
            Regex::new(r"(?i)</(script|style|textarea)\s*>|<</script\s*>>").unwrap()
        });
        let mut cursor = range.start;
        let text = &self.text[..range.end];
        while let Some(token) = tokens.find_at(text, cursor) {
            let start = token.start();
            self.push(cursor..start, kind, quote, false, None);
            let tail = &text[start..];
            cursor = match token.as_str() {
                "<<" => {
                    let Some(end) = quoted_end(text, start + 2, ">>", true) else {
                        return;
                    };
                    let macro_text = &text[start + 2..end];
                    let name_end = macro_text
                        .find(char::is_whitespace)
                        .unwrap_or(macro_text.len());
                    let name = &macro_text[..name_end];
                    if name.eq_ignore_ascii_case("script") {
                        raw_close
                            .find_iter(&text[end + 2..])
                            .find(|m| m.as_str().starts_with("<<"))
                            .map_or(range.end, |m| end + 2 + m.end())
                    } else {
                        if quote.is_none() {
                            self.macro_text(start + 2 + name_end..end, name);
                        }
                        end + 2
                    }
                }
                "[[" => {
                    let Some(end) = wiki_end(text, start + 2) else {
                        return;
                    };
                    if quote.is_none() {
                        self.link(start + 2..end);
                    }
                    end + 2
                }
                "<!--" => after(tail, start, "-->", range.end),
                "/*" => after(tail, start, "*/", range.end),
                "/%" => after(tail, start, "%/", range.end),
                found if found.eq_ignore_ascii_case("[img[") => {
                    let Some(end) = wiki_end(text, start + 5) else {
                        return;
                    };
                    end + 2
                }
                tag if tag.starts_with('<') => {
                    let Some(end) = quoted_end(text, token.end(), ">", false) else {
                        return;
                    };
                    let name = text[start + 1..end]
                        .split(|c: char| c.is_whitespace() || c == '/')
                        .next()
                        .unwrap_or_default();
                    if matches!(
                        name.to_ascii_lowercase().as_str(),
                        "script" | "style" | "textarea"
                    ) {
                        raw_close
                            .captures_iter(&text[end + 1..])
                            .find(|m| {
                                m.get(1)
                                    .is_some_and(|m| m.as_str().eq_ignore_ascii_case(name))
                            })
                            .map_or(range.end, |m| end + 1 + m.get(0).unwrap().end())
                    } else {
                        end + 1
                    }
                }
                _ => token.end(),
            };
        }
        self.push(cursor..range.end, kind, quote, false, None);
    }

    fn macro_text(&mut self, range: Range<usize>, name: &str) {
        // `<<set _title = "text">>` holds text only when a `quest` shows it.
        if name.eq_ignore_ascii_case("set") {
            self.set_assignment(range);
            return;
        }
        // `<<quest "title" "hint" "bonus">>` shows both string arguments in the
        // notebook. The bare `"wait"` title is an internal sentinel the widget
        // replaces, and the third argument is a styling flag, so neither is text.
        if name.eq_ignore_ascii_case("quest") {
            self.quest_args(range);
            return;
        }
        let kind = match name {
            "npcLine" | "mcLine" | "maleLine" | "femaleLine" | "mcThinking" => UnitKind::Dialogue,
            "notification" | "warningText" | "infoText" => UnitKind::Message,
            "collapsiblePanel" => UnitKind::Title,
            "link" | "button" | "linkappend" | "linkprepend" | "linkreplace" | "mcci" | "ci"
            | "lrs" | "mclrs" | "mLink" | "locationButton" => UnitKind::Choice,
            _ => return,
        };
        let mut args = self.text[range.clone()].trim();
        let named_speaker = matches!(name, "npcLine" | "maleLine" | "femaleLine");
        let mut speaker = None;
        if named_speaker {
            // These widgets accept either (text) or (speaker, text).
            let Some(&first) = args.as_bytes().first() else {
                return;
            };
            let first_end = match first {
                b'"' | b'\'' | b'`' => {
                    let Some(end) = quote_end(args.as_bytes(), 0, args.len(), first) else {
                        return;
                    };
                    end + 1
                }
                _ => args.find(char::is_whitespace).unwrap_or(args.len()),
            };
            let rest = &args[first_end..];
            if !rest.is_empty() {
                if !rest.starts_with(char::is_whitespace) {
                    return;
                }
                if matches!(first, b'"' | b'\'') {
                    let value = codes::unescape_js(&args[1..first_end - 1]);
                    let value = value.trim();
                    if !value.is_empty()
                        && variables(value).next().is_none()
                        && !value.contains(['<', '>', '[', ']', '\n', '\r'])
                    {
                        speaker = Some(value.to_owned());
                    }
                }
                args = rest.trim_start();
            }
        }
        let args_end = range.start + self.text[range.clone()].trim_end().len();
        let start = args_end - args.len();
        let Some(first) = args.as_bytes().first().copied() else {
            return;
        };
        if first != b'"' && first != b'\'' {
            // `<<ci _title>>`: the label lives in the `<<set>>` for `_title`.
            self.resolve_arg(start..args_end, kind, false);
            return;
        }
        let quote = first;
        let Some(end) = quote_end(self.text.as_bytes(), start, range.end, quote) else {
            return;
        };
        if named_speaker && end + 1 != args_end {
            return;
        }
        let first_span = self.spans.len();
        self.scan(start + 1..end, kind, Some(quote));
        for span in &mut self.spans[first_span..] {
            span.speaker = speaker.clone();
        }
    }

    /// Remember `<<set NAME = "text">>` (`to` also works) when the value starts
    /// with a string literal, so a later `<<quest NAME …>>` can point at it.
    /// Any other assignment forgets NAME: a variable built at runtime must not
    /// fall back to the value an earlier branch gave it.
    fn set_assignment(&mut self, range: Range<usize>) {
        let text = self.text;
        let mut cursor = skip_whitespace(text, range.start, range.end);
        let name_start = cursor;
        while cursor < range.end && is_ident_byte(text.as_bytes()[cursor]) {
            cursor += 1;
        }
        if cursor == name_start || text.as_bytes()[name_start].is_ascii_digit() {
            return;
        }
        let name = text[name_start..cursor].to_owned();
        cursor = skip_whitespace(text, cursor, range.end);
        let after_name = &text[cursor..range.end];
        let value = if let Some(rest) = after_name.strip_prefix('=') {
            range.end - rest.len()
        } else if let Some(rest) = after_name
            .strip_prefix("to")
            .filter(|rest| rest.starts_with(char::is_whitespace))
        {
            range.end - rest.len()
        } else {
            self.assigned.retain(|(known, _, _)| *known != name);
            return;
        };
        cursor = skip_whitespace(text, value, range.end);
        let Some(&quote @ (b'"' | b'\'')) = text.as_bytes().get(cursor) else {
            self.assigned.retain(|(known, _, _)| *known != name);
            return;
        };
        let Some(end) = quote_end(text.as_bytes(), cursor, range.end, quote) else {
            return;
        };
        self.assigned.retain(|(known, _, _)| *known != name);
        self.assigned.push((name, cursor + 1..end, quote));
        self.pending.push((cursor + 1..end, quote));
    }

    /// Extract the title and hint of a `quest` macro: the first two arguments
    /// when they are string literals. Expressions are skipped without losing
    /// the argument position, so a literal hint after `$title` is still found.
    fn quest_args(&mut self, range: Range<usize>) {
        let mut cursor = range.start;
        let mut arg = 0usize;
        while cursor < range.end && arg < 2 {
            cursor = skip_whitespace(self.text, cursor, range.end);
            if cursor >= range.end {
                break;
            }
            let byte = self.text.as_bytes()[cursor];
            if byte == b'"' || byte == b'\'' {
                let Some(end) = quote_end(self.text.as_bytes(), cursor, range.end, byte) else {
                    return;
                };
                self.quest_arg(cursor + 1..end, byte, arg);
                cursor = end + 1;
            } else {
                let end = skip_arg(self.text, cursor, range.end);
                self.resolve_arg(cursor..end, UnitKind::Choice, arg == 0);
                cursor = end;
            }
            arg += 1;
        }
    }

    /// Emit the literal a `<<set>>` gave a variable, once per passage:
    /// `<<ci _title>>` and `<<npcLine _line>>` show the prepared text.
    fn resolve_arg(&mut self, range: Range<usize>, kind: UnitKind, skip_wait: bool) {
        let text = self.text;
        let end = skip_arg(text, range.start, range.end);
        let name = text[range.start..end].trim();
        if name.is_empty()
            || name.as_bytes()[0].is_ascii_digit()
            || !name.bytes().all(is_ident_byte)
        {
            return;
        }
        let assigned = self
            .assigned
            .iter()
            .rev()
            .find(|(known, _, _)| known == name)
            .map(|(_, literal, quote)| (literal.clone(), *quote));
        let Some((literal, quote)) = assigned else {
            return;
        };
        if self.resolved.contains(&literal) {
            return;
        }
        self.resolved.push(literal.clone());
        if skip_wait && text[literal.clone()].trim() == "wait" {
            return;
        }
        self.scan(literal, kind, Some(quote));
    }

    /// Emit `<<set>>` literals that no recognised macro shows. Custom menus keep
    /// their entries in variables and render them through `_options`/`<<run>>`,
    /// so the assignment is the only pointer to that text. Only strings carrying
    /// an i18n key qualify: those are display markup, not logic values.
    fn flush_assignments(&mut self) {
        for (literal, quote) in std::mem::take(&mut self.pending) {
            if self.resolved.contains(&literal)
                || !self.text[literal.clone()].contains("data-i18n-key")
            {
                continue;
            }
            self.resolved.push(literal.clone());
            self.scan(literal, UnitKind::Dialogue, Some(quote));
        }
    }

    fn quest_arg(&mut self, range: Range<usize>, quote: u8, arg: usize) {
        if arg == 0 && self.text[range.clone()].trim() == "wait" {
            return;
        }
        self.scan(range, UnitKind::Choice, Some(quote));
    }

    fn link(&mut self, range: Range<usize>) {
        let text = &self.text[range.clone()];
        let head = text.split("][").next().unwrap_or_default();
        // Labels with embedded bracket expressions need the full SugarCube
        // link parser; leave these constructs intact.
        if head.contains(['[', ']']) {
            return;
        }
        for (separator, label_first) in [("->", true), ("<-", false), ("|", true)] {
            if let Some((left, right)) = head.split_once(separator) {
                let label = if label_first {
                    range.start..range.start + left.len()
                } else {
                    range.start + left.len() + separator.len()..range.start + head.len()
                };
                if !left.trim().is_empty() && !right.trim().is_empty() {
                    self.push(label, UnitKind::Choice, None, true, None);
                }
                return;
            }
        }
        if !head.contains(['$', '_', '"', '\'', '\r', '\n']) {
            self.push(
                range.start..range.start + head.len(),
                UnitKind::Choice,
                None,
                true,
                Some(head.trim().into()),
            );
        }
    }

    fn push(
        &mut self,
        range: Range<usize>,
        kind: UnitKind,
        quote: Option<u8>,
        wiki_label: bool,
        implicit_target: Option<String>,
    ) {
        let candidate = &self.text[range.clone()];
        let trimmed = candidate.trim();
        let start = range.start + candidate.len() - candidate.trim_start().len();
        let end = start + trimmed.len();
        let source = if quote.is_some() {
            // Other JS escapes have different semantics from a simple text
            // literal; keep those arguments intact.
            if !simple_escapes(trimmed) {
                return;
            }
            codes::unescape_js(trimmed)
        } else {
            trimmed.to_owned()
        };
        let source = if wiki_label {
            source
        } else {
            let display = decode_html_entities(&source);
            if !variables(&source)
                .map(|m| m.as_str())
                .eq(variables(&display).map(|m| m.as_str()))
            {
                return;
            }
            display.into_owned()
        };
        let mut cursor = 0;
        let mut has_text = false;
        for var in variables(&source) {
            has_text |= source[cursor..var.start()].chars().any(char::is_alphabetic);
            cursor = var.end();
        }
        has_text |= source[cursor..].chars().any(char::is_alphabetic);
        if !has_text {
            return;
        }
        self.spans.push(Span {
            range: self.base + self.offsets[start]..self.base + self.offsets[end],
            source,
            passage: self.name.to_owned(),
            speaker: None,
            kind,
            quote,
            wiki_label,
            implicit_target,
        });
    }
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

fn skip_whitespace(text: &str, mut cursor: usize, end: usize) -> usize {
    while cursor < end && text.as_bytes()[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    cursor
}

/// Advance past one macro argument without interpreting it. Quoted strings and
/// bracketed expressions may contain whitespace, so both are tracked.
fn skip_arg(text: &str, mut cursor: usize, end: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    while cursor < end {
        match bytes[cursor] {
            b'"' | b'\'' => {
                let Some(close) = quote_end(bytes, cursor, end, bytes[cursor]) else {
                    return end;
                };
                cursor = close + 1;
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                cursor += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                cursor += 1;
            }
            byte if depth == 0 && byte.is_ascii_whitespace() => return cursor,
            _ => cursor += 1,
        }
    }
    cursor
}

fn simple_escapes(text: &str) -> bool {
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' && !matches!(chars.next(), Some('\\' | '"' | '\'' | 'n' | 'r' | 't')) {
            return false;
        }
    }
    true
}

fn after(text: &str, start: usize, end: &str, limit: usize) -> usize {
    text.find(end)
        .map_or(limit, |offset| start + offset + end.len())
}

fn quoted_end(text: &str, mut cursor: usize, end: &str, escapes: bool) -> Option<usize> {
    let bytes = text.as_bytes();
    while cursor < bytes.len() {
        if bytes[cursor..].starts_with(end.as_bytes()) {
            return Some(cursor);
        }
        if matches!(bytes[cursor], b'"' | b'\'') || (escapes && bytes[cursor] == b'`') {
            cursor = if escapes {
                quote_end(bytes, cursor, bytes.len(), bytes[cursor])? + 1
            } else {
                cursor
                    + 2
                    + bytes[cursor + 1..]
                        .iter()
                        .position(|&b| b == bytes[cursor])?
            };
        } else {
            cursor += 1;
        }
    }
    None
}

fn quote_end(bytes: &[u8], mut cursor: usize, limit: usize, quote: u8) -> Option<usize> {
    cursor += 1;
    while cursor < limit {
        match bytes[cursor] {
            b'\\' => cursor += 2,
            b if b == quote => return Some(cursor),
            _ => cursor += 1,
        }
    }
    None
}

fn wiki_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 2;
    for (index, &byte) in bytes.iter().enumerate().skip(start) {
        match byte {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index - 1);
                }
            }
            _ => {}
        }
    }
    None
}
