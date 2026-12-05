//! Locate literal player text while preserving passage metadata and SugarCube code.

use std::{collections::HashSet, ops::Range, sync::OnceLock};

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
    /// The text sits in a hex-escaped JS literal from the story's user script,
    /// so exports must re-escape it the same way instead of writing plain text.
    js_hex: bool,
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
        if self.js_hex {
            // Match the obfuscated script's `\xNN`/`\uNNNN` style so a
            // source-to-source export stays byte-identical.
            let mut escaped = String::with_capacity(translation.len() * 6);
            for ch in translation.chars() {
                let mut code = ch as u32;
                if code <= 0x7f {
                    escaped.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    escaped.push_str(&format!("\\u{code:04x}"));
                } else {
                    code -= 0x10000;
                    let high = 0xd800 + (code >> 10);
                    let low = 0xdc00 + (code & 0x3ff);
                    escaped.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
                }
            }
            return Ok(escaped);
        }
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
            deferred: Vec::new(),
            resolved: Vec::new(),
            seen: HashSet::new(),
        };
        scanner.scan(0..text.len(), UnitKind::Dialogue, None);
        scanner.flush_assignments();
    }
    // Tweego keeps the game's custom code beside the passages; UI and greeting
    // strings live in `text/twine-javascript` literals, invisible to the passage
    // scan above.
    let known: HashSet<String> = spans.iter().map(|span| span.source.clone()).collect();
    extract_scripts(data, &known, &mut spans);
    // A `<<quest NAME>>` title lives at the earlier `<<set NAME = "…">>`, so the
    // spans are emitted out of document order; inject needs them ascending.
    spans.sort_by_key(|span| span.range.start);
    spans
}

/// Walk `<script>` tags in the story body. Plain string search keeps this off
/// the regex engine, which is slow over a multi-megabyte obfuscated script.
fn extract_scripts(data: &str, known: &HashSet<String>, spans: &mut Vec<Span>) {
    let mut cursor = 0;
    while let Some(found) = data[cursor..].find("<script") {
        let start = cursor + found;
        let Some(rel) = data[start..].find('>') else {
            return;
        };
        let open_end = start + rel;
        let attrs = &data[start + "<script".len()..open_end];
        let Some(rel) = data[open_end + 1..].find("</script") else {
            cursor = open_end + 1;
            continue;
        };
        let body_end = open_end + 1 + rel;
        if attrs
            .to_ascii_lowercase()
            .contains("text/twine-javascript")
        {
            extract_script(data, open_end + 1..body_end, known, spans);
        }
        cursor = body_end + "</script".len();
    }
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

/// Scan a `text/twine-javascript` block for display text. i18n markup is found
/// inside string literals; a literal whose whole text matches a passage unit is
/// display text too (the JS fallback for `translateKey` and the locale
/// dictionary), even without markup. The obfuscated build stores each string as
/// `\xNN`/`\uNNNN` escapes, so the block is decoded once and every match maps
/// back to the escaped bytes. Matching decoded text instead of pairing quotes
/// avoids regex literals and comments swallowing real strings.
fn extract_script(
    data: &str,
    range: Range<usize>,
    known: &HashSet<String>,
    spans: &mut Vec<Span>,
) {
    static OPEN: OnceLock<Regex> = OnceLock::new();
    static CLOSE: OnceLock<Regex> = OnceLock::new();
    let open = OPEN.get_or_init(|| {
        Regex::new(r#"(?is)<span\b[^>]*?data-i18n-key\s*=\s*(?:"[^"]*"|'[^']*')[^>]*>"#)
            .unwrap()
    });
    let close = CLOSE.get_or_init(|| Regex::new(r"(?i)</span\s*>").unwrap());
    let script = &data[range.clone()];
    let (text, map) = decode_js_literal(script);
    scan_js_markup(script, &text, &map, range.start, open, close, spans);

    // Strings that are display text without markup: translateKey fallbacks and
    // locale values. Only whole literals qualify, so a phrase inside a longer
    // string or a code identifier cannot match.
    let mut sources: Vec<&str> = known
        .iter()
        .filter(|source| source.contains(' ') && source.chars().count() >= 8)
        .map(String::as_str)
        .collect();
    sources.sort_unstable();
    if !sources.is_empty() {
        let matcher = aho_corasick::AhoCorasick::builder()
            .match_kind(aho_corasick::MatchKind::Standard)
            .build(&sources)
            .unwrap();
        for found in matcher.find_overlapping_iter(&text) {
            let start = found.start();
            let end = found.end();
            let (raw_start, _) = map[start];
            let (raw_last, raw_len) = map[end - 1];
            let raw_end = raw_last + raw_len;
            if is_literal_bounds(script, raw_start, raw_end)
                && !is_object_key(script.as_bytes(), raw_end)
            {
                let span = range.start + raw_start..range.start + raw_end;
                if !spans.iter().any(|known| known.range == span) {
                    spans.push(Span {
                        range: span,
                        source: text[start..end].to_owned(),
                        passage: "Story JavaScript".to_owned(),
                        speaker: None,
                        kind: UnitKind::Dialogue,
                        quote: None,
                        js_hex: true,
                        wiki_label: false,
                        implicit_target: None,
                    });
                }
            }
        }
    }
}

/// True when `raw_start..raw_end` is exactly a quoted JS literal's content: a
/// quote immediately before and the same quote immediately after.
fn is_literal_bounds(script: &str, raw_start: usize, raw_end: usize) -> bool {
    if raw_start == 0 || raw_end >= script.len() {
        return false;
    }
    let bytes = script.as_bytes();
    let quote = bytes[raw_start - 1];
    if !matches!(quote, b'\'' | b'"' | b'`') || bytes[raw_end] != quote {
        return false;
    }
    // An odd run of backslashes means the quote is escaped content, not a
    // delimiter.
    let mut slashes = 0;
    let mut at = raw_start - 1;
    while at > 0 && bytes[at - 1] == b'\\' {
        slashes += 1;
        at -= 1;
    }
    slashes % 2 == 0
}

/// The literal is an object key, not display text.
fn is_object_key(bytes: &[u8], end: usize) -> bool {
    let mut cursor = end + 1;
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    bytes.get(cursor) == Some(&b':')
}

fn scan_js_markup(
    script: &str,
    text: &str,
    map: &[(usize, usize)],
    base: usize,
    open: &Regex,
    close: &Regex,
    spans: &mut Vec<Span>,
) {
    let mut cursor = 0;
    while let Some(tag) = open.find_at(text, cursor) {
        let Some(end) = close.find_at(text, tag.end()) else {
            return;
        };
        let inner = &text[tag.end()..end.start()];
        let trimmed = inner.trim();
        if !trimmed.is_empty() && trimmed.chars().any(char::is_alphabetic) {
            let lead = inner.len() - inner.trim_start().len();
            let trail = inner.len() - inner.trim_end().len();
            let first = tag.end() + lead;
            let last = end.start() - trail;
            let (raw_start, _) = map[first];
            let (raw_last, raw_len) = map[last - 1];
            let raw_end = raw_last + raw_len;
            let raw = &script[raw_start..raw_end];
            // Markup split across two concatenated literals would put a quote in
            // the middle of the range; the game escapes those inside one string.
            if raw.contains(['\'', '"']) {
                cursor = end.end();
                continue;
            }
            let span = base + raw_start..base + raw_end;
            if !spans.iter().any(|known| known.range == span) {
                spans.push(Span {
                    range: span,
                    source: decode_html_entities(trimmed).into_owned(),
                    passage: "Story JavaScript".to_owned(),
                    speaker: None,
                    kind: UnitKind::Choice,
                    quote: None,
                    js_hex: true,
                    wiki_label: false,
                    implicit_target: None,
                });
            }
        }
        cursor = end.end();
    }
}

/// Decode a JS string literal while remembering the raw byte span of each byte.
fn decode_js_literal(raw: &str) -> (String, Vec<(usize, usize)>) {
    let bytes = raw.as_bytes();
    let mut text = String::with_capacity(raw.len());
    let mut map = Vec::with_capacity(raw.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        let (ch, len) = if bytes[cursor] == b'\\' && cursor + 1 < bytes.len() {
            let escape = bytes[cursor + 1];
            let simple = match escape {
                b'n' => Some('\n'),
                b'r' => Some('\r'),
                b't' => Some('\t'),
                b'b' => Some('\u{8}'),
                b'f' => Some('\u{c}'),
                b'v' => Some('\u{b}'),
                b'0' => Some('\0'),
                b'\\' => Some('\\'),
                b'\'' => Some('\''),
                b'"' => Some('"'),
                b'/' => Some('/'),
                _ => None,
            };
            if let Some(ch) = simple {
                (ch, 2)
            } else if escape == b'x' && cursor + 3 < bytes.len() {
                match (hex_value(bytes[cursor + 2]), hex_value(bytes[cursor + 3])) {
                    (Some(high), Some(low)) => (((high << 4 | low) as u8) as char, 4),
                    _ => ('x', 2),
                }
            } else if escape == b'u' && cursor + 5 < bytes.len() {
                let value = match (
                    hex_value(bytes[cursor + 2]),
                    hex_value(bytes[cursor + 3]),
                    hex_value(bytes[cursor + 4]),
                    hex_value(bytes[cursor + 5]),
                ) {
                    (Some(a), Some(b), Some(c), Some(d)) => {
                        Some((a << 12 | b << 8 | c << 4 | d) as u16)
                    }
                    _ => None,
                };
                match value {
                    Some(high) if (0xd800..0xdc00).contains(&high) => {
                        let low = if bytes.get(cursor + 6) == Some(&b'\\')
                            && bytes.get(cursor + 7) == Some(&b'u')
                            && cursor + 11 < bytes.len()
                        {
                            match (
                                hex_value(bytes[cursor + 8]),
                                hex_value(bytes[cursor + 9]),
                                hex_value(bytes[cursor + 10]),
                                hex_value(bytes[cursor + 11]),
                            ) {
                                (Some(a), Some(b), Some(c), Some(d)) => {
                                    Some((a << 12 | b << 8 | c << 4 | d) as u16)
                                }
                                _ => None,
                            }
                            .filter(|low| (0xdc00..0xe000).contains(low))
                        } else {
                            None
                        };
                        match low.and_then(|low| char::from_u32(
                            0x10000 + (((high - 0xd800) as u32) << 10) + (low - 0xdc00) as u32,
                        )) {
                            Some(ch) => (ch, 12),
                            None => ('\u{fffd}', 6),
                        }
                    }
                    Some(value) => (char::from_u32(value as u32).unwrap_or('\u{fffd}'), 6),
                    None => ('u', 2),
                }
            } else {
                (escape as char, 2)
            }
        } else {
            let ch = raw[cursor..].chars().next().unwrap_or('\u{fffd}');
            (ch, ch.len_utf8())
        };
        text.push(ch);
        for _ in 0..ch.len_utf8() {
            map.push((cursor, len));
        }
        cursor += len;
    }
    (text, map)
}

fn hex_value(byte: u8) -> Option<u32> {
    match byte {
        b'0'..=b'9' => Some((byte - b'0') as u32),
        b'a'..=b'f' => Some((byte - b'a' + 10) as u32),
        b'A'..=b'F' => Some((byte - b'A' + 10) as u32),
        _ => None,
    }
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
    /// Inner text of i18n spans found inside string literals (`<<set>>` objects,
    /// `<<run>>` wiki strings, `<<script>>` blocks). Emitted after the scan so a
    /// recognised macro keeps its own unit kind for the same text.
    deferred: Vec<(Range<usize>, u8)>,
    /// Literals already emitted through `assigned`, so repeated references to the
    /// same variable do not create duplicate units.
    resolved: Vec<Range<usize>>,
    /// Absolute ranges already emitted, so overlapping passes stay O(1).
    seen: HashSet<(usize, usize)>,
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
                        let block_end = raw_close
                            .find_iter(&text[end + 2..])
                            .find(|m| m.as_str().starts_with("<<"))
                            .map_or(range.end, |m| end + 2 + m.end());
                        // Dialogs are built from JS strings; the i18n spans in
                        // them are still display text.
                        if quote.is_none() {
                            self.i18n_literals(end + 2..block_end);
                        }
                        block_end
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
                        let block_end = raw_close
                            .captures_iter(&text[end + 1..])
                            .find(|m| {
                                m.get(1)
                                    .is_some_and(|m| m.as_str().eq_ignore_ascii_case(name))
                            })
                            .map_or(range.end, |m| end + 1 + m.get(0).unwrap().end());
                        if quote.is_none() && name.eq_ignore_ascii_case("script") {
                            self.i18n_literals(end + 1..block_end);
                        }
                        block_end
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
            self.set_assignment(range.clone());
            // Item names, button labels and trivia entries live in object and
            // array literals, which no assignment tracker sees.
            self.i18n_literals(range);
            return;
        }
        // `<<run _options.push(' …')>>` parks wiki markup in a JS string that
        // the game renders later; the i18n spans inside are the display text.
        if name.eq_ignore_ascii_case("run") {
            self.i18n_literals(range.clone());
            self.translate_key_literals(range);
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
            "collapsiblePanel" | "collapsiblePanel2" | "collapsiblePanel3" => UnitKind::Title,
            "link" | "button" | "linkappend" | "linkprepend" | "linkreplace" | "mcci" | "ci"
            | "lrs" | "mclrs" | "mLink" | "locationButton" => UnitKind::Choice,
            _ => return,
        };
        let mut args = self.text[range.clone()].trim();
        let named_speaker = matches!(name, "npcLine" | "maleLine" | "femaleLine");
        // These macros speak as the player character. Tagging them lets the
        // gender/particle guidance use the right voice for short choice lines,
        // which otherwise get guessed (often with a female ค่ะ).
        let mut speaker = matches!(name, "mcLine" | "mcThinking" | "mcci" | "mclrs")
            .then(|| "MC".to_string());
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
            let first_span = self.spans.len();
            self.resolve_arg(start..args_end, kind, false);
            for span in &mut self.spans[first_span..] {
                span.speaker = speaker.clone();
            }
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
        for (literal, quote) in std::mem::take(&mut self.deferred) {
            self.scan(literal, UnitKind::Dialogue, Some(quote));
        }
    }

    /// Register the text inside i18n markup held in string literals. Game code
    /// keeps display strings in `<<set>>` objects, `<<run>>` wiki strings and
    /// `<<script>>` dialogs, so the enclosing macro is the only pointer to them.
    fn i18n_literals(&mut self, range: Range<usize>) {
        let bytes = self.text.as_bytes();
        let mut cursor = range.start;
        while cursor < range.end {
            match bytes[cursor] {
                quote @ (b'"' | b'\'') => {
                    let Some(end) = quote_end(bytes, cursor, range.end, quote) else {
                        return;
                    };
                    self.i18n_spans(cursor + 1..end, quote);
                    cursor = end + 1;
                }
                _ => cursor += 1,
            }
        }
    }

    /// Go straight to the `data-i18n-key` span inside one literal. The literal
    /// may be wiki markup (`<<npcLine "…">>`), which the quote-aware scanner
    /// would otherwise skip as code.
    fn i18n_spans(&mut self, range: Range<usize>, quote: u8) {
        static CLOSE: OnceLock<Regex> = OnceLock::new();
        let close = CLOSE.get_or_init(|| Regex::new(r"(?i)</span\s*>").unwrap());
        let text = self.text;
        let mut cursor = range.start;
        while cursor < range.end {
            let Some(open) = text[cursor..range.end].find("<span") else {
                return;
            };
            let open = cursor + open;
            let Some(tag_end) = quoted_end(text, open + 5, ">", false) else {
                return;
            };
            if !text[open..tag_end].contains("data-i18n-key") {
                cursor = tag_end + 1;
                continue;
            }
            let Some(close) = close.find_at(text, tag_end + 1) else {
                return;
            };
            if close.start() >= range.end {
                return;
            }
            self.deferred.push((tag_end + 1..close.start(), quote));
            cursor = close.end();
        }
    }

    /// `setup.translateKey("key", "fallback")` shows the fallback when the
    /// current locale has no entry. That literal is the visible text, so it is
    /// text even though it sits inside a `<<run>>` expression.
    fn translate_key_literals(&mut self, range: Range<usize>) {
        let text = self.text;
        let mut cursor = range.start;
        while let Some(found) = text[cursor..range.end].find("translateKey") {
            let mut arg = skip_whitespace(text, cursor + found + 12, range.end);
            if text.as_bytes().get(arg) != Some(&b'(') {
                cursor = arg;
                continue;
            }
            arg = skip_whitespace(text, arg + 1, range.end);
            let after_first = match text.as_bytes().get(arg).copied() {
                Some(quote @ (b'"' | b'\'')) => {
                    let Some(end) = quote_end(self.text.as_bytes(), arg, range.end, quote) else {
                        return;
                    };
                    end + 1
                }
                _ => skip_arg(text, arg, range.end),
            };
            arg = skip_whitespace(text, after_first, range.end);
            if text.as_bytes().get(arg) != Some(&b',') {
                cursor = arg;
                continue;
            }
            arg = skip_whitespace(text, arg + 1, range.end);
            let Some(quote @ (b'"' | b'\'')) = text.as_bytes().get(arg).copied() else {
                cursor = arg;
                continue;
            };
            let Some(end) = quote_end(self.text.as_bytes(), arg, range.end, quote) else {
                return;
            };
            self.scan(arg + 1..end, UnitKind::Message, Some(quote));
            cursor = end + 1;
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
        let range = self.base + self.offsets[start]..self.base + self.offsets[end];
        if !self.seen.insert((range.start, range.end)) {
            return;
        }
        self.spans.push(Span {
            range,
            source,
            passage: self.name.to_owned(),
            speaker: None,
            kind,
            quote,
            js_hex: false,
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
