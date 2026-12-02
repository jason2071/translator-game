//! Control-code protection for RPGMaker text.
//!
//! RPGMaker escape codes (`\C[2]`, `\N[1]`, `\V[7]`, `\.`, `\!`, `\\`, `\FS[24]`
//! …) must survive an AI round-trip byte-for-byte. We [`mask`] them to stable
//! sentinels `⟦0⟧ ⟦1⟧ …` before sending text to a model, instruct the model to
//! keep the sentinels verbatim, then [`restore`] the originals. If a sentinel
//! comes back missing or mangled, restore reports it so the caller can flag the
//! unit instead of silently corrupting the game text.

const OPEN: char = '\u{27E6}'; // ⟦
const CLOSE: char = '\u{27E7}'; // ⟧

/// A masked string plus the ordered list of original control-code tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Masked {
    pub text: String,
    pub tokens: Vec<String>,
}

impl Masked {
    /// No control codes were present.
    pub fn is_plain(&self) -> bool {
        self.tokens.is_empty()
    }
}

/// Replace every RPGMaker control code with a `⟦k⟧` sentinel.
pub fn mask(input: &str) -> Masked {
    mask_inner(input, false, false)
}

/// RPGMaker **MV/MZ** masking: the default [`mask`] grammar (`\Word[n]` escapes and
/// `%N` params) **plus** VisuMZ/Yanfly angle-bracket text codes (`<Show Switch: 24>`,
/// `<center>`, `<Choice Width: 320>`, font tags `<Cinzel-VariableFont_wght>`, …) and
/// bare braces used by DKTools Localization tags (`{dialogue key}`).
/// The stock `mask` leaves `<…>` as prose, so a model would translate the words
/// inside a tag; masking them keeps plugin markup byte-identical across the round-trip.
pub fn mask_mvmz(input: &str) -> Masked {
    mask_inner(input, true, false)
}

/// Push one masked token: record the original span and emit its `⟦idx⟧` sentinel.
fn push_token(text: &mut String, tokens: &mut Vec<String>, token: &str) {
    let idx = tokens.len();
    tokens.push(token.to_string());
    text.push(OPEN);
    text.push_str(&idx.to_string());
    text.push(CLOSE);
}

/// Shared masking scan. `mask_angle` additionally masks VisuMZ `<…>` text codes
/// (see [`vmz_angle_len`]) — used by [`mask_mvmz`] and off for the default [`mask`].
fn mask_inner(input: &str, mask_angle: bool, lookup_tags: bool) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        // Dictionary values may reference another DKTools key. Unlike the
        // legacy data-file prose inside braces, these references are immutable.
        if lookup_tags && bytes[i] == b'{' {
            if let Some(end) = input[i..].find('}') {
                let tag = &input[i..i + end + 1];
                if !tag.contains(['\n', '\r']) {
                    push_token(&mut text, &mut tokens, tag);
                    i += tag.len();
                    continue;
                }
            }
        }
        if bytes[i] == b'\\' {
            if let Some(len) = code_len(&input[i..]) {
                push_token(&mut text, &mut tokens, &input[i..i + len]);
                i += len;
                continue;
            }
        }
        // VisuMZ/Yanfly angle-bracket text codes (`<center>`, `<Show Switch: 24>`, …).
        // Only for engines that opt in (RPGMaker MV/MZ); the stock grammar treats
        // `<…>` as prose.
        if mask_angle && bytes[i] == b'<' {
            if let Some(len) = vmz_angle_len(&input[i..]) {
                push_token(&mut text, &mut tokens, &input[i..i + len]);
                i += len;
                continue;
            }
        }
        // MPP_ChoiceEX conditional-choice markers `en(…)` / `if(…)` (MV/MZ only).
        // At a word boundary so `en(`/`if(` inside a word never matches; see
        // [`mpp_cond_len`].
        if mask_angle
            && (bytes[i] == b'e' || bytes[i] == b'i')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            if let Some(len) = mpp_cond_len(&input[i..]) {
                push_token(&mut text, &mut tokens, &input[i..i + len]);
                i += len;
                continue;
            }
        }
        // Lust Share House's RCSV scenario data uses `{%}` as a runtime name
        // placeholder. It looks like ordinary punctuation, but the game expects the
        // closing brace exactly; leaving it visible lets a model return `{%` and
        // prints that broken token in-game.
        if mask_angle && input[i..].starts_with("{%}") {
            push_token(&mut text, &mut tokens, "{%}");
            i += 3;
            continue;
        }
        // DKTools Localization resolves every `{key}` span at runtime. Its regex
        // requires both delimiters, but translation models commonly retain the
        // opening `{` and drop the closing `}`. Mask each bare delimiter so the
        // prose inside remains translatable while restore/codes_match guarantee
        // that every brace survives. Escaped RPGMaker `\{` / `\}` codes were
        // already consumed by code_len above and never reach this branch.
        if mask_angle && (bytes[i] == b'{' || bytes[i] == b'}') {
            push_token(&mut text, &mut tokens, &input[i..i + 1]);
            i += 1;
            continue;
        }
        // RPGMaker message parameters `%1`, `%2`, … — printf-style substitutions
        // in System terms and skill/state messages (e.g. "%1 gained %2 %3!"). Mask
        // so a model can't drop or renumber them; a bare `%` (as in "50% off") is
        // left alone.
        if bytes[i] == b'%' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let mut j = i + 1;
            while j < input.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            push_token(&mut text, &mut tokens, &input[i..j]);
            i = j;
            continue;
        }
        // Not a control code: copy one UTF-8 char.
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Mask using the code grammar of the given engine, sharing [`restore`].
pub fn mask_for(engine_id: &str, input: &str) -> Masked {
    match engine_id {
        "rpgmaker-dktools" => mask_inner(input, true, true),
        "renpy" => mask_renpy(input),
        // KiriKiri shares TyranoScript's KAG tag syntax, so it masks the same way.
        "tyrano" | "kirikiri" => mask_tyrano(input),
        "godot" => mask_godot(input),
        "twine-sugarcube" => mask_twine(input),
        // GameCreator locale values use HTML spans plus the same placeholder
        // shapes as other JavaScript runtimes. Its U+0005 command payloads are
        // masked whole so a manual unit can never translate their internals.
        "gamecreator" => mask_gamecreator(input),
        // Lucky Live uses JavaScript template literals in its UI dictionary.
        // `${...}` is executable interpolation, so hide the whole expression rather
        // than only its `{...}` suffix before sending the surrounding prose to AI.
        "luckylive" => mask_luckylive(input),
        // Rebirth Pub's LocalizeData tables carry Text Animator/TMPro angle tags,
        // `{0}` placeholders, and `[Squelch- …]` sound-cue bracket groups.
        "rebirth" => mask_rebirth(input),
        // Forger `.acod` uses HTML-ish angle tags plus `{}`/`[]`/`%` placeholders.
        "forger-acod" => mask_forger(input),
        // AC Origins aclocexport text: angle tags + `[…]` audio cues only.
        "ac-loctext" => mask_ac_loctext(input),
        // XUnity.AutoTranslator files carry whatever markup the hooked game used —
        // in practice Unity rich text (`<color=#fff>`, `<b>`), XUnity's own `\n`
        // line-break escape and its `{{A}}` substitution parameters.
        "xunity" => mask_xunity(input),
        // RPGMaker MV/MZ (and Hendrix, which is MV/MZ underneath): stock `\Word[n]`
        // + `%N` masking plus VisuMZ/Yanfly `<…>` text codes (`<Show Switch: 24>`,
        // `<center>`, font tags) — else a model translates the words inside a tag.
        "rpgmaker-mvmz" | "rpgmaker-hendrix" => mask_mvmz(input),
        _ => mask(input),
    }
}

fn mask_twine(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens = Vec::new();
    let mut cursor = 0;
    for variable in super::twine::variables(input) {
        text.push_str(&input[cursor..variable.start()]);
        push_token(&mut text, &mut tokens, variable.as_str());
        cursor = variable.end();
    }
    text.push_str(&input[cursor..]);
    Masked { text, tokens }
}

/// Strip every engine control code from `s`, leaving only the prose — [`mask_for`]
/// then drop the `⟦n⟧` sentinels (and any doubled spaces they leave behind). Unlike
/// masking, this is one-way: it is for feeding *readable* text to a model that only
/// needs the meaning (glossary mining, a context brief), never for a round-trip.
pub fn strip_codes(engine_id: &str, s: &str) -> String {
    let masked = mask_for(engine_id, s);
    let mut out = String::with_capacity(masked.text.len());
    let mut chars = masked.text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == OPEN {
            // Consume the sentinel's digits and its closing `⟧`.
            for c2 in chars.by_ref() {
                if c2 == CLOSE {
                    break;
                }
            }
            // Collapse the gap so "a ⟦0⟧ b" doesn't become "a  b" (two spaces).
            if out.ends_with(' ') {
                while chars.peek() == Some(&' ') {
                    chars.next();
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Replace the CJK bracket punctuation the bundled Thai font can't render — corner
/// `「」『』`, lenticular `【】`, tortoise `〔〕`, angle `〈〉《》`, and full-width
/// parens `（）` — with ASCII parentheses `( )`. A translation into a non-CJK script
/// otherwise shows these as "tofu" boxes. Parentheses are chosen because they're safe
/// in every engine (unlike `[ ]`, which Ren'Py reads as variable interpolation, or
/// `{ }`, a TMPro/Ren'Py tag). Openers → `(`, closers → `)`; all other characters are
/// left untouched. Only apply for a non-CJK target — a CJK target keeps these.
pub fn normalize_cjk_brackets(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '「' | '『' | '【' | '〔' | '〈' | '《' | '（' => '(',
            '」' | '』' | '】' | '〕' | '〉' | '》' | '）' => ')',
            other => other,
        })
        .collect()
}

/// Abbreviate a standalone Thai month or weekday name to its conventional short form
/// (มกราคม → ม.ค., วันอาทิตย์ → อา.). Date labels in game UIs sit in fixed-width boxes
/// drawn for short CJK/Latin tokens, so a full Thai month/day name (มกราคม is 7 glyphs)
/// overflows or gets auto-shrunk. Only a translation that is *exactly* one date word
/// (after trimming) is shortened — a date inside a sentence is left alone, so prose reads
/// naturally. Thai target only (the caller gates on the language).
pub fn normalize_thai_dates(s: &str) -> String {
    let abbr = match s.trim() {
        // months
        "มกราคม" => "ม.ค.",
        "กุมภาพันธ์" => "ก.พ.",
        "มีนาคม" => "มี.ค.",
        "เมษายน" => "เม.ย.",
        "พฤษภาคม" => "พ.ค.",
        "มิถุนายน" => "มิ.ย.",
        "กรกฎาคม" => "ก.ค.",
        "สิงหาคม" => "ส.ค.",
        "กันยายน" => "ก.ย.",
        "ตุลาคม" => "ต.ค.",
        "พฤศจิกายน" => "พ.ย.",
        "ธันวาคม" => "ธ.ค.",
        // weekdays (with and without the วัน prefix)
        "วันอาทิตย์" | "อาทิตย์" => "อา.",
        "วันจันทร์" | "จันทร์" => "จ.",
        "วันอังคาร" | "อังคาร" => "อ.",
        "วันพุธ" | "พุธ" => "พ.",
        "วันพฤหัสบดี" | "พฤหัสบดี" | "วันพฤหัส" | "พฤหัส" => {
            "พฤ."
        }
        "วันศุกร์" | "ศุกร์" => "ศ.",
        "วันเสาร์" | "เสาร์" => "ส.",
        _ => return s.to_string(),
    };
    abbr.to_string()
}

/// Thai sentence-final politeness particles, longest first so `ครับผม` is matched
/// before `ครับ`. `นะ` is deliberately absent: it is not a politeness particle and
/// dropping only the trailing `คะ` turns `นะคะ` into a natural neutral `นะ`.
const THAI_PARTICLES: [&str; 8] = ["ครับผม", "ครับ", "ค่ะ", "คะ", "ขา", "จ้ะ", "จ้า", "ฮ่ะ"];

/// Strip Thai sentence-final politeness particles (ครับ / ค่ะ / คะ …) from a
/// translation. The Run prompt already bans them when the project's **Polite
/// particles** toggle is off, but a model — a small local one above all — still slips
/// one onto a stock phrase (`ยินดีต้อนรับสู่ร้านครับ`). Prompting can't guarantee this;
/// this pass can.
///
/// A particle is only removed at a **word boundary**: the run must end the string or
/// be followed by whitespace or punctuation. So `คะแนน` (score) and `จ้าละหวั่น` keep
/// their syllables — the particle there is followed by another Thai letter. Whitespace
/// left behind by a removal is collapsed, and a space before punctuation is dropped.
///
/// A particle directly after the bare vowel `เ` is **kept**: it is the final syllable
/// of a real word, never politeness — `เจ้า` (พระเจ้า "god", the archaic pronoun,
/// ข้าพเจ้า) ends in `จ้า` and `เขา` (him/they) in `ขา`, and no Thai word ends in a
/// bare `เ`. Stripping there cut `God` to `พระเ` on a real project. Thai target only
/// (the caller gates on the language).
pub fn strip_thai_particles(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < s.len() {
        let mut matched = None;
        for p in THAI_PARTICLES {
            if s[i..].starts_with(p) {
                let after = i + p.len();
                // Word boundary: end of string, or a non-Thai-letter next.
                let boundary = match s[after..].chars().next() {
                    None => true,
                    Some(c) => !is_thai_letter(c),
                };
                // Must follow something — a line that *is* only a particle keeps it
                // rather than becoming empty.
                let has_prefix = !out.trim().is_empty();
                // And must not complete a word after the bare vowel `เ` (เจ้า/เขา).
                let after_e = s[..i].chars().next_back() == Some('เ');
                if boundary && has_prefix && !after_e {
                    matched = Some(p.len());
                }
                break; // longest-first: the first prefix hit is the only candidate
            }
        }
        if let Some(len) = matched {
            i += len;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
        let _ = b;
    }
    tidy_spaces(&out)
}

/// A Thai letter (consonants, vowels, tone marks) — the script block minus digits
/// and the currency/repetition symbols, which do end a word.
fn is_thai_letter(c: char) -> bool {
    matches!(c, '\u{0e01}'..='\u{0e4e}')
}

/// Collapse the double spaces and the ` ,` / ` .` a removal leaves behind, and trim.
fn tidy_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for c in s.chars() {
        if c == ' ' || c == '\u{00a0}' {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
            continue;
        }
        // Drop a space that ended up in front of closing punctuation.
        if prev_space
            && matches!(
                c,
                ',' | '.' | '!' | '?' | ':' | ';' | ')' | ']' | '}' | '"' | '\'' | '…'
            )
        {
            out.pop();
        }
        out.push(c);
        prev_space = false;
    }
    // Keep the line's own leading/trailing layout out of it: only trim spaces we
    // may have introduced at the very end.
    out.trim_end_matches(' ').to_string()
}

/// Replace Godot placeholders with `⟦k⟧` sentinels: BBCode `[tag]`, `String`
/// format braces `{0}`/`{name}`, printf `%s`/`%d`/`%.2f`/`%1$s`, and backslash
/// escapes (`\n`, `\t`, `\"`). Restores via the shared [`restore`].
pub fn mask_godot(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let b = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = match b[i] {
            b'[' => bracket_len(&input[i..], b'[', b']'),
            b'{' => bracket_len(&input[i..], b'{', b'}'),
            b'%' => printf_len(&input[i..]),
            b'\\' if i + 1 < input.len() => {
                Some(1 + input[i + 1..].chars().next().unwrap().len_utf8())
            }
            _ => None,
        };
        if let Some(len) = len {
            let idx = tokens.len();
            tokens.push(input[i..i + len].to_string());
            text.push(OPEN);
            text.push_str(&idx.to_string());
            text.push(CLOSE);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Mask GameCreator localization markup. Runtime labels use HTML-like `<span>`
/// tags and ordinary `{}` / `[]` / printf placeholders; `\u{0005}…\u{0005}` wraps
/// serialized command data, which must remain byte-for-byte unchanged.
pub fn mask_gamecreator(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = match bytes[i] {
            0x05 => input[i + 1..].find('\u{0005}').map(|end| end + 2),
            b'<' => angle_tag_len(&input[i..]),
            b'{' => bracket_len(&input[i..], b'{', b'}'),
            b'[' => bracket_len(&input[i..], b'[', b']'),
            b'%' => printf_len(&input[i..]),
            _ => None,
        };
        if let Some(len) = len {
            push_token(&mut text, &mut tokens, &input[i..i + len]);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Replace Rebirth Pub localization markup with `⟦k⟧` sentinels: Text Animator /
/// TMPro angle tags (`<shake>`, `</size>`, `<interval=0.5>`, `<param=PlayerName>`,
/// `<color=#fff>`, and the game's `<?customFunction=N>` events), `{0}`-style format
/// placeholders plus the `{size}…{/size}` pseudo-tags, the `[Squelch- …]` sound-cue
/// bracket groups (which may span lines and carry tags inside), and the literal
/// `\n` escape one entry carries. Restores via the shared [`restore`].
pub fn mask_rebirth(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = match bytes[i] {
            b'<' => rebirth_angle_len(&input[i..]),
            b'{' => bracket_len(&input[i..], b'{', b'}'),
            b'[' => rebirth_bracket_len(&input[i..]),
            // A literal `\n` escape surviving into a decoded value — the game
            // treats it as a line break, not as text.
            b'\\' if matches!(bytes.get(i + 1), Some(b'n' | b'r' | b't')) => Some(2),
            _ => None,
        };
        if let Some(len) = len {
            push_token(&mut text, &mut tokens, &input[i..i + len]);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Byte length of a Rebirth `<…>` tag at `s[0] == '<'`: after an optional `/`
/// (closing tag) or `?` (the game's `<?customFunction=0>` events) there must be
/// an ASCII letter, then any bytes up to the first `>` **on the same line**.
/// Prose like `<3`, `5 < 10`, or `< 5` never matches.
fn rebirth_angle_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    debug_assert_eq!(b[0], b'<');
    let mut k = 1;
    if k < b.len() && (b[k] == b'/' || b[k] == b'?') {
        k += 1;
    }
    if k >= b.len() || !b[k].is_ascii_alphabetic() {
        return None;
    }
    while k < b.len() {
        match b[k] {
            b'>' => return Some(k + 1),
            b'\n' | b'\r' => return None,
            _ => k += 1,
        }
    }
    None
}

/// Byte length of a Rebirth `[…]` sound-cue group at `s[0] == '['`: the run to
/// the next `]`, which may span lines and carry `<…>` tags inside, but never
/// nests another `[`. None when unterminated or empty (`[]` is prose).
fn rebirth_bracket_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut k = 1;
    while k < b.len() {
        match b[k] {
            b']' => return if k > 1 { Some(k + 1) } else { None },
            b'[' => return None,
            _ => k += 1,
        }
    }
    None
}

/// Lucky Live's UI dictionary is JavaScript, including template values such as
/// `Week ${week}` and `$${paid} / $${total}`. Preserve each interpolation exactly;
/// changing it would turn a translated label into invalid JavaScript or lose live
/// values at runtime. Other runtime markup follows GameCreator's established rules.
pub fn mask_luckylive(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = if input[i..].starts_with("${") {
            js_interpolation_len(&input[i..])
        } else {
            match bytes[i] {
                0x05 => input[i + 1..].find('\u{0005}').map(|end| end + 2),
                b'<' => angle_tag_len(&input[i..]),
                b'{' => bracket_len(&input[i..], b'{', b'}'),
                b'[' => bracket_len(&input[i..], b'[', b']'),
                b'%' => printf_len(&input[i..]),
                _ => None,
            }
        };
        if let Some(len) = len {
            push_token(&mut text, &mut tokens, &input[i..i + len]);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}
fn js_interpolation_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if !s.starts_with("${") {
        return None;
    }
    let mut depth = 1usize;
    let mut at = 2;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'{' => {
                depth += 1;
                at += 1;
            }
            b'}' => {
                depth -= 1;
                at += 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => at += s[at..].chars().next()?.len_utf8(),
        }
    }
    None
}

/// Byte length of a `[...]`/`{...}` code at the start of `s`, or None if it is
/// empty (`[]`), nests another opener, or is unterminated.
fn bracket_len(s: &str, open: u8, close: u8) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            c if c == open => return None, // nested opener — leave as text
            c if c == close => return if i > 1 { Some(i + 1) } else { None },
            _ => i += 1,
        }
    }
    None // unterminated
}

/// Byte length of a printf-style conversion at the start of `s` (`s[0] == '%'`),
/// e.g. `%s`, `%d`, `%03d`, `%.2f`, `%1$s`, `%%`. None if `%` isn't followed by a
/// valid conversion (so a bare `50%` is left as text).
fn printf_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    debug_assert_eq!(b[0], b'%');
    let mut i = 1;
    // Literal `%%`.
    if i < b.len() && b[i] == b'%' {
        return Some(2);
    }
    // Optional argument index `n$`.
    let mut j = i;
    while j < b.len() && b[j].is_ascii_digit() {
        j += 1;
    }
    if j < b.len() && b[j] == b'$' && j > i {
        i = j + 1;
    }
    // Flags, width, precision. The space flag (`% d`) is intentionally excluded:
    // game/localization text uses "50% off" far more than a space-flagged
    // conversion, and masking "% o" would split the following word.
    while i < b.len() && matches!(b[i], b'-' | b'+' | b'0' | b'#') {
        i += 1;
    }
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    // Conversion letter.
    if i < b.len()
        && matches!(
            b[i],
            b's' | b'd' | b'i' | b'f' | b'g' | b'e' | b'E' | b'x' | b'X' | b'o' | b'c'
        )
    {
        Some(i + 1)
    } else {
        None
    }
}

/// Replace Forger `.acod` inline markup with `⟦k⟧` sentinels: HTML-ish angle tags
/// (`<font …>`, `</font>`, `<br/>`, `<style …>`, `<i>`, `<img …/>`, and the
/// malformed variants human translators leave behind), `{variable}` runtime
/// substitutions, `[bracket]` tokens, and printf `%s`/`%d`. Restores via the
/// shared [`restore`]. `{}`/`[]`/`%` reuse the Godot helpers.
pub fn mask_forger(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let b = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = match b[i] {
            b'<' => angle_tag_len(&input[i..]),
            b'{' => bracket_len(&input[i..], b'{', b'}'),
            b'[' => bracket_len(&input[i..], b'[', b']'),
            b'%' => printf_len(&input[i..]),
            _ => None,
        };
        if let Some(len) = len {
            let idx = tokens.len();
            tokens.push(input[i..i + len].to_string());
            text.push(OPEN);
            text.push_str(&idx.to_string());
            text.push(CLOSE);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Replace AC Origins `aclocexport` markup with `⟦k⟧` sentinels: HTML-ish angle
/// tags (`<i>`, `</i>`, `<b>`, `<LF>`, `<CR>`, shape-based via [`angle_tag_len`])
/// and `[…]` performance/audio cues (`[beat]`, `[&breath]`, `[/&laughs]`). Unlike
/// [`mask_forger`], **`{…}` and `%` are left as text**: in this format `{…}` wraps
/// a whole *translatable* line (e.g. `{I am looking to hire a <i>misthios</i>.}`),
/// not a runtime variable, and `%` is only ever prose (no printf conversions).
/// Restores via the shared [`restore`].
pub fn mask_ac_loctext(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let b = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = match b[i] {
            b'<' => angle_tag_len(&input[i..]),
            b'[' => bracket_len(&input[i..], b'[', b']'),
            _ => None,
        };
        if let Some(len) = len {
            let idx = tokens.len();
            tokens.push(input[i..i + len].to_string());
            text.push(OPEN);
            text.push_str(&idx.to_string());
            text.push(CLOSE);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Replace XUnity.AutoTranslator markup with `⟦k⟧` sentinels: Unity rich-text tags
/// (`<b>`, `<color=#ff0000>`, `<size=32>`, `</color>` — shape-based via
/// [`vmz_angle_len`], which allows the `=`/`#`/digits those carry), XUnity's `\n`
/// line-break escape, and `{{A}}` substitution parameters (from `_Substitutions.txt`
/// — the game text they stand for must come back unchanged or the entry stops
/// matching). Restores via the shared [`restore`].
pub fn mask_xunity(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let b = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = match b[i] {
            b'<' => vmz_angle_len(&input[i..]),
            // `{{A}}` — a substitution placeholder, never prose.
            b'{' if input[i..].starts_with("{{") => input[i..].find("}}").map(|end| end + 2),
            // The two-character `\n` escape XUnity writes for a line break (and the
            // `\r`/`\t` it accepts), not a backslash followed by prose.
            b'\\' if matches!(b.get(i + 1), Some(b'n' | b'r' | b't')) => Some(2),
            _ => None,
        };
        if let Some(len) = len {
            push_token(&mut text, &mut tokens, &input[i..i + len]);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Byte length of an HTML-ish `<…>` tag at the start of `s` (`s[0] == '<'`),
/// honoring quoted attribute values that may contain `>`. Recognises a tag by its
/// *shape* rather than a fixed name list (real `.acod` files use tags like `<LF>`,
/// `<font …>`, `<br/>`, `<img …/>` — an open vocabulary): after an optional `/` and
/// spaces there must be an alphabetic name, and the run up to `>` must be either a
/// bare token (`<LF>`, `<i>`, `<br/>`) or carry `=` attributes (`<font face='X'>`).
/// Returns None for a stray `<`, an emoticon `<3`, `5 < 10`, or prose with bare
/// words and no `=` (`<low then flee>` stays visible to the model), or an
/// unterminated tag.
/// Length in bytes of a VisuMZ/Yanfly angle-bracket text code starting at
/// `s[0] == '<'`, or None. Grammar: `<` + optional `/` + an **ASCII letter**, then
/// any bytes up to and including the first `>` **on the same line**. A letter is
/// required immediately after `<`(`/`), so prose like `<3`, `< 5`, `3 < 5`, `>_<` is
/// *not* a code. Deliberately broader than [`angle_tag_len`]: VisuMZ codes carry
/// spaces / colons / commas / dots (`<Show Switch: 24>`, `<Scale: .5, .5>`) that the
/// HTML-attribute grammar rejects as prose.
fn vmz_angle_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    debug_assert_eq!(b[0], b'<');
    let mut k = 1;
    if k < b.len() && b[k] == b'/' {
        k += 1;
    }
    // Require an alphabetic tag-name start (rejects `<3`, `< 5`, `<=`).
    if k >= b.len() || !b[k].is_ascii_alphabetic() {
        return None;
    }
    // Consume to the first `>`; a code never spans a line break.
    while k < b.len() {
        match b[k] {
            b'>' => return Some(k + 1),
            b'\n' | b'\r' => return None,
            _ => k += 1,
        }
    }
    None
}

/// Length of an MPP_ChoiceEX conditional-choice marker at `s[0]`, or `None`.
///
/// The MPP_ChoiceEX plugin lets a choice label carry an inline switch/variable
/// condition that it strips before display: `if(cond)` shows the choice only
/// while `cond` holds, `en(cond)` enables (vs. greys-out) it (e.g.
/// `"Ban him en(v[2]>=70)"`). The condition is short JS (`v[2]>=40`, `s[1]`,
/// `!s[2]`) with no nested `(`. Unmasked, a model translates or drops the
/// keyword, so the plugin can't find the marker and the raw `(v[2]>=40)` leaks
/// into the on-screen choice. We mask the whole `kw(cond)` span so it round-trips
/// verbatim. The caller guarantees a word boundary before `s` so `en(`/`if(`
/// inside a word (`hidden(`, `sniff(`) isn't matched.
fn mpp_cond_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if !(s.starts_with("en(") || s.starts_with("if(")) {
        return None;
    }
    // Consume to the first `)`; a marker never spans a line break.
    let mut k = 3;
    while k < b.len() {
        match b[k] {
            b')' => return Some(k + 1),
            b'\n' | b'\r' => return None,
            _ => k += 1,
        }
    }
    None
}

fn angle_tag_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    debug_assert_eq!(b[0], b'<');
    let mut k = 1;
    if k < b.len() && b[k] == b'/' {
        k += 1;
    }
    while k < b.len() && b[k] == b' ' {
        k += 1;
    }
    // Require an alphabetic tag name.
    if k >= b.len() || !b[k].is_ascii_alphabetic() {
        return None;
    }
    while k < b.len() && b[k].is_ascii_alphanumeric() {
        k += 1;
    }
    // Scan to `>`, quote-aware, deciding tag vs prose: attributes (`=`) prove a
    // tag; bare words with no `=` before `>` mean it's prose, not markup.
    let mut i = k;
    let mut has_eq = false;
    let mut has_bare_word = false;
    while i < b.len() {
        match b[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                if i < b.len() {
                    i += 1; // closing quote
                }
            }
            b'>' => {
                return if has_eq || !has_bare_word {
                    Some(i + 1)
                } else {
                    None
                };
            }
            b'=' => {
                has_eq = true;
                i += 1;
            }
            c if c.is_ascii_alphanumeric() => {
                has_bare_word = true;
                i += 1;
            }
            _ => i += 1, // space, `/`, punctuation — neutral
        }
    }
    None // unterminated `<…`
}

/// Replace TyranoScript/KAG codes with `⟦k⟧` sentinels: `[tags]` (inline and
/// block, quote-aware so an attribute value may contain `]`) and backslash
/// escapes. Restores via the shared [`restore`].
pub fn mask_tyrano(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let b = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        let len = match b[i] {
            b'[' => tyrano_tag_len(&input[i..]),
            b'\\' if i + 1 < input.len() => {
                Some(1 + input[i + 1..].chars().next().unwrap().len_utf8())
            }
            _ => None,
        };
        if let Some(len) = len {
            let idx = tokens.len();
            tokens.push(input[i..i + len].to_string());
            text.push(OPEN);
            text.push_str(&idx.to_string());
            text.push(CLOSE);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Byte length of a `[...]` KAG tag at the start of `s`, honoring quoted
/// attribute values that may contain `]`. None if unterminated or it nests
/// another `[`.
fn tyrano_tag_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                if i < b.len() {
                    i += 1;
                }
            }
            b']' => return Some(i + 1),
            b'[' => return None,
            _ => i += 1,
        }
    }
    None
}

/// Replace Ren'Py runtime codes with `⟦k⟧` sentinels: `[interpolation]`, `{text
/// tags}`, and backslash escapes that affect the rendered text (`\n`, `\\`,
/// `\[`, ...). Escaped `[[` / `{{` are literal text and left alone.
///
/// `\'` and `\"` are deliberately different: they only quote a literal inside
/// the source file's surrounding string delimiter. They are not runtime codes and
/// a translated sentence often has no corresponding quote at all (notably Thai).
/// Show their character to the model without a sentinel; the Ren'Py `tl/` exporter
/// re-quotes the completed translation safely.
pub fn mask_renpy(input: &str) -> Masked {
    let mut text = String::with_capacity(input.len());
    let mut tokens: Vec<String> = Vec::new();
    let b = input.as_bytes();
    let mut i = 0;
    while i < input.len() {
        // Escaped `[[` / `{{` are literal text — copy both, never mask, and do
        // not re-enter masking on the second bracket.
        if (b[i] == b'[' || b[i] == b'{') && i + 1 < input.len() && b[i + 1] == b[i] {
            text.push(b[i] as char);
            text.push(b[i] as char);
            i += 2;
            continue;
        }
        let len = match b[i] {
            b'\\'
                if i + 1 < input.len()
                    && matches!(input[i + 1..].chars().next(), Some('\'' | '\"')) =>
            {
                // File-syntax quoting: turn `\'` / `\"` back into its visible
                // character before asking the model to translate. Requiring a
                // sentinel here rejected perfectly valid translations that omit a
                // quote altogether.
                let quote = input[i + 1..].chars().next().unwrap();
                text.push(quote);
                i += 1 + quote.len_utf8();
                continue;
            }
            b'\\' if i + 1 < input.len() => {
                // Backslash + the whole next char (handles multi-byte).
                Some(1 + input[i + 1..].chars().next().unwrap().len_utf8())
            }
            b'[' => renpy_bracket_len(&input[i..], b'[', b']'),
            // Python display templates use an empty format slot; it must survive
            // AI translation just like Ren'Py interpolation and text tags.
            b'{' if input[i..].starts_with("{}") => Some(2),
            b'{' => renpy_bracket_len(&input[i..], b'{', b'}'),
            _ => None,
        };
        if let Some(len) = len {
            let idx = tokens.len();
            tokens.push(input[i..i + len].to_string());
            text.push(OPEN);
            text.push_str(&idx.to_string());
            text.push(CLOSE);
            i += len;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        text.push(ch);
        i += ch.len_utf8();
    }
    Masked { text, tokens }
}

/// Byte length of a `[...]` / `{...}` code at the start of `s`, or None if it is
/// an escaped `[[` / `{{`, empty (`[]`), or unterminated. **Nesting is balanced**,
/// not rejected: Ren'Py interpolation legitimately nests an indexed lookup —
/// `[texts[click_count]]`, `[data[i][j]]` — where the inner `[...]` is part of the
/// Python expression, not a separate code. Masking the whole span as one token is
/// what keeps the AI from translating the variable name inside it (which then
/// crashes Ren'Py with `NameError`). A `{tag}` never nests a brace, so depth just
/// stays at 1 until its close.
fn renpy_bracket_len(s: &str, open: u8, close: u8) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() < 2 || b[1] == open {
        return None; // too short, or an escaped `[[` / `{{`
    }
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        if b[i] == open {
            depth += 1;
        } else if b[i] == close {
            depth -= 1;
            if depth == 0 {
                return if i > 1 { Some(i + 1) } else { None }; // reject empty `[]`
            }
        }
        i += 1;
    }
    None // unterminated
}

/// Length in bytes of a control-code token starting at `s[0] == '\\'`, or None.
///
/// Grammar: `\` + (ASCII letters)? + (`[` … `]`)? , or `\` + single punctuation.
fn code_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    debug_assert_eq!(b[0], b'\\');
    if b.len() < 2 {
        return None;
    }
    let mut i = 1;
    // Consume a run of ASCII letters (code name: C, N, V, FS, OC, …).
    let start_letters = i;
    while i < b.len() && b[i].is_ascii_alphabetic() {
        i += 1;
    }
    let had_letters = i > start_letters;
    // Optional bracketed argument.
    if i < b.len() && b[i] == b'[' {
        // consume through the matching ']'
        if let Some(close) = s[i..].find(']') {
            i += close + 1;
            return Some(i);
        }
        // Unclosed '[' — treat as not a code to avoid eating the rest.
        return if had_letters { Some(i) } else { None };
    }
    if had_letters {
        return Some(i);
    }
    // No letters: a single-punctuation escape like \. \! \\ \{ \} \> \< \^ \| \$
    let c = b[1];
    if c.is_ascii_punctuation() {
        Some(2)
    } else {
        None
    }
}

/// Do the control codes in `translated` match those in `source` exactly (same
/// multiset), under the given engine's code grammar?
///
/// [`restore`] only catches a *dropped* sentinel. It cannot catch codes the model
/// *added* — e.g. a weak local model that bleeds a neighbor line's `\c[…]` (shown
/// to it as unmasked context) into this unit's output. Such a translation restores
/// cleanly yet carries foreign codes that would corrupt the game text. Re-masking
/// the translation and comparing its token multiset to the source's rejects that:
/// a legitimate translation may reorder codes but never gains or loses one.
pub fn codes_match(engine_id: &str, source: &str, translated: &str) -> bool {
    let mut a = mask_for(engine_id, source).tokens;
    let mut b = mask_for(engine_id, translated).tokens;
    a.sort();
    b.sort();
    a == b
}

/// Error from [`restore`]: which sentinel indices went missing, plus the
/// best-effort text with whatever sentinels *were* found already substituted.
#[derive(Debug, Clone)]
pub struct RestoreError {
    pub missing: Vec<usize>,
    pub partial: String,
}

/// Put the original control codes back, replacing each `⟦k⟧`. Fails if any
/// token index is absent from `masked` (model dropped or altered a sentinel).
pub fn restore(masked: &str, tokens: &[String]) -> Result<String, RestoreError> {
    let mut out = masked.to_string();
    let mut missing = Vec::new();
    for (idx, token) in tokens.iter().enumerate() {
        let sentinel = format!("{OPEN}{idx}{CLOSE}");
        if out.contains(&sentinel) {
            out = out.replace(&sentinel, token);
        } else {
            missing.push(idx);
        }
    }
    if missing.is_empty() {
        Ok(out)
    } else {
        Err(RestoreError {
            missing,
            partial: out,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_unmask_is_identity() {
        let samples = [
            "Welcome, \\C[2]hero\\C[0]!",
            "You got \\V[7] \\G!",
            "Wait\\. Then continue\\!",
            "Name: \\N[1], HP \\FS[24]big\\FS[0]",
            "Path C:\\\\stuff and a \\{grow\\} \\} brace",
            "No codes here at all.",
            "",
        ];
        for s in samples {
            let m = mask(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn codes_are_hidden_from_the_model_text() {
        let m = mask("Hi \\C[2]there\\C[0]");
        assert_eq!(m.tokens, vec!["\\C[2]", "\\C[0]"]);
        assert_eq!(m.text, "Hi \u{27E6}0\u{27E7}there\u{27E6}1\u{27E7}");
        assert!(!m.text.contains('\\'));
    }

    #[test]
    fn masks_rpgmaker_message_params() {
        // "%1 %2 %3" printf-style substitutions must be masked and round-trip; a
        // bare '%' (as in "50% off") is left untouched.
        let m = mask("%1 was drained of %2 %3!");
        assert_eq!(m.tokens, vec!["%1", "%2", "%3"]);
        assert!(!m.text.contains('%'));
        assert_eq!(
            restore(&m.text, &m.tokens).unwrap(),
            "%1 was drained of %2 %3!"
        );

        assert!(
            mask("50% off today").is_plain(),
            "a bare % must not be masked"
        );
    }

    #[test]
    fn translation_may_reorder_sentinels() {
        // A real translation moves words (and thus sentinels) around; still fine
        // as long as every sentinel survives somewhere in the output.
        let m = mask("\\C[2]Fire\\C[0] burns");
        let translated = format!("เผา {}Fire{} ไหม้", "\u{27E6}0\u{27E7}", "\u{27E6}1\u{27E7}");
        let back = restore(&translated, &m.tokens).unwrap();
        assert_eq!(back, "เผา \\C[2]Fire\\C[0] ไหม้");
    }

    #[test]
    fn dropped_sentinel_is_reported() {
        let m = mask("\\C[2]Hi\\C[0]");
        // Model dropped ⟦1⟧.
        let bad = format!("{}Hi", "\u{27E6}0\u{27E7}");
        let err = restore(&bad, &m.tokens).unwrap_err();
        assert_eq!(err.missing, vec![1]);
    }

    #[test]
    fn codes_match_rejects_bled_neighbor_codes() {
        let eng = "rpgmaker-mvmz";
        // The reported failure: a source with no RPGMaker codes whose translation
        // picked up `\c[…]`/`\v[…]` bled from adjacent "Water Left"/"Stamina" lines.
        let src = "Used for watering crops. <br>";
        let bad = "ใช้สำหรับรดน้ำพืชผล <br>น้ำที่เหลือ: \\c[1]\\v[205]/16\\c[0] <br>\\c[10]-3\\c[0] \\c[1]Stamina\\c[0]";
        assert!(
            !codes_match(eng, src, bad),
            "foreign codes must be rejected"
        );

        // A clean translation of the same line keeps exactly its (zero) codes.
        assert!(codes_match(eng, src, "ใช้สำหรับรดน้ำพืชผล <br>"));

        // Reordering the real codes is fine; dropping or adding one is not.
        let coded = "\\C[2]Fire\\C[0] burns";
        assert!(codes_match(eng, coded, "เผา \\C[2]ไฟ\\C[0] ไหม้"));
        assert!(
            !codes_match(eng, coded, "เผา \\C[2]ไฟ ไหม้"),
            "dropped \\C[0]"
        );
        assert!(
            !codes_match(eng, coded, "เผา \\C[2]ไฟ\\C[0]\\C[0] ไหม้"),
            "extra \\C[0]"
        );
    }

    #[test]
    fn strip_codes_leaves_only_prose() {
        // Codes vanish; the prose stays; no doubled spaces where a code was.
        assert_eq!(
            strip_codes("rpgmaker-mvmz", "Hi \\C[2]hero\\C[0]!"),
            "Hi hero!"
        );
        assert_eq!(
            strip_codes("tyrano", "Into the woods.[l][r]"),
            "Into the woods."
        );
        // Ren'Py: interpolation + text tags stripped, the words between them kept.
        let s = strip_codes("renpy", "Say [player_name], {b}bold{/b} now.");
        assert!(
            s.contains("bold") && s.contains("now."),
            "prose kept: {s:?}"
        );
        assert!(!s.contains("player_name") && !s.contains("{b}"));
        assert!(!s.contains("  "), "no double spaces: {s:?}");
    }

    #[test]
    fn renpy_mask_unmask_is_identity() {
        let samples = [
            "Hello, [player_name]!",
            "This is {b}bold{/b} and {color=#ff0000}red{/color}.",
            "Line one\\nLine two",
            "Literal [[bracket]] and {{brace}} stay.",
            "Percent 50% off, no codes.",
            "[texts[click_count]]",
            "Score: [data[i][j]] pts",
            "",
        ];
        for s in samples {
            let m = mask_renpy(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn renpy_format_slot_is_required_during_translation() {
        let masked = mask_renpy("Visit {} in the morning.");
        assert_eq!(masked.tokens, vec!["{}"]);
        assert_eq!(
            restore("ไปพบ⟦0⟧ในตอนเช้า", &masked.tokens).unwrap(),
            "ไปพบ{}ในตอนเช้า"
        );
        assert!(restore("ไปพบในตอนเช้า", &masked.tokens).is_err());
        assert!(mask_renpy("Literal {{}} and []").is_plain());
    }

    #[test]
    fn renpy_quote_escapes_are_visible_text_not_required_codes() {
        // `\\'` / `\\\"` only make an apostrophe/quote legal inside the
        // source literal. They must not force a Thai translation to carry a
        // meaningless sentinel just because the English source has a contraction.
        let src = r#"Click [b]Skip[/b] if you don\'t want to solve it."#;
        let m = mask_renpy(src);
        assert_eq!(m.tokens, vec!["[b]", "[/b]"]);
        assert_eq!(m.text, "Click ⟦0⟧Skip⟦1⟧ if you don't want to solve it.");

        let translated = "กด ⟦0⟧ข้าม⟦1⟧ หากไม่ต้องการแก้ปริศนา";
        let restored = restore(translated, &m.tokens).expect("only real tags are required");
        assert_eq!(restored, "กด [b]ข้าม[/b] หากไม่ต้องการแก้ปริศนา");
        assert!(codes_match("renpy", src, &restored));

        let quoted = mask_renpy(r#"She said \"hello\"."#);
        assert!(quoted.is_plain());
        assert_eq!(quoted.text, "She said \"hello\".");
    }

    #[test]
    fn renpy_masks_nested_interpolation_whole() {
        // Nested indexed lookup is ONE code: the AI must never see (and translate)
        // the variable name `texts` inside it — that caused a `NameError` crash.
        let m = mask_renpy("[texts[click_count]]");
        assert_eq!(m.tokens, vec!["[texts[click_count]]"]);
        assert!(!m.is_plain() && !m.text.contains("texts"));
        // Two levels of indexing stay a single token, too.
        let m2 = mask_renpy("[data[i][j]]");
        assert_eq!(m2.tokens, vec!["[data[i][j]]"]);
        // Empty `[]` is not a code.
        assert!(mask_renpy("[]").is_plain());
    }

    #[test]
    fn renpy_codes_hidden_escaped_brackets_kept() {
        let m = mask_renpy("Hi [name], {i}ok{/i}, [[lit]]");
        // Interpolation and both tags are masked; the escaped `[[` is not.
        assert_eq!(m.tokens, vec!["[name]", "{i}", "{/i}"]);
        assert!(!m.text.contains("[name]"), "interpolation should be masked");
        assert!(m.text.contains("[[lit]]"), "escaped [[ must stay literal");
    }

    #[test]
    fn mask_for_dispatches_by_engine() {
        // RPGMaker grammar leaves Ren'Py brackets alone; Ren'Py grammar masks them.
        assert!(mask_for("rpgmaker-mvmz", "[name]").is_plain());
        assert!(!mask_for("renpy", "[name]").is_plain());
        // TyranoScript and KiriKiri mask `[l]`/`[r]` KAG tags.
        assert!(!mask_for("tyrano", "hi[l][r]").is_plain());
        assert!(!mask_for("kirikiri", "hi[l][r]").is_plain());
        // Godot masks format braces and printf conversions.
        assert!(!mask_for("godot", "Level {0}").is_plain());
        assert!(!mask_for("godot", "You have %d gold").is_plain());
        // GameCreator masks HTML spans and placeholders in its locale JSON.
        assert!(!mask_for("gamecreator", "<span>Level {0}</span>").is_plain());
        // Forger masks angle tags and `{}` variables.
        assert!(!mask_for("forger-acod", "<font face='X'>hi</font>").is_plain());
        assert!(!mask_for("forger-acod", "Hello {PlayerName}").is_plain());
        // ac-loctext masks angle tags and `[cue]`, but NOT `{}` (whole-line wrap)
        // or `%` (prose) — the opposite of Forger for those two.
        assert!(!mask_for("ac-loctext", "We're here in <i>peace</i>!").is_plain());
        assert!(!mask_for("ac-loctext", "[&scoff]Who is he?").is_plain());
        assert!(mask_for("ac-loctext", "{I am a misthios.} 50% sure").is_plain());
        let lucky = mask_for("luckylive", "Week ${week}");
        assert_eq!(lucky.tokens, vec!["${week}"]);
        assert_eq!(restore(&lucky.text, &lucky.tokens).unwrap(), "Week ${week}");
        let nested = mask_for("luckylive", "${e===1?`girl is`:`girls are`} unlocked");
        assert_eq!(nested.tokens, vec!["${e===1?`girl is`:`girls are`}"]);
        assert_eq!(
            restore(&nested.text, &nested.tokens).unwrap(),
            "${e===1?`girl is`:`girls are`} unlocked"
        );
    }

    #[test]
    fn ac_loctext_mask_unmask_is_identity() {
        let samples = [
            "You must choose, Quick!",
            "We're here in <i>peace</i>!",
            "I propose a trade. Help <i>us</i> get stronger.",
            "[&scoff]Who walks around with a name like the \"Monger\"?",
            "They say she's everywhere. [beat]But the hetaerae see <i>everything!</i>",
            "since 1860.<LF> <LF>One of their main challenges",
            "Bold <b>warning</b> and a [/&laughs] cue.",
            // `{…}` wraps a whole translatable line, `%` is prose — both stay visible.
            "{I am looking to hire a <i>misthios</i>.}",
            "Deal was 50% done, no printf here.",
            "No markup at all.",
            "",
        ];
        for s in samples {
            let m = mask_ac_loctext(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn ac_loctext_keeps_curly_and_percent_visible() {
        // The whole `{…}` sentence stays translatable (only the inner <i> masks);
        // `%` never masks. Contrast with Forger, which hides `{…}` and `%d`.
        let m = mask_ac_loctext("{Hire a <i>misthios</i>?} 100% ready [beat]");
        assert_eq!(m.tokens, vec!["<i>", "</i>", "[beat]"]);
        assert!(m.text.contains("{Hire a "), "curly wrap must stay visible");
        assert!(m.text.contains("100% ready"), "percent must stay visible");
    }

    #[test]
    fn rebirth_mask_unmask_is_identity() {
        let samples = [
            "<shake>Wow!!</shake> <interval=0.3><bounce>Teddy Bear!!!</bounce>",
            "<size=50>{size}Bear{/size}...!?!?</size>",
            "<param=PlayerName>....<interval=0.5>\nYou've had quite a troubled life...",
            "You can enter up to {0} characters.",
            "<shake>Am I...<interval=2> dead...? <interval=1><?customFunction=0>Really...?</shake>",
            "[Squelch- <interval=0.5>Squelch-] [Slop-]",
            "[Pound-! Pound-!\nPound-! Pound-!]",
            "Do you want to\ntake a picture with Teddy Bear?",
            "No markup here at all.",
            "",
        ];
        for s in samples {
            let m = mask_rebirth(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn rebirth_masks_tag_shapes_but_not_prose() {
        // Angle tags (incl. the `<?…>` event form) and braces all mask; the
        // bracket group masks WHOLE, swallowing its inner `<interval>` tag.
        let m = mask_rebirth("<wave>Yes</wave>, {0}! [Slop- <interval=0.5>Slop-]");
        assert_eq!(
            m.tokens,
            vec!["<wave>", "</wave>", "{0}", "[Slop- <interval=0.5>Slop-]"]
        );
        // Prose-shaped `<…>` stays visible and translatable.
        assert!(mask_rebirth("I <3 it, 5 < 10").is_plain());
        // An unterminated `[` must not eat the rest of the line: it stays
        // literal prose while the following tag still masks.
        let open = mask_rebirth("[Squelch- without a close <interval=1> stays");
        assert!(
            open.text.contains("[Squelch- without a close"),
            "left as prose"
        );
        assert_eq!(open.tokens, vec!["<interval=1>"]);
    }

    #[test]
    fn rebirth_codes_match_rejects_translated_markup() {
        let src = "<shake>Wow!!</shake> up to {0} characters.";
        let good = "<shake>ว้าว!!</shake> สูงสุด {0} ตัวอักษร";
        let bad = "ว้าว!! สูงสุด ตัวอักษร";
        assert!(codes_match("rebirth", src, good));
        assert!(!codes_match("rebirth", src, bad), "dropped codes");
    }

    #[test]
    fn forger_mask_unmask_is_identity() {
        let samples = [
            "<font face='DINPro_Bold'>I wish I could retire.</font>",
            "Your save is corrupt.<br/>Overwrite and restart?",
            "Welcome back, {PlayerName}! You have {Count} messages.",
            "<style name='Objective'>Reach [Waypoint]</style>",
            "Press <img src='button_a'/> to continue",
            "Costs %d drachmae (%s).",
            "Deal 50% off damage.", // "% o" is not a code — bare percent
            "since 1860.<LF> <LF>One of their main challenges", // real AC line-break tag
            // Malformed real tags a human translator left behind must round-trip;
            // a truncated `</f` (prose-shaped) simply stays literal.
            "broken</f</font> and < font face='X'>tag",
            "An emoticon <3 and math 5 < 10 stay literal.",
            "Warn if x <low then flee> now.", // prose, not a tag
            "No markup here at all.",
            "",
        ];
        for s in samples {
            let m = mask_forger(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn forger_masks_tag_shapes_but_not_prose() {
        // Bare-token tags (any name, incl. AC's <LF>), and attribute tags, mask.
        let m = mask_forger("<LF><i>Go</i> to {Place}, 50% there, [X]!");
        assert_eq!(m.tokens, vec!["<LF>", "<i>", "</i>", "{Place}", "[X]"]);
        assert!(!m.text.contains('<'), "tag shapes hidden from the model");
        // Prose with bare words and no `=` is NOT masked, so it stays visible and
        // gets translated.
        let prose = mask_forger("if x <low then flee> now");
        assert!(
            prose.is_plain(),
            "prose-shaped <…> must not mask: {:?}",
            prose.text
        );
        // A bare `<` (emoticon) and `50% off` (space + conversion letter) stay text.
        assert!(mask_forger("I <3 it, 50% off").is_plain());
    }

    #[test]
    fn godot_mask_unmask_is_identity() {
        let samples = [
            "Level {0} reached!",
            "Hello {name}, you have %d gold.",
            "Damage: %.2f (%1$s)",
            "[b]Bold[/b] and [color=red]red[/color] text.",
            "Newline\\n and a quote \\\" here.",
            "50% off, no real codes here.",
            "",
        ];
        for s in samples {
            let m = mask_godot(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn godot_masks_placeholders_but_not_bare_percent() {
        let m = mask_godot("Got %d gold ([b]nice[/b]), 50% bonus, {name}!");
        assert_eq!(m.tokens, vec!["%d", "[b]", "[/b]", "{name}"]);
        // The bare `50%` (percent then space) is not a conversion, so it stays.
        assert!(m.text.contains("50% bonus"));
    }

    #[test]
    fn tyrano_mask_unmask_is_identity() {
        let samples = [
            "It was a quiet morning.[l][r]",
            "Welcome, [emb exp=\"f.name\"]![p]",
            "[chara_show name=\"akane\"]こんにちは[l]",
            "A quoted bracket [glink text=\"a]b\"] survives.",
            "Path escape \\[ and \\\\ stay.",
            "No codes here at all.",
            "",
        ];
        for s in samples {
            let m = mask_tyrano(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn tyrano_codes_are_hidden_from_the_model_text() {
        let m = mask_tyrano("Hi[l][r]there");
        assert_eq!(m.tokens, vec!["[l]", "[r]"]);
        assert_eq!(m.text, "Hi\u{27E6}0\u{27E7}\u{27E6}1\u{27E7}there");
    }

    #[test]
    fn normalize_cjk_brackets_maps_to_parens_and_leaves_text() {
        assert_eq!(normalize_cjk_brackets("「マスター」"), "(マスター)");
        assert_eq!(normalize_cjk_brackets("『主人様』"), "(主人様)");
        assert_eq!(
            normalize_cjk_brackets("【注意】〔a〕〈b〉《c》（d）"),
            "(注意)(a)(b)(c)(d)"
        );
        // Thai/ASCII text and existing parens are untouched.
        assert_eq!(normalize_cjk_brackets("สวัสดี (ok) [x]"), "สวัสดี (ok) [x]");
    }

    /// The prompt bans ครับ/ค่ะ when Polite particles is off, but a small local model
    /// still slips one onto a stock phrase (measured: 1 line in 6). This pass is the
    /// guarantee the prompt can't give.
    #[test]
    fn strip_thai_particles_removes_sentence_final_politeness() {
        // The real leak from the probe run.
        assert_eq!(
            strip_thai_particles("ยินดีต้อนรับสู่ร้านครับ รับอะไรดี"),
            "ยินดีต้อนรับสู่ร้าน รับอะไรดี"
        );
        // Every listed particle, at end of string and before punctuation.
        assert_eq!(strip_thai_particles("ขอบคุณครับ"), "ขอบคุณ");
        assert_eq!(strip_thai_particles("ขอบคุณค่ะ"), "ขอบคุณ");
        assert_eq!(strip_thai_particles("สบายดีไหมคะ?"), "สบายดีไหม?");
        assert_eq!(strip_thai_particles("ขอบคุณครับผม"), "ขอบคุณ");
        // `นะคะ` loses only the particle and stays a natural neutral `นะ`.
        assert_eq!(strip_thai_particles("รอสักครู่นะคะ"), "รอสักครู่นะ");
        assert_eq!(strip_thai_particles("รอสักครู่นะครับ"), "รอสักครู่นะ");
        // Multiple in one line.
        assert_eq!(
            strip_thai_particles("อรุณสวัสดิ์ค่ะ นอนหลับสบายดีไหมคะ"),
            "อรุณสวัสดิ์ นอนหลับสบายดีไหม"
        );

        // A syllable that only *looks* like a particle keeps its word: the next
        // character is a Thai letter, so there's no word boundary.
        assert_eq!(strip_thai_particles("คะแนนสูงสุด"), "คะแนนสูงสุด");
        assert_eq!(strip_thai_particles("ได้คะแนน 100"), "ได้คะแนน 100");
        assert_eq!(strip_thai_particles("วุ่นวายจ้าละหวั่น"), "วุ่นวายจ้าละหวั่น");

        // Text with no particle is untouched, and other scripts pass through.
        assert_eq!(strip_thai_particles("เมืองเงียบสงบ"), "เมืองเงียบสงบ");
        assert_eq!(strip_thai_particles("Hello there"), "Hello there");
        // A line that is *only* a particle is left alone rather than emptied.
        assert_eq!(strip_thai_particles("ครับ"), "ครับ");
    }

    /// The เจ้า/เขา guard: "God" and "him/they" end in a listed particle's
    /// spelling (จ้า / ขา). Measured on a real project, 25 lines shipped with
    /// the syllable cut (`God → พระเ`) before this guard existed.
    #[test]
    fn strip_thai_particles_keeps_jao_after_e_and_khao_after_e() {
        // พระเจ้า (God) — at end of line, before a symbol, and after other words.
        assert_eq!(strip_thai_particles("พระเจ้า"), "พระเจ้า");
        assert_eq!(strip_thai_particles("โอ้พระเจ้า♥"), "โอ้พระเจ้า♥");
        assert_eq!(strip_thai_particles("ขอบคุณพระเจ้า"), "ขอบคุณพระเจ้า");
        assert_eq!(strip_thai_particles("บุตรแห่งพระเจ้า"), "บุตรแห่งพระเจ้า");
        // The archaic pronoun เจ้า (you), standalone and possessed.
        assert_eq!(strip_thai_particles("ถ้าไม่มีเจ้า"), "ถ้าไม่มีเจ้า");
        assert_eq!(strip_thai_particles("จ้องอะไรของเจ้า"), "จ้องอะไรของเจ้า");
        // เขา (him / they) — same shape via the ขา particle.
        assert_eq!(strip_thai_particles("ถ้าไม่มีเขา"), "ถ้าไม่มีเขา");
        assert_eq!(strip_thai_particles("ของพวกเขา"), "ของพวกเขา");
        assert_eq!(
            strip_thai_particles("อีกไม่นานเธอจะได้เห็นเขา"),
            "อีกไม่นานเธอจะได้เห็นเขา"
        );
        // ข้าพเจ้า (formal I).
        assert_eq!(strip_thai_particles("ข้าพเจ้าทำเอง"), "ข้าพเจ้าทำเอง");

        // Real particles after complete words still strip.
        assert_eq!(strip_thai_particles("ไปด้วยกันจ้า"), "ไปด้วยกัน");
        assert_eq!(strip_thai_particles("พี่ขา"), "พี่");
        // A real เจ้า still loses a particle that FOLLOWS it.
        assert_eq!(strip_thai_particles("เจ้าคะ"), "เจ้า");
    }

    #[test]
    fn normalize_thai_dates_abbreviates_standalone_month_and_day() {
        assert_eq!(normalize_thai_dates("มกราคม"), "ม.ค.");
        assert_eq!(normalize_thai_dates("ธันวาคม"), "ธ.ค.");
        // weekday, with and without the วัน prefix
        assert_eq!(normalize_thai_dates("วันอาทิตย์"), "อา.");
        assert_eq!(normalize_thai_dates("อาทิตย์"), "อา.");
        assert_eq!(normalize_thai_dates("วันพฤหัสบดี"), "พฤ.");
        // surrounding whitespace still matches
        assert_eq!(normalize_thai_dates("  สิงหาคม \n"), "ส.ค.");
        // a date inside a sentence, or any non-date text, is left exactly as-is
        assert_eq!(normalize_thai_dates("ในเดือนมกราคม"), "ในเดือนมกราคม");
        assert_eq!(normalize_thai_dates("สวัสดี"), "สวัสดี");
    }

    #[test]
    fn mvmz_mask_unmask_is_identity() {
        // VisuMZ/Yanfly angle codes ride alongside the stock `\Word[n]` escapes.
        let samples = [
            "<Show Switch: 24><center>\\OutlineColor[23]\\FS[30]Album",
            "<Choice Width: 320><center>\\OutlineColor[29]\\c[5]เลือก",
            "<Scale: .5, .5><Offset: -10, +4>hi",
            "<charAnimSetup:1,2,3,4>text",
            "Font tag <Cinzel-VariableFont_wght>styled</Cinzel-VariableFont_wght> here",
            "Line one<br>line two",
            "Plain \\C[2]hero\\C[0] with %1 gold",
            "{DKTools dialogue key}",
            "{First key}{Second key}",
            "No codes here at all.",
            // Prose-shaped `<…>` that must survive verbatim whether masked or not.
            "An emoticon <3 and math 3 < 5 stay literal.",
            "",
        ];
        for s in samples {
            let m = mask_mvmz(s);
            let back = restore(&m.text, &m.tokens).expect("restore ok");
            assert_eq!(back, s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn mvmz_masks_visumz_angle_codes_leaving_only_prose() {
        // The real bug: `<Show Switch: 24>` + `<center>` + `\OutlineColor[23]` +
        // `\FS[30]` must all hide, leaving only "Album" for the model to translate.
        let m = mask_for(
            "rpgmaker-mvmz",
            "<Show Switch: 24><center>\\OutlineColor[23]\\FS[30]Album",
        );
        assert_eq!(
            m.tokens,
            vec![
                "<Show Switch: 24>",
                "<center>",
                "\\OutlineColor[23]",
                "\\FS[30]"
            ]
        );
        assert!(!m.text.contains('<'), "angle codes hidden from the model");
        assert!(!m.text.contains('\\'), "escape codes hidden from the model");
        // Strip the four sentinels → only the translatable word remains.
        assert_eq!(
            strip_codes(
                "rpgmaker-mvmz",
                "<Show Switch: 24><center>\\OutlineColor[23]\\FS[30]Album"
            ),
            "Album"
        );
    }

    #[test]
    fn mvmz_rejects_translated_markup_via_codes_match() {
        // A correct translation keeps every code; translating the words inside a tag
        // (`Show Switch` → `แสดงสวิตช์`, `Album` → `อัลบั้ม`) drops the `<Show Switch: 24>`
        // token and gains a bogus `<แสดงสวิตช์: 24>` — codes_match must reject it.
        let src = "<Show Switch: 24><center>\\FS[30]Album";
        let good = "<Show Switch: 24><center>\\FS[30]อัลบั้ม";
        let bad = "<แสดงสวิตช์: 24><center>\\FS[30]อัลบั้ม";
        assert!(codes_match("rpgmaker-mvmz", src, good));
        assert!(!codes_match("rpgmaker-mvmz", src, bad));
    }

    #[test]
    fn mvmz_masks_mpp_choiceex_conditions() {
        // MPP_ChoiceEX `en(cond)`/`if(cond)` trail a choice label; the plugin strips
        // them, so they must round-trip verbatim while the label stays translatable.
        let src = "Ban him en(v[2]>=70)";
        let m = mask_for("rpgmaker-mvmz", src);
        assert_eq!(m.tokens, vec!["en(v[2]>=70)"]);
        assert_eq!(strip_codes("rpgmaker-mvmz", src), "Ban him ");
        // `if(...)` too, and the marker survives round-trip identity.
        let src = "Secret path if(s[1])";
        let m = mask_for("rpgmaker-mvmz", src);
        assert_eq!(m.tokens, vec!["if(s[1])"]);
        assert_eq!(
            restore(&m.text.replace("Secret path", "ทางลับ"), &m.tokens).unwrap(),
            "ทางลับ if(s[1])"
        );
        // Word-internal `en(`/`if(` (prose) must NOT be masked.
        assert!(mask_for("rpgmaker-mvmz", "The garden(v) is nice").is_plain());
        assert!(mask_for("rpgmaker-mvmz", "A sniff(x) sound").is_plain());
        // The stock (non-mvmz) grammar leaves the marker as prose.
        assert!(mask("Ban him en(v[2]>=70)").is_plain());
    }

    #[test]
    fn mvmz_masks_percent_name_placeholder_and_rejects_a_missing_brace() {
        let src = "Please be kind to me, {%}.";
        let m = mask_for("rpgmaker-mvmz", src);
        assert_eq!(m.tokens, vec!["{%}"]);
        assert_eq!(m.text, "Please be kind to me, ⟦0⟧.");
        assert_eq!(restore(&m.text, &m.tokens).unwrap(), src);
        assert!(codes_match("rpgmaker-mvmz", src, "ได้โปรดใจดีกับฉันด้วย {%}."));
        assert!(!codes_match("rpgmaker-mvmz", src, "ได้โปรดใจดีกับฉันด้วย {%"));
    }

    #[test]
    fn mvmz_masks_dktools_localization_braces() {
        let src = "{呵呵，真的吗？}";
        let m = mask_for("rpgmaker-mvmz", src);
        assert_eq!(m.tokens, vec!["{", "}"]);
        assert_eq!(m.text, "⟦0⟧呵呵，真的吗？⟦1⟧");
        assert_eq!(
            restore("⟦0⟧หึหึ จริงเหรอ⟦1⟧", &m.tokens).unwrap(),
            "{หึหึ จริงเหรอ}"
        );
        assert!(codes_match("rpgmaker-mvmz", src, "{หึหึ จริงเหรอ}"));
        assert!(!codes_match("rpgmaker-mvmz", src, "{หึหึ จริงเหรอ"));
        assert!(!codes_match("rpgmaker-mvmz", src, "{หึหึ จริงเหรอ}}"));
    }

    #[test]
    fn mvmz_leaves_prose_angles_alone() {
        // A letter must follow `<`, so digit/space-led `<` is prose, not a code.
        assert!(mask_for("rpgmaker-mvmz", "I <3 you").is_plain());
        assert!(mask_for("rpgmaker-mvmz", "3 < 5 and 5 > 3").is_plain());
        // Hendrix shares the RPGMaker grammar.
        assert!(!mask_for("rpgmaker-hendrix", "<center>hi").is_plain());
        // The stock (non-mvmz) grammar still treats `<…>` as prose.
        assert!(mask("<center>hi").is_plain());
    }
}
