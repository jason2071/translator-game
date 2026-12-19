//! Godot engine (gettext `.po` + Godot translation `.csv` catalogs).
//!
//! Godot ships localization as text catalogs that the editor imports into binary
//! `.translation` resources. Two source formats are text and thus translatable in
//! place, exactly like the other text engines — each string is located by the
//! byte span of its content and [`inject`] splices the translation into that span,
//! so `translation == source` round-trips byte-identical (no re-serialize):
//!
//!   - **`.po`** (gettext): each entry is `msgid "key/source"` / `msgstr "text"`.
//!     The player-facing string is the **`msgstr`**, so that is what we translate
//!     in place. Short UI labels retain their `msgid` as translator context; prose
//!     has no synthetic context, because a catalog key is not a speaker. Entries
//!     with an empty `msgstr` (an untranslated template) and the header entry
//!     (`msgid ""`) are skipped. Only single-line `msgstr "..."` is handled.
//!   - **`.csv`** (Godot translation CSV): a `keys,<locale>,...` header then one
//!     row per key. We translate the preferred source locale column (`en` > `ja` >
//!     `zh`, else the first locale column, index 1) in place. Short labels carry
//!     `key · locale` as context; other locale columns are left untouched.
//!
//! Catalogs may sit loose in a Godot source project (`project.godot` + `.po`/`.csv`)
//! or packed inside an exported Godot 4.7 **PCK v4** main pack (`*.pck` beside the
//! executable, carrying `project.binary` and `i18n/translations.csv`). For packed
//! games the unit pointer is `pck:<entry>|<start>:<len>`, `unit.file` is the pack
//! path, and export patches only the changed catalog entry (see [`super::godot_pck`]).
//!
//! Detection requires a Godot fingerprint (`project.godot` or an exported main PCK)
//! alongside a `.po`/`.csv` catalog so a plain gettext project isn't mistaken for a
//! game. Compiled `.translation` files and the `.godot/` import cache are ignored —
//! this targets the loose source catalogs. Catalogs are UTF-8 (a leading BOM is
//! preserved on round-trip).

use super::codes::ExtractOpts;
use super::godot_pck::Pck;
use super::{DetectResult, GameEngine};
use crate::model::{TransUnit, UnitKind};
use anyhow::{anyhow, bail, Context, Result};
use std::cmp::Reverse;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct GodotEngine;

impl GameEngine for GodotEngine {
    fn id(&self) -> &'static str {
        "godot"
    }

    fn name(&self) -> &'static str {
        "Godot (PO/CSV)"
    }

    fn detect(&self, root: &Path) -> bool {
        is_godot(root) || !packed_packs(root).is_empty()
    }

    fn describe(&self, root: &Path) -> Result<DetectResult> {
        if is_godot(root) {
            let count = collect_catalogs(root).len();
            return Ok(DetectResult {
                engine_id: self.id().to_string(),
                engine_name: self.name().to_string(),
                data_dir: root.to_string_lossy().to_string(),
                file_count: count,
                ..Default::default()
            });
        }
        let packs = packed_packs(root);
        if packs.is_empty() {
            return Err(anyhow!("not a Godot project"));
        }
        let count: usize = packs
            .iter()
            .map(|(_, pck)| {
                pck.entries()
                    .iter()
                    .filter(|e| is_catalog_path(&e.path))
                    .count()
            })
            .sum();
        Ok(DetectResult {
            engine_id: self.id().to_string(),
            engine_name: "Godot (Packed PCK)".to_string(),
            data_dir: root.to_string_lossy().to_string(),
            file_count: count,
            warnings: vec![
                "This Godot game is packed in .pck. Export rebuilds the pack (backup and snapshot kept); translations replace the English CSV column, so pick English in the game to see them.".to_string(),
                "Thai text relies on the system font fallback — the game's bundled fonts have no Thai glyphs.".to_string(),
            ],
        })
    }

    fn extract(&self, root: &Path, _opts: &ExtractOpts) -> Result<Vec<TransUnit>> {
        if is_godot(root) {
            let mut units = Vec::new();
            for path in collect_catalogs(root) {
                let rel = rel_path(root, &path);
                let content =
                    std::fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
                match ext(&path) {
                    Some("po") => extract_po(&rel, &content, &mut units),
                    Some("csv") => extract_csv(&rel, &content, &mut units),
                    _ => {}
                }
            }
            return Ok(units);
        }

        let packs = packed_packs(root);
        if packs.is_empty() {
            return Err(anyhow!("not a Godot project"));
        }
        let mut units = Vec::new();
        for (rel, pck) in packs {
            let speaker_map = packed_speaker_map(&pck);
            for entry in pck.entries().iter().filter(|e| is_catalog_path(&e.path)) {
                let bytes = pck
                    .read_entry(&entry.path)
                    .with_context(|| format!("reading {} from {rel}", entry.path))?;
                let content = String::from_utf8(bytes)
                    .with_context(|| format!("decoding {} from {rel} as UTF-8", entry.path))?;
                let mut entry_units = Vec::new();
                match catalog_ext(&entry.path) {
                    Some(ext) if ext.eq_ignore_ascii_case("po") => {
                        extract_po(&rel, &content, &mut entry_units)
                    }
                    Some(ext) if ext.eq_ignore_ascii_case("csv") => extract_csv_with_speakers(
                        &rel,
                        &content,
                        Some(&speaker_map),
                        &mut entry_units,
                    ),
                    _ => {}
                }
                for unit in &mut entry_units {
                    unit.pointer = format!("pck:{}|{}", entry.path, unit.pointer);
                }
                units.extend(entry_units);
            }
        }
        Ok(units)
    }

    fn inject(&self, root: &Path, units: &[TransUnit], out_dir: &Path) -> Result<()> {
        if !is_godot(root) {
            return inject_packed(root, units, out_dir);
        }
        // Group applied units by file.
        let mut by_file: BTreeMap<&str, Vec<&TransUnit>> = BTreeMap::new();
        for u in units {
            if u.status.is_applied() && u.translation.is_some() {
                by_file.entry(u.file.as_str()).or_default().push(u);
            }
        }

        for (file, mut file_units) in by_file {
            let src = root.join(file);
            let mut text =
                std::fs::read_to_string(&src).with_context(|| format!("reading {file}"))?;

            // Splice from the end backwards so earlier byte offsets stay valid.
            // Spans start/end on ASCII quote/comma/newline boundaries, so they are
            // always char boundaries and `replace_range` won't panic.
            file_units
                .sort_by_key(|u| Reverse(parse_pointer(&u.pointer).map(|(s, _)| s).unwrap_or(0)));
            for u in file_units {
                let (start, len) = parse_pointer(&u.pointer)
                    .ok_or_else(|| anyhow!("bad Godot pointer {} in {}", u.pointer, file))?;
                if start + len > text.len() {
                    return Err(anyhow!(
                        "stale pointer {} in {} — re-extract needed",
                        u.pointer,
                        file
                    ));
                }
                let translation = u.translation.clone().unwrap_or_default();
                text.replace_range(start..start + len, &translation);
            }

            let out = out_dir.join(file);
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out, text).with_context(|| format!("writing {file}"))?;
        }
        Ok(())
    }
}

/// Exported Godot main packs sitting directly under `root`: each must carry the
/// project binary and at least one `.po`/`.csv` catalog. Packs under `pack/` are
/// DLC/assets and are not scanned for catalogs.
fn packed_packs(root: &Path) -> Vec<(String, Pck)> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && ext(p).is_some_and(|e| e.eq_ignore_ascii_case("pck")))
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let Ok(pck) = Pck::open(&path) else {
            continue;
        };
        let has_project = pck
            .entries()
            .iter()
            .any(|e| e.path == "project.binary" || e.path == "project.godot");
        if !has_project {
            continue;
        }
        if !pck.entries().iter().any(|e| is_catalog_path(&e.path)) {
            continue;
        }
        let rel = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push((rel, pck));
    }
    out
}

/// Root-relative pack names that contain Godot catalogs (for pristine rescan).
pub fn packed_pack_files(root: &Path) -> Vec<String> {
    packed_packs(root).into_iter().map(|(rel, _)| rel).collect()
}

fn catalog_ext(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let (_, ext) = name.rsplit_once('.')?;
    (ext.eq_ignore_ascii_case("po") || ext.eq_ignore_ascii_case("csv")).then_some(ext)
}

fn is_catalog_path(path: &str) -> bool {
    !path.starts_with(".godot/") && catalog_ext(path).is_some()
}

/// Parse a packed-Godot pointer `pck:<entry>|<start>:<len>`.
fn parse_packed_pointer(pointer: &str) -> Option<(&str, usize, usize)> {
    let rest = pointer.strip_prefix("pck:")?;
    let (entry, span) = rest.split_once('|')?;
    let (start, len) = parse_pointer(span)?;
    Some((entry, start, len))
}

/// A Dialogue speaker line in a `.dlg` script (`h1: text`, `mc: text`); narration
/// lines (`: text`) and `@`/`#`/`/` directives return None.
fn dlg_speaker(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || matches!(line.as_bytes()[0], b'@' | b'#' | b'/') {
        return None;
    }
    let (idx, ch) = line.char_indices().find(|(_, c)| *c == ':' || *c == '：')?;
    let label = line[..idx].trim();
    if label.is_empty() || label.chars().count() > 24 {
        return None;
    }
    let body = line[idx + ch.len_utf8()..].trim_start();
    (!body.is_empty()).then_some((label, body))
}

fn packed_names(pck: &Pck) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(bytes) = pck.read_entry("data/names.json") else {
        return out;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return out;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
    else {
        return out;
    };
    if let Some(obj) = value.get("names").and_then(|v| v.as_object()) {
        for (key, val) in obj {
            if let Some(name) = val.as_str().filter(|s| !s.trim().is_empty()) {
                out.insert(key.clone(), name.to_string());
            }
        }
    }
    out
}

/// Map a dialogue body text to its speaker display name by reading the `.dlg`
/// scripts and `data/messenger/*.json` in the same pack. `data/names.json`
/// resolves tokens (`h4` → 레이코); unknown named speakers keep their label;
/// runtime placeholders (`{name}`) and generic `heroine` are skipped. A body
/// spoken by two different speakers becomes ambiguous and is dropped rather than
/// mis-attributed.
fn packed_speaker_map(pck: &Pck) -> BTreeMap<String, String> {
    let names = packed_names(pck);
    let mut map: BTreeMap<String, Option<String>> = BTreeMap::new();
    for entry in pck
        .entries()
        .iter()
        .filter(|e| e.path.to_ascii_lowercase().ends_with(".dlg"))
    {
        let Ok(bytes) = pck.read_entry(&entry.path) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for line in text.trim_start_matches('\u{feff}').lines() {
            let Some((label, body)) = dlg_speaker(line) else {
                continue;
            };
            record_speaker(&mut map, &names, label, body);
        }
    }
    for entry in pck.entries().iter().filter(|e| {
        let p = e.path.to_ascii_lowercase();
        p.starts_with("data/messenger/") && p.ends_with(".json")
    }) {
        let Ok(bytes) = pck.read_entry(&entry.path) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let Ok(value) =
            serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
        else {
            continue;
        };
        let stem = entry
            .path
            .rsplit('/')
            .next()
            .unwrap_or("")
            .strip_suffix(".json")
            .unwrap_or("");
        if !stem.is_empty() {
            walk_messenger(&value, stem, stem, &names, &mut map);
        }
    }
    map.into_iter()
        .filter_map(|(body, speaker)| speaker.map(|s| (body, s)))
        .collect()
}

fn record_speaker(
    map: &mut BTreeMap<String, Option<String>>,
    names: &BTreeMap<String, String>,
    label: &str,
    text: &str,
) {
    let label = label.trim();
    let text = text.trim();
    if label.is_empty() || text.is_empty() || label == "{name}" || label == "heroine" {
        return;
    }
    let display = names
        .get(label)
        .cloned()
        .unwrap_or_else(|| label.to_string());
    match map.entry(text.to_string()) {
        Entry::Vacant(v) => {
            v.insert(Some(display));
        }
        Entry::Occupied(mut o) => {
            if o.get().as_deref() != Some(display.as_str()) {
                o.insert(None);
            }
        }
    }
}

fn messenger_speaker_token(label: &str, names: &BTreeMap<String, String>) -> bool {
    label == "mc" || names.contains_key(label)
}

fn message_text_prefix_mc(text: &str) -> bool {
    text.starts_with("@mc ") || text.starts_with("@mc\t")
}

/// Walk messenger JSON: explicit `[speaker, text]` pairs carry their own speaker;
/// `player` / `replies` / `text` replies belong to `mc`; plain strings belong to
/// the file owner (`h1`..`h7`, `father`, `stepmom`) unless prefixed `@mc`.
fn walk_messenger(
    value: &serde_json::Value,
    owner: &str,
    speaker: &str,
    names: &BTreeMap<String, String>,
    map: &mut BTreeMap<String, Option<String>>,
) {
    match value {
        serde_json::Value::String(s) => {
            let text = s.trim();
            let label = if message_text_prefix_mc(text) {
                "mc"
            } else {
                speaker
            };
            record_speaker(map, names, label, text);
        }
        serde_json::Value::Array(arr) => {
            if arr.len() == 2 {
                if let (
                    Some(serde_json::Value::String(label)),
                    Some(serde_json::Value::String(text)),
                ) = (arr.first(), arr.get(1))
                {
                    if messenger_speaker_token(label.trim(), names) {
                        record_speaker(map, names, label, text);
                        return;
                    }
                }
            }
            for item in arr {
                walk_messenger(item, owner, speaker, names, map);
            }
        }
        serde_json::Value::Object(obj) => {
            for (key, val) in obj {
                if key.starts_with('_') {
                    continue;
                }
                match key.as_str() {
                    "replies" | "player" => walk_messenger(val, owner, "mc", names, map),
                    "text" => {
                        if let Some(s) = val.as_str() {
                            record_speaker(map, names, speaker, s.trim());
                        } else {
                            walk_messenger(val, owner, speaker, names, map);
                        }
                    }
                    // Metadata, conditions, asset paths and labels — never spoken.
                    "name" | "note" | "when_note" | "keep_note" | "expand_note" | "quest_note"
                    | "fish_note" | "label" | "labels" | "last" | "last_at" | "id" | "art"
                    | "event" | "when" | "unlock" | "call" | "visit" | "to" | "min" | "phases"
                    | "flag" | "flags" | "phase" | "roll_phase" | "delay_phase" | "type"
                    | "quest_label" | "off" | "_off" | "caption" => {}
                    _ => walk_messenger(val, owner, speaker, names, map),
                }
            }
        }
        _ => {}
    }
}

fn inject_packed(root: &Path, units: &[TransUnit], out_dir: &Path) -> Result<()> {
    let mut by_pack: BTreeMap<&str, Vec<&TransUnit>> = BTreeMap::new();
    for unit in units {
        if unit.status.is_applied() && unit.translation.is_some() {
            by_pack.entry(unit.file.as_str()).or_default().push(unit);
        }
    }

    for (pack_rel, pack_units) in by_pack {
        let src_path = root.join(pack_rel);
        let pck =
            Pck::open(&src_path).with_context(|| format!("opening packed Godot PCK {pack_rel}"))?;

        let mut by_entry: BTreeMap<&str, Vec<(&TransUnit, usize, usize)>> = BTreeMap::new();
        for unit in pack_units {
            let (entry, start, len) = parse_packed_pointer(&unit.pointer).ok_or_else(|| {
                anyhow!("bad packed Godot pointer {} in {pack_rel}", unit.pointer)
            })?;
            by_entry.entry(entry).or_default().push((unit, start, len));
        }

        let mut replacements: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (entry, mut entry_units) in by_entry {
            let original = pck
                .read_entry(entry)
                .with_context(|| format!("reading {entry} from {pack_rel}"))?;
            let mut text = String::from_utf8(original)
                .with_context(|| format!("decoding {entry} from {pack_rel} as UTF-8"))?;
            entry_units.sort_by_key(|(_, start, _)| Reverse(*start));
            for (unit, start, len) in entry_units {
                let end = start.checked_add(len).ok_or_else(|| {
                    anyhow!("bad packed Godot pointer {} in {pack_rel}", unit.pointer)
                })?;
                if end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end)
                {
                    bail!(
                        "stale packed Godot pointer {} in {entry} — re-extract needed",
                        unit.pointer
                    );
                }
                let translation = unit.translation.as_deref().unwrap_or_default();
                text.replace_range(start..end, translation);
            }
            replacements.insert(entry.to_string(), text.into_bytes());
        }

        let dst = out_dir.join(pack_rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating directory for {pack_rel}"))?;
        }
        match pck.repack(&replacements)? {
            Some(bytes) => {
                super::write_atomic(&dst, &bytes)
                    .with_context(|| format!("writing packed Godot PCK {pack_rel}"))?;
            }
            None => {
                // Identity round-trip: nothing changed. In-place export already
                // has the original file; a separate staging dir still gets it.
                let src = root.join(pack_rel);
                if dst != src {
                    let bytes =
                        std::fs::read(&src).with_context(|| format!("reading {pack_rel}"))?;
                    super::write_atomic(&dst, &bytes)
                        .with_context(|| format!("writing {pack_rel}"))?;
                }
            }
        }
    }
    Ok(())
}

/// A Godot project carries a `project.godot` file; requiring it (plus at least one
/// `.po`/`.csv` catalog) keeps a plain gettext project from matching, since `.po`
/// is a generic format.
fn is_godot(root: &Path) -> bool {
    let mut has_project = false;
    let mut has_catalog = false;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if !is_import_cache(&p) {
                    stack.push(p);
                }
            } else if p.file_name().and_then(|n| n.to_str()) == Some("project.godot") {
                has_project = true;
            } else if matches!(ext(&p), Some("po") | Some("csv")) {
                has_catalog = true;
            }
        }
        if has_project && has_catalog {
            return true;
        }
    }
    false
}

/// Godot's `.godot/` folder holds the import cache (binary `.translation`, etc.),
/// never source catalogs — skip it so generated files aren't imported.
fn is_import_cache(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()) == Some(".godot")
}

fn ext(p: &Path) -> Option<&str> {
    p.extension().and_then(|e| e.to_str())
}

/// Every `.po`/`.csv` catalog under `root` (excluding the `.godot/` cache),
/// sorted for deterministic unit order.
fn collect_catalogs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if !is_import_cache(&p) {
                    stack.push(p);
                }
            } else if p.is_file() && matches!(ext(&p), Some("po") | Some("csv")) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Forward-slashed path relative to the project root (stable across platforms).
fn rel_path(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn parse_pointer(p: &str) -> Option<(usize, usize)> {
    let (a, b) = p.split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

// ---------------------------------------------------------------------------
// gettext `.po`
// ---------------------------------------------------------------------------

/// Inner byte span `(start, len)` of the first double-quoted string on `line`,
/// honoring `\"` escapes. None if there is no quoted string.
fn quoted_span(line: &str) -> Option<(usize, usize)> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i] != b'"' {
        i += 1;
    }
    if i >= b.len() {
        return None;
    }
    let inner_start = i + 1;
    let mut j = inner_start;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Some((inner_start, j - inner_start)),
            _ => j += 1,
        }
    }
    None
}

fn extract_po(file: &str, content: &str, out: &mut Vec<TransUnit>) {
    let mut last_msgid: Option<String> = None;
    let mut offset = 0usize; // byte offset of the current line within the file

    for line in content.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();

        let raw = line.strip_suffix('\n').unwrap_or(line);
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = raw.trim_start();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // `msgid "..."` — remember the key/source for the entry that follows.
        // (`msgid_plural` is a different keyword and is left to the fall-through.)
        if trimmed.starts_with("msgid ") {
            last_msgid = quoted_span(raw).map(|(s, l)| raw[s..s + l].to_string());
            continue;
        }

        // `msgstr "..."` — the player-facing string, translated in place. Skip
        // the plural form `msgstr[n]`, an empty msgstr (template), and any entry
        // whose msgid is empty (the header). One msgstr per entry.
        if trimmed.starts_with("msgstr ") {
            if let (Some((rel, len)), Some(msgid)) = (quoted_span(raw), last_msgid.take()) {
                if len > 0 && !msgid.is_empty() {
                    let abs = line_start + rel;
                    let source = &raw[rel..rel + len];
                    let kind = godot_kind(source);
                    out.push(
                        TransUnit::new(file, format!("{abs}:{len}"), kind, source)
                            .with_context((kind == UnitKind::Term).then_some(msgid)),
                    );
                }
            }
            continue;
        }
    }
}

// ---------------------------------------------------------------------------
// Godot translation `.csv`
// ---------------------------------------------------------------------------

/// Content byte span of one CSV field. For a quoted field this is the region
/// *inside* the outer quotes (so `""` escapes are part of the span and survive
/// round-trip byte-for-byte); for an unquoted field it is the field text itself.
struct Field {
    start: usize,
    len: usize,
}

/// Parse comma-delimited CSV into records of field spans (RFC-4180: quoted fields
/// may contain commas, newlines, and `""`-escaped quotes). Offsets are absolute
/// into `content`. A leading UTF-8 BOM is skipped.
fn parse_csv(content: &str) -> Vec<Vec<Field>> {
    let b = content.as_bytes();
    let n = b.len();
    let mut i = 0;
    if n >= 3 && b[0] == 0xEF && b[1] == 0xBB && b[2] == 0xBF {
        i = 3;
    }
    let mut records = Vec::new();
    let mut record: Vec<Field> = Vec::new();

    while i < n {
        let field = if b[i] == b'"' {
            let inner_start = i + 1;
            let mut j = inner_start;
            while j < n {
                if b[j] == b'"' {
                    if j + 1 < n && b[j + 1] == b'"' {
                        j += 2; // escaped `""`
                        continue;
                    }
                    break; // closing quote at j
                }
                j += 1;
            }
            let f = Field {
                start: inner_start,
                len: j.saturating_sub(inner_start),
            };
            i = if j < n { j + 1 } else { j };
            f
        } else {
            let start = i;
            let mut j = i;
            while j < n && b[j] != b',' && b[j] != b'\n' && b[j] != b'\r' {
                j += 1;
            }
            i = j;
            Field {
                start,
                len: j - start,
            }
        };
        record.push(field);

        if i < n && b[i] == b',' {
            i += 1; // another field in this record
            continue;
        }
        // End of record: consume the line terminator (CR, LF, or CRLF).
        if i < n && b[i] == b'\r' {
            i += 1;
        }
        if i < n && b[i] == b'\n' {
            i += 1;
        }
        records.push(std::mem::take(&mut record));
    }
    if !record.is_empty() {
        records.push(record);
    }
    records
}

fn extract_csv(file: &str, content: &str, out: &mut Vec<TransUnit>) {
    extract_csv_with_speakers(file, content, None, out);
}

fn extract_csv_with_speakers(
    file: &str,
    content: &str,
    speakers: Option<&BTreeMap<String, String>>,
    out: &mut Vec<TransUnit>,
) {
    let records = parse_csv(content);
    let Some(header) = records.first() else {
        return;
    };
    let cell = |record: &[Field], i: usize| -> &str {
        record
            .get(i)
            .map(|f| &content[f.start..f.start + f.len])
            .unwrap_or("")
    };
    let hdr = |i: usize| cell(header, i).trim();
    // Choose the source locale column: prefer English > Japanese > Chinese by the
    // header name; otherwise fall back to the first locale column (index 1). Column 0
    // is the key; other locale columns are left untouched.
    let col = (1..header.len())
        .filter_map(|i| super::source_lang_rank(hdr(i)).map(|r| (r, i)))
        .min()
        .map(|(_, i)| i)
        .unwrap_or(1);
    let locale = hdr(col);
    // Key → source-locale value, so a speaker's stored key name (`아오이`) is
    // shown in the chosen source language (`Aoi`).
    let mut source_names: BTreeMap<&str, &str> = BTreeMap::new();
    for record in records.iter().skip(1) {
        if record.len() <= col {
            continue;
        }
        let key = cell(record, 0).trim();
        let value = cell(record, col).trim();
        if !key.is_empty() && !value.is_empty() {
            source_names.entry(key).or_insert(value);
        }
    }

    for record in records.iter().skip(1) {
        // Need a key column and the chosen value column.
        if record.len() <= col {
            continue;
        }
        let value = &record[col];
        if value.len == 0 {
            continue;
        }
        let source = &content[value.start..value.start + value.len];
        let key = cell(record, 0).trim();
        let ctx = match (key.is_empty(), locale.is_empty()) {
            (true, true) => None,
            (true, false) => Some(locale.to_string()),
            (false, true) => Some(key.to_string()),
            (false, false) => Some(format!("{key} · {locale}")),
        };
        let kind = godot_kind(source);
        let speaker = speakers.and_then(|map| lookup_speaker(map, key));
        let (kind, context) = if let Some(speaker) = speaker {
            // A line that appears in a `.dlg`/messenger script is spoken, even
            // when short enough for the label heuristic to call it a Term.
            let name = source_names
                .get(speaker.as_str())
                .map(|name| (*name).to_string())
                .unwrap_or(speaker);
            (UnitKind::Dialogue, Some(name))
        } else if kind == UnitKind::Term {
            (kind, ctx)
        } else {
            (kind, None)
        };
        out.push(
            TransUnit::new(file, format!("{}:{}", value.start, value.len), kind, source)
                // A catalog key is useful for a short label, but must never become
                // the apparent speaker of a narrative line.
                .with_context(context),
        );
    }
}

/// Speaker lookup for a CSV key; raw keys with `""` escapes fall back to the
/// unescaped form so they match the `.dlg` body text.
fn lookup_speaker(map: &BTreeMap<String, String>, key: &str) -> Option<String> {
    map.get(key).cloned().or_else(|| {
        key.contains("\"\"")
            .then(|| map.get(&key.replace("\"\"", "\"")).cloned())
            .flatten()
    })
}

/// Catalogs mix labels and whole sentences in one flat table. Narrative prose
/// must be `Dialogue` so shared Game Context / AI glossary / character mining can
/// read it; short labels stay `Term` for the regular glossary. Keys and locales
/// deliberately never decide this — they are identifiers, not speakers.
fn godot_kind(value: &str) -> UnitKind {
    if value.contains('\n') {
        return UnitKind::Dialogue;
    }
    let letters = value.chars().filter(|c| c.is_alphabetic()).count();
    let words = value
        .split_whitespace()
        .filter(|word| word.chars().any(|c| c.is_alphabetic()))
        .count();
    let has_sentence_signal = value
        .chars()
        .any(|c| matches!(c, '.' | '!' | '?' | ',' | ':' | ';' | '…'));
    if (words >= 3 && letters >= 10) || (has_sentence_signal && letters >= 8) {
        UnitKind::Dialogue
    } else {
        UnitKind::Term
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, bytes: &[u8]) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    #[test]
    fn detect_requires_project_godot_and_a_catalog() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        // A lone `.po` is not enough (could be any gettext project).
        write(root, "locale/th.po", b"msgid \"Hi\"\nmsgstr \"\"\n");
        assert!(!is_godot(root));
        // The Godot fingerprint makes it a Godot project.
        write(root, "project.godot", b"config_version=5\n");
        assert!(is_godot(root));
    }

    #[test]
    fn po_translates_msgstr_and_skips_template_and_header() {
        let src = "\
msgid \"\"
msgstr \"Project-Id-Version: x\"

# a comment
msgid \"GREETING\"
msgstr \"\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}\"

msgid \"FAREWELL\"
msgstr \"\"
";
        let mut units = Vec::new();
        extract_po("th.po", src, &mut units);
        // Only the populated entry — not the header (empty msgid) or the empty
        // (template) msgstr.
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].source, "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}");
        assert_eq!(units[0].context.as_deref(), Some("GREETING"));
        let (s, l) = parse_pointer(&units[0].pointer).unwrap();
        assert_eq!(&src[s..s + l], "\u{3053}\u{3093}\u{306b}\u{3061}\u{306f}");
    }

    #[test]
    fn csv_translates_first_value_column_in_place() {
        let src = "keys,en,es\nGREET,\"Hello, there\",\"Hola\"\nBYE,Goodbye,Adios\n";
        let mut units = Vec::new();
        extract_csv("dialog.csv", src, &mut units);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        // First value column (en) only; keys and the es column are left alone.
        assert!(texts.contains(&"Hello, there")); // quoted cell with a comma inside
        assert!(texts.contains(&"Goodbye"));
        assert!(!texts.contains(&"Hola"));
        assert!(!texts.contains(&"Adios"));
        assert!(!texts.iter().any(|t| *t == "GREET" || *t == "BYE"));

        let greet = units.iter().find(|u| u.source == "Hello, there").unwrap();
        assert_eq!(greet.kind, UnitKind::Dialogue);
        assert_eq!(greet.context, None);
        let (s, l) = parse_pointer(&greet.pointer).unwrap();
        assert_eq!(&src[s..s + l], "Hello, there");
    }

    #[test]
    fn csv_prefers_english_over_japanese_column() {
        // Columns out of preference order: English must win over Japanese, and the
        // Japanese/key columns are left untouched.
        let src = "keys,ja,en\nGREET,こんにちは,Hello\nBYE,さようなら,Goodbye\n";
        let mut units = Vec::new();
        extract_csv("dialog.csv", src, &mut units);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        assert!(texts.contains(&"Hello") && texts.contains(&"Goodbye"));
        assert!(!texts.contains(&"こんにちは") && !texts.contains(&"さようなら"));
        let greet = units.iter().find(|u| u.source == "Hello").unwrap();
        assert_eq!(greet.context.as_deref(), Some("GREET \u{b7} en"));
        // With no en/ja/zh at all, it falls back to the first locale column (index 1).
        let mut u2 = Vec::new();
        extract_csv("x.csv", "keys,ko,ru\nA,안녕,привет\n", &mut u2);
        assert_eq!(u2[0].source, "안녕");
    }

    #[test]
    fn csv_skips_empty_cells() {
        let src = "keys,en\nA,\nB,Text\n";
        let mut units = Vec::new();
        extract_csv("t.csv", src, &mut units);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].source, "Text");
    }

    #[test]
    fn prose_is_dialogue_but_short_catalog_labels_remain_terms() {
        assert_eq!(godot_kind("Retry"), UnitKind::Term);
        assert_eq!(godot_kind("Maki runs home!"), UnitKind::Dialogue);
        assert_eq!(godot_kind("First line\nSecond line"), UnitKind::Dialogue);
    }

    #[test]
    fn quoted_span_handles_escapes() {
        assert_eq!(quoted_span("msgstr \"hi\""), Some((8, 2)));
        assert_eq!(quoted_span("msgstr \"a\\\"b\""), Some((8, 4))); // a\"b
        assert_eq!(quoted_span("no quotes"), None);
    }
}
