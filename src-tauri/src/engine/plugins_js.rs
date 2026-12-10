//! Read RPG Maker's `js/plugins.js`.
//!
//! `$plugins` is a JavaScript object literal, not a JSON document: RPG Maker
//! itself always writes strict JSON, but hand-edited files and third-party
//! translation tooling may leave single-quoted strings, unquoted keys, trailing
//! commas or comments behind. The game still runs (the browser evaluates it as
//! JS), so rejecting the whole file would make an otherwise playable game
//! impossible to extract. Everything here keeps the strict-JSON fast path
//! byte-identical and only normalizes the quirks that would otherwise fail.

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

/// The `$plugins` array of `js/plugins.js`: its byte span in the file plus its
/// JSON text (the original slice when the literal already is JSON).
pub struct PluginsArray {
    pub start: usize,
    pub end: usize,
    pub json: String,
}

/// Locate the `$plugins` array and return it as parseable JSON text.
pub fn array(text: &str) -> Result<PluginsArray> {
    let start = text
        .find("$plugins")
        .and_then(|at| text[at..].find('[').map(|i| at + i))
        .or_else(|| text.find('['))
        .context("js/plugins.js: no $plugins array")?;
    let end = text
        .rfind(']')
        .filter(|end| *end > start)
        .context("js/plugins.js: unterminated $plugins array")?
        + 1;
    let slice = &text[start..end];
    if serde_json::from_str::<Value>(slice).is_ok() {
        return Ok(PluginsArray {
            start,
            end,
            json: slice.to_string(),
        });
    }
    let json = normalize(slice).context("js/plugins.js: normalizing the $plugins array")?;
    serde_json::from_str::<Value>(&json).context("parsing the $plugins array")?;
    Ok(PluginsArray { start, end, json })
}

/// The plugin list of `js/plugins.js`.
pub fn parse(text: &str) -> Result<Vec<Value>> {
    let found = array(text)?;
    serde_json::from_str(&found.json).context("parsing the $plugins array")
}

fn is_ident_start(b: u8) -> bool {
    b == b'_' || b == b'$' || b.is_ascii_alphabetic()
}

fn is_ident(b: u8) -> bool {
    b == b'_' || b == b'$' || b.is_ascii_alphanumeric()
}

fn skip_trivia(src: &str, mut i: usize) -> usize {
    let bytes = src.as_bytes();
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if src[i..].starts_with("//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if src[i..].starts_with("/*") {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        return i;
    }
}

/// Turn a JavaScript object literal into JSON: quote single-quoted strings,
/// quote bare object keys, drop trailing commas and comments. Values are copied
/// verbatim, so anything else the literal uses still fails the JSON check in
/// [`array`] instead of being silently guessed at.
fn normalize(src: &str) -> Result<String> {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'"' || byte == b'\'' {
            let quote = byte;
            let mut j = i + 1;
            let mut value = String::new();
            loop {
                let Some(&b) = bytes.get(j) else {
                    return Err(anyhow!("unterminated string literal"));
                };
                if b == b'\\' {
                    let Some(&escaped) = bytes.get(j + 1) else {
                        return Err(anyhow!("unterminated escape in string literal"));
                    };
                    match escaped {
                        b'n' => value.push('\n'),
                        b't' => value.push('\t'),
                        b'r' => value.push('\r'),
                        b'b' => value.push('\u{0008}'),
                        b'f' => value.push('\u{000c}'),
                        b'u' => {
                            let hex = src
                                .get(j + 2..j + 6)
                                .ok_or_else(|| anyhow!("truncated \\u escape"))?;
                            let code =
                                u32::from_str_radix(hex, 16).context("bad \\u escape")?;
                            value.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                            j += 6;
                            continue;
                        }
                        other => value.push(other as char),
                    }
                    j += 2;
                    continue;
                }
                if b == quote {
                    break;
                }
                let ch = src[j..].chars().next().expect("valid UTF-8");
                value.push(ch);
                j += ch.len_utf8();
            }
            out.push_str(&serde_json::to_string(&value)?);
            i = j + 1;
            continue;
        }
        if byte == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        if byte == b',' {
            let next = skip_trivia(src, i + 1);
            if matches!(bytes.get(next), Some(&b'}') | Some(&b']')) {
                i += 1;
                continue;
            }
        }
        if is_ident_start(byte) {
            let start = i;
            while i < bytes.len() && is_ident(bytes[i]) {
                i += 1;
            }
            let word = &src[start..i];
            let next = skip_trivia(src, i);
            let is_value = matches!(word, "true" | "false" | "null");
            if bytes.get(next) == Some(&b':') && !is_value {
                out.push('"');
                out.push_str(word);
                out.push('"');
            } else {
                out.push_str(word);
            }
            continue;
        }
        let ch = src[i..].chars().next().expect("valid UTF-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAME_LITERAL: &str = r#"// Generated by RPG Maker.
var $plugins = [{
  "name": "SceneGlossary",
  "status": true,
  "parameters": {
    "merge_blacklist": ['◆', '】'],
    "config": [{
      name: 'background_name',
      maxWidth: 350
    }],
    "banPluginsCommand": {
      'pluginname:plugin_function_name': 'why ban it?',
    }
  }
}];
"#;

    #[test]
    fn parses_single_quotes_bare_keys_and_trailing_commas() {
        let plugins = parse(GAME_LITERAL).unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0]["name"], "SceneGlossary");
        assert_eq!(plugins[0]["parameters"]["merge_blacklist"][1], "】");
        assert_eq!(plugins[0]["parameters"]["config"][0]["maxWidth"], 350);
        assert_eq!(
            plugins[0]["parameters"]["banPluginsCommand"]["pluginname:plugin_function_name"],
            "why ban it?"
        );
    }

    #[test]
    fn strict_json_is_returned_byte_identical() {
        let text = "var $plugins = [{ \"name\": \"A\", \"status\": true }];";
        let found = array(text).unwrap();
        assert_eq!(&text[found.start..found.end], found.json);
    }

    #[test]
    fn quoted_brackets_do_not_confuse_the_bounds() {
        let text = r#"var $plugins = [{ "name": "A", "parameters": { "x": "] [" } }];"#;
        let found = array(text).unwrap();
        assert!(found.json.contains("] ["));
        assert!(found.json.ends_with(']'));
    }

    #[test]
    fn drops_trailing_commas_and_comments() {
        let text = "var $plugins = [ /* one */ { \"name\": \"A\", }, // two\n ];";
        let plugins = parse(text).unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0]["name"], "A");
    }

    #[test]
    fn rejects_unterminated_strings() {
        let text = "var $plugins = [{ \"name\": 'oops }];";
        assert!(parse(text).is_err());
    }
}
