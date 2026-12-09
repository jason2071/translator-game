//! Ren'Py engine (text `.rpy` scripts).
//!
//! Ren'Py dialogue lives in `game/**/*.rpy` as line-based statements:
//!   - say:   `e "Hello."`  /  `"Narration."`  /  `e happy "Hi" with vpunch`
//!   - menu:  a `menu:` block whose choices are `"Choice text":`
//!
//! Unlike the JSON engines we do not re-serialize the file. Each translatable
//! string is located by the byte span of its *inner* content (between the
//! quotes), and [`inject`] splices the translation into exactly that span. So if
//! the translation equals the source, the file comes back byte-identical —
//! round-trip identity holds for free. The `source` we store is the raw literal
//! (escapes, `[interpolation]` and `{text tags}` preserved), so a translator/AI
//! must keep those intact just like control codes.
//!
//! Python/screen/style/transform blocks are skipped so their code strings are
//! not mistaken for dialogue — but screen/python bodies are still harvested for
//! *display* strings (bare `text "…"` literals, python-level quest names and
//! `renpy.notify` messages), which translate at render time via the
//! `translate <lang> strings` table; see the harvesting section below.

use super::codes::ExtractOpts;
use super::renpy_tl::{self, Say};
use super::rpa;
use super::unrpyc::{self, PyMajor};
use super::{write_atomic, DetectResult, GameEngine};
use crate::model::{TransUnit, UnitKind};
use anyhow::{anyhow, Context, Result};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct RenpyEngine;

impl GameEngine for RenpyEngine {
    fn id(&self) -> &'static str {
        "renpy"
    }

    fn name(&self) -> &'static str {
        "Ren'Py"
    }

    fn detect(&self, root: &Path) -> bool {
        game_dir(root).is_some()
    }

    fn describe(&self, root: &Path) -> Result<DetectResult> {
        let dir = game_dir(root).ok_or_else(|| anyhow!("not a Ren'Py project"))?;
        // A packed game has no loose `.rpy` yet — count the source scripts inside
        // its `.rpa` without unpacking (this is a read-only preview; the actual
        // extraction happens at import in `extract`).
        let count = source_script_count(&dir);
        Ok(DetectResult {
            engine_id: self.id().to_string(),
            engine_name: self.name().to_string(),
            data_dir: dir.to_string_lossy().to_string(),
            file_count: count,
            ..Default::default()
        })
    }

    fn extract(&self, root: &Path, opts: &ExtractOpts) -> Result<Vec<TransUnit>> {
        let dir = game_dir(root).ok_or_else(|| anyhow!("not a Ren'Py project"))?;
        // Scripts packed in a `.rpa` with no loose source: pull the source `.rpy`
        // out of the archive first (many games ship the `.rpy` alongside the
        // compiled `.rpyc`), so the normal line-based flow below can read them.
        ensure_unpacked(&dir)?;
        let mut rpys = collect_source_scripts(&dir);
        // Compiled scripts still need decompiling when either no `.rpy` were
        // recoverable at all (a fully compiled-only game) OR the game ships *some*
        // loose `.rpy` (e.g. a `splash.rpy`) yet keeps the bulk of its story as
        // `.rpyc` packed in a `.rpa` — a single loose script must not mask hundreds
        // of undecompiled ones. The game ships its own Python + Ren'Py runtime, all
        // unrpyc needs. `needs_decompile` gates this so a fully-source game (and any
        // re-import once decompiled) skips the work and stays idempotent.
        let mut decompile_hint = None;
        if is_renpy_game_dir(&dir) && (rpys.is_empty() || needs_decompile(&dir)) {
            decompile_hint = ensure_decompiled(&dir, root)?;
            rpys = collect_source_scripts(&dir); // re-scan for the `.rpy` unrpyc just wrote
        }
        // Prefer the user-selected `tl/<language>/` tree. If it is unavailable,
        // keep the base scripts whenever they exist; the fallback locale is only
        // used by compiled-only games whose translation tree is all we can read.
        let mut tl_units = Vec::new();
        let mut tl_source_lang = None;
        let mut tree_olds: HashSet<String> = HashSet::new();
        if let Some((src_lang, src_dir)) = preferred_tl_source(&dir, opts.source_lang.as_deref()) {
            for path in rpy_files_under(&src_dir) {
                let rel = rel_path(&dir, &path);
                let content =
                    std::fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
                extract_from_tl(&rel, &src_lang, &content, &mut tl_units, &mut tree_olds);
            }
            tl_source_lang = Some(src_lang);
        }
        // No base scripts at all: the `tl/` tree is all there is.
        if rpys.is_empty() && !tl_units.is_empty() {
            harvest_common_ui(root, &dir, &mut tl_units)?;
            return Ok(without_format_templates(tl_units));
        }
        // Still nothing translatable. Fail the import with an actionable message
        // instead of silently producing an empty project (or, worse, importing the
        // SDK's renpy/common UI strings as if they were the game). If auto-decompile
        // was attempted, say why it couldn't finish.
        if rpys.is_empty() && is_renpy_game_dir(&dir) {
            return Err(anyhow!(
                "This Ren'Py game ships only compiled scripts (found .rpa/.rpyc but no source \
                 .rpy, even inside the archives).{}",
                match decompile_hint {
                    Some(why) => format!(
                        " Automatic decompile could not run: {why}. Decompile the .rpyc to .rpy \
                         (e.g. with unrpyc), then re-import."
                    ),
                    None =>
                        " Decompile the .rpyc to .rpy (e.g. with unrpyc), then re-import — this \
                         translator edits the .rpy source."
                            .to_string(),
                }
            ));
        }
        let mut units = Vec::new();
        let mut files: Vec<(String, String)> = Vec::new();
        let mut py_seen: HashSet<String> = HashSet::new(); // dedupe python display strings project-wide
        for path in rpys {
            let rel = rel_path(&dir, &path);
            let content =
                std::fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
            extract_rpy(&rel, &content, &mut units, &mut py_seen);
            files.push((rel, content));
        }
        // A screen can render a parameter rather than a literal:
        // `screen stat(name): text "[name]"`, called as `use stat("FUERZA")`.
        // Ren'Py's scanner sees only the template, while our regular screen harvest
        // sees no literal on the `text` line. Trace that narrow, static flow so the
        // displayed call argument becomes a runtime-matched Term without treating
        // unrelated screen arguments (styles, image ids, actions) as player text.
        harvest_screen_call_arguments(&files, &mut units);
        // Character names — a cross-file pass, since `define c = Character(name_var)`
        // and `name_var = "…"` can live in different files. Use the same definitions
        // to turn terse say-statement variables (`jas`) into useful speaker labels
        // (`Jasmine (jas)`) for the character panel and AI prompt.
        let character_defs = character_definitions(&files);
        extract_character_names_from_defs(&character_defs, &mut units);
        remap_speaker_contexts(&mut units, &character_defs);
        remap_speaker_contexts(&mut tl_units, &character_defs);
        // An explicitly selected source tree takes precedence. In Auto mode, retain
        // the coverage safeguard: a token translation tree must not hide the base
        // story merely because it happens to be the preferred fallback language.
        let requested_tl_matches = opts
            .source_lang
            .as_deref()
            .filter(|lang| !lang.eq_ignore_ascii_case("auto"))
            .and_then(super::source_lang_rank)
            .zip(tl_source_lang.as_deref().and_then(super::source_lang_rank))
            .is_some_and(|(requested, selected)| requested == selected);
        let auto_source = opts
            .source_lang
            .as_deref()
            .is_none_or(|lang| lang.eq_ignore_ascii_case("auto"));
        if !tl_units.is_empty()
            && (requested_tl_matches || (auto_source && tl_units.len() >= units.len()))
        {
            if auto_source {
                tl_units = merge_auto_tl_source(tl_units, units, &tree_olds);
            }
            harvest_common_ui(root, &dir, &mut tl_units)?;
            return Ok(without_format_templates(tl_units));
        }
        harvest_common_ui(root, &dir, &mut units)?;
        Ok(without_format_templates(units))
    }

    fn inject(&self, root: &Path, units: &[TransUnit], out_dir: &Path) -> Result<()> {
        let dir = game_dir(root).ok_or_else(|| anyhow!("not a Ren'Py project"))?;

        // Group applied units by file. Synthetic pointers (`name#`, `str#`,
        // `pylist#`, `screenarg#`, `screenchars#`, `join#`) are display-matched at runtime rather than
        // spliceable spans, so only parsed byte-span pointers belong here.
        let mut by_file: BTreeMap<&str, Vec<&TransUnit>> = BTreeMap::new();
        for u in units {
            if u.status.is_applied()
                && u.translation.is_some()
                && parse_pointer(&u.pointer).is_some()
            {
                by_file.entry(u.file.as_str()).or_default().push(u);
            }
        }

        for (file, mut file_units) in by_file {
            let src = dir.join(file);
            let mut bytes = std::fs::read(&src).with_context(|| format!("reading {file}"))?;

            // Apply from the end of the file backwards so earlier byte offsets
            // stay valid as we splice.
            file_units
                .sort_by_key(|u| Reverse(parse_pointer(&u.pointer).map(|(s, _)| s).unwrap_or(0)));
            for u in file_units {
                let (start, len) = parse_pointer(&u.pointer)
                    .ok_or_else(|| anyhow!("bad Ren'Py pointer {} in {}", u.pointer, file))?;
                if start + len > bytes.len() {
                    return Err(anyhow!(
                        "stale pointer {} in {} — re-extract needed",
                        u.pointer,
                        file
                    ));
                }
                let translation = u.translation.clone().unwrap_or_default();
                bytes.splice(start..start + len, translation.into_bytes());
            }

            let out = out_dir.join(file);
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out, bytes).with_context(|| format!("writing {file}"))?;
        }
        Ok(())
    }

    /// A patched `X.rpy` leaves a stale `X.rpyc`; removing it forces Ren'Py to
    /// recompile from our edited source rather than load the old bytecode.
    fn stale_companions(&self, file: &str) -> Vec<String> {
        match file.strip_suffix(".rpy") {
            Some(stem) => vec![format!("{stem}.rpyc")],
            None => Vec::new(),
        }
    }
}

/// A Ren'Py project root holds a `game/` dir with the scripts. Prefer `game/`
/// whenever it looks like a Ren'Py game folder — even when the `.rpy` are packed in
/// a `.rpa` (no loose source) — so an *archived* game isn't mis-resolved to `root`,
/// where the SDK's `renpy/common/*.rpy` would be imported as if they were the game
/// (and where the `tl/` check would then look in the wrong place). Only when there
/// is no `game/` subdir do we accept a `root` that itself holds `.rpy` (an archive
/// unpacked straight to the root).
pub fn game_dir(root: &Path) -> Option<PathBuf> {
    let game = root.join("game");
    if game.is_dir() && (has_source_script(&game) || is_renpy_game_dir(&game)) {
        return Some(game);
    }
    if has_source_script(root) {
        return Some(root.to_path_buf());
    }
    None
}

/// The `.rpa` archives directly under `dir` (Ren'Py packs them at the game-dir
/// top level), sorted for deterministic unpack order.
fn archives_in(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() && p.extension().and_then(|x| x.to_str()) == Some("rpa") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// How many distinct source scripts are available, loose or packed in `.rpa`
/// archives. This is read-only and counts `.rpy` plus `.rpym` module sources.
/// Archives with no readable index are skipped silently (the real unpack in
/// [`ensure_unpacked`] is best-effort too).
fn source_script_count(dir: &Path) -> usize {
    let mut names = HashSet::new();
    for path in collect_source_scripts(dir) {
        names.insert(rel_path(dir, &path));
    }
    for archive in archives_in(dir) {
        if let Ok(list) = rpa::list_source_scripts(&archive) {
            names.extend(list);
        }
    }
    names.len()
}

/// Materialize the source scripts a game ships packed. Extract every missing
/// `.rpy` and `.rpym` from its `.rpa` archives into `dir` so the normal Ren'Py
/// flow (and the game's own runtime, for `tl/` export) can read them. This does
/// not stop at a loose bootstrap script: games commonly keep that one file loose
/// while storing the actual story in packed modules. Existing files are never
/// clobbered, so the operation is idempotent.
///
/// This is the one point the engine writes into the game dir before export — but
/// it only surfaces source that already exists inside the `.rpa` (exactly what
/// `unrpa` does by hand), never modifying the archive or any existing file.
fn ensure_unpacked(dir: &Path) -> Result<usize> {
    let mut total = 0;
    for archive in archives_in(dir) {
        // Best-effort: an archive we can't read as RPA (corrupt, or a format we
        // don't support) simply yields no source here — the caller then surfaces
        // the actionable "decompile the .rpyc" message. One odd archive must not
        // abort recovering source from the others.
        if let Ok(n) = rpa::extract_source_scripts(&archive, dir) {
            total += n;
        }
    }
    Ok(total)
}

/// Whether the game still has compiled scripts (`.rpyc`) — loose on disk or packed in
/// a `.rpa` — with no decompiled `.rpy` sibling yet. A game can ship a few loose
/// `.rpy` (e.g. `splash.rpy`) while keeping the bulk of its story as `.rpyc` inside
/// `src.rpa`, so the presence of *some* `.rpy` doesn't mean the source is complete.
/// [`extract`] uses this to decide whether [`ensure_decompiled`] must still run even
/// when a loose `.rpy` is already present. Cheap: loose files are a directory walk,
/// archives are read index-only (no bytes streamed) and short-circuit on the first
/// undecompiled entry.
fn needs_decompile(dir: &Path) -> bool {
    // A loose `.rpyc` whose `.rpy` sibling is missing.
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                // Skip `tl/` — its `.rpyc` are translations, not game source.
                if p.file_name().and_then(|n| n.to_str()) != Some("tl") {
                    stack.push(p);
                }
            } else if p.extension().and_then(|x| x.to_str()) == Some("rpyc")
                && !p.with_extension("rpy").exists()
            {
                return true;
            }
        }
    }
    // A `.rpyc` packed in a `.rpa` that hasn't been unpacked+decompiled to a `.rpy`.
    for archive in archives_in(dir) {
        let Ok(names) = rpa::list_rpyc(&archive) else {
            continue;
        };
        for name in names {
            // archive-relative `foo/bar.rpyc` → the on-disk `.rpy` it decompiles to.
            let rpy_rel = format!("{}.rpy", &name[..name.len() - ".rpyc".len()]);
            let mut rpy = dir.to_path_buf();
            for seg in rpy_rel.split('/') {
                rpy.push(seg);
            }
            if !rpy.exists() {
                return true;
            }
        }
    }
    false
}

/// Best-effort auto-decompile of a compiled-only game: turn its `.rpyc` into source
/// `.rpy` in place so the normal Ren'Py flow can read them. Called from [`extract`]
/// only when no `.rpy` were recoverable and the dir still looks like a Ren'Py game.
///
/// A game that ships `.rpyc` also ships its own Python interpreter
/// (`<root>/lib/<platform>/python`) and Ren'Py runtime — all the bundled
/// [`unrpyc`](super::unrpyc) decompiler needs. We stage any `.rpyc` locked inside
/// `.rpa` onto disk (like [`ensure_unpacked`] does for `.rpy`), then run
/// `<python> unrpyc.py <missing .rpyc…>` (no clobber), which writes a `.rpy`
/// next to exactly the compiled scripts that lack one.
///
/// Returns `Ok(None)` on success (or nothing to do); `Ok(Some(reason))` when it
/// could not decompile, so the caller folds `reason` into the actionable error and
/// the import degrades exactly as before — never a silent empty project. `Err` is
/// reserved for unexpected IO, never for "no Python" or "unrpyc failed".
fn ensure_decompiled(dir: &Path, root: &Path) -> Result<Option<String>> {
    // 1. Make sure the compiled scripts are on disk. Many compiled-only games pack
    //    their `.rpyc` inside a `.rpa` (with assets), so pull them out. No-clobber, so
    //    loose `.rpyc` already on disk are kept; we do NOT gate on their presence
    //    because some games ship a mix (loose gui `.rpyc` + the story packed in
    //    scripts.rpa). Cheap — reads each archive's index + only the `.rpyc` segments,
    //    so asset archives (images, movies) contribute nothing and are never streamed.
    for archive in archives_in(dir) {
        let _ = rpa::extract_rpyc(&archive, dir); // best-effort, mirrors ensure_unpacked
    }
    if !has_rpyc(dir) {
        return Ok(Some(
            "found no .rpyc to decompile (compiled scripts not in the game dir or its archives)"
                .to_string(),
        ));
    }

    // 2. Find the game's own bundled Python; its major version picks the unrpyc
    //    branch. No interpreter → degrade to the actionable error.
    let Some((python, major)) = find_bundled_python(root) else {
        return Ok(Some(
            "no bundled Python interpreter found under the game's lib/ folder".to_string(),
        ));
    };
    let unrpyc_py = unrpyc::materialize(major)?;

    // 3. Decompile ONLY the `.rpyc` that have no `.rpy` sibling, passing those
    // file paths to unrpyc — never the whole dir, and never `-c`/clobber.
    // unrpyc skips existing outputs on its own; re-decompiling files that
    // already have source would rewrite hundreds of `.rpy` from bytecode the
    // game may itself have recompiled since our last pass, and that
    // second-generation bytecode decompiles to broken script
    // (docs/cases/2026-09-18-renpy-redecompile-clobber). Mirrors export_tl's
    // three-tier subprocess handling: a spawn failure or a non-zero exit
    // degrades to the actionable error rather than aborting the import. Retry
    // once with --try-harder against obfuscation.
    let missing = missing_sources(dir);
    if missing.is_empty() {
        return Ok(None); // every compiled script already has its source sibling
    }
    let decompiled = match run_unrpyc(&python, &unrpyc_py, &missing, false) {
        Ok(true) => true,
        Ok(false) => match run_unrpyc(&python, &unrpyc_py, &missing, true) {
            Ok(ok) => ok,
            Err(e) => return Ok(Some(format!("could not run the bundled Python: {e}"))),
        },
        Err(e) => return Ok(Some(format!("could not run the bundled Python: {e}"))),
    };
    if !decompiled {
        return Ok(Some("unrpyc could not decompile the scripts".to_string()));
    }
    // unrpyc exits 0 even on output Ren'Py cannot parse (an empty screen becomes
    // a bare `screen name()` header; game-recompiled bytecode renders
    // multi-line python as an empty `$` + mangled indent), so validate + repair
    // — or delete — what it wrote before any `.rpy` can shadow the game's
    // `.rpyc`. Deleted files are simply re-attempted (and re-deleted) on a
    // later import — bounded to the missing set, never a whole-tree clobber.
    // Their strings never extract; that beats a game that won't boot.
    repair_and_track_decompiled(dir, root);
    Ok(None)
}

/// The compiled scripts under `dir` (recursively, skipping `tl/`) that have no
/// source sibling: `.rpyc` without `.rpy`, `.rpymc` without `.rpym`.
/// [`ensure_decompiled`] passes exactly these paths to unrpyc — never the whole
/// dir with clobber — so an already-decompiled game is never rewritten.
fn missing_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if !is_tl_dir(&p) {
                    stack.push(p);
                }
                continue;
            }
            let sourceless = match p.extension().and_then(|x| x.to_str()) {
                Some("rpyc") => !p.with_extension("rpy").exists(),
                Some("rpymc") => !p.with_extension("rpym").exists(),
                _ => false,
            };
            if sourceless {
                out.push(p);
            }
        }
    }
    out
}

/// Run `<python> <unrpyc.py> [--try-harder] <file…>` over the exact `.rpyc`
/// paths that need decompiling. `Ok(true)` when every chunk exited 0,
/// `Ok(false)` on any non-zero exit, `Err` only when a process could not be
/// spawned. Deliberately no `-c`/clobber: unrpyc skips existing outputs itself,
/// and an existing `.rpy` must never be rewritten (game-safety rule 3) — the
/// rewrite would decompile bytecode the game may have recompiled since, which
/// renders as broken script. Paths run in chunks so a game with hundreds of
/// scripts stays clear of the Windows command-line length limit.
///
/// `unrpyc.py` does `import decompiler` / `import deobfuscate` — sibling modules in
/// its own dir. A game's bundled Ren'Py `python` does NOT auto-add the script's
/// directory to `sys.path` the way stock CPython does (its runtime sets `sys.path`
/// itself), so those imports fail with `No module named decompiler` when we launch
/// it directly. Point `PYTHONPATH` at the unrpyc dir so the package resolves
/// regardless of the interpreter's script-path handling.
fn run_unrpyc(python: &Path, unrpyc_py: &Path, files: &[PathBuf], try_harder: bool) -> Result<bool> {
    let pkg_dir = unrpyc_py.parent().unwrap_or(unrpyc_py);
    let mut all_ok = true;
    for chunk in files.chunks(64) {
        let mut cmd = Command::new(python);
        // Run unrpyc.py by its *bare name* from its own dir. A game's bundled Ren'Py
        // `python` sets `sys.path` itself and doesn't honor PYTHONPATH or add an absolute
        // script's dir, so `import decompiler` (a sibling module) fails. With cwd = the
        // unrpyc dir and a relative script name, `sys.path[0]` becomes "" (the cwd), so
        // the sibling package resolves.
        //
        // Deliberately no `-p`: Ren'Py's bundled interpreter (py2 *and* py3) ships
        // without the `_multiprocessing` C module, so unrpyc's `-p`/--processes choice
        // set is empty and any `-p N` is rejected outright; with it absent unrpyc already
        // falls back to single-threaded decompilation, which is what we want anyway.
        cmd.current_dir(pkg_dir).arg("unrpyc.py");
        if try_harder {
            cmd.arg("--try-harder");
        }
        cmd.args(chunk);
        let output = cmd
            .output()
            .with_context(|| format!("spawning {}", python.display()))?;
        all_ok &= output.status.success();
    }
    Ok(all_ok)
}

/// The trailing marker the vendored unrpyc writes into every `.rpy` it
/// decompiles — and only those: the string lives in our vendored tree, so a
/// game's own source never carries it. It is what tells this module's post-pass
/// (and later `project::restore_original`) that a file is our decompile
/// artifact rather than game-shipped source.
pub(crate) const DECOMPILED_MARKER: &str = "# Decompiled by unrpyc";

/// Post-pass over the `.rpy` unrpyc just wrote into `dir` (the game dir):
///
/// 1. **Delete** renders that are beyond repair (game-safety rule 3): a bare
///    `$` line is unrpyc's broken render of multi-line python from
///    game-recompiled bytecode — invalid script, or code silently lost. The
///    game falls back to its own `.rpyc`.
/// 2. **Repair** the empty-screen artifact: a screen whose compiled body is
///    empty decompiles to a bare `screen name()` header — no block — which
///    Ren'Py rejects at boot while unrpyc still exits 0 claiming success.
/// 3. **Track** every decompiled file (root-relative path) in
///    `<root>/.rpgtl/decompiled.txt` so `restore_original` can undo the
///    decompile and return a compiled-only game to its shipped state.
///
/// Files without [`DECOMPILED_MARKER`] — the game's own source — are never
/// touched. Returns `(files repaired, files newly tracked, broken renders
/// deleted)`.
pub fn repair_and_track_decompiled(dir: &Path, root: &Path) -> (usize, usize, usize) {
    let mut repaired = 0usize;
    let mut broken = 0usize;
    let mut tracked: Vec<String> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                // `tl/` holds translations, not source — same skip as has_rpyc.
                if !is_tl_dir(&p) {
                    stack.push(p);
                }
                continue;
            }
            if p.extension().and_then(|x| x.to_str()) != Some("rpy") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&p) else {
                continue;
            };
            if !content.contains(DECOMPILED_MARKER) {
                continue;
            }
            // A bare `$` (empty one-line python) means unrpyc rendered
            // multi-line python from game-recompiled bytecode as an empty `$`
            // plus mangled indentation (docs/cases/
            // 2026-09-18-renpy-redecompile-clobber): the game refuses to boot —
            // or, worse, silently loses the code where the next line happens to
            // parse. Not repairable; delete our shadow so the game loads its
            // own `.rpyc`, and don't track what no longer exists.
            if content.lines().any(|l| l.trim() == "$") {
                if std::fs::remove_file(&p).is_ok() {
                    broken += 1;
                }
                continue;
            }
            if let Some(fixed) = repair_decompiled_rpy(&content) {
                if write_atomic(&p, fixed.as_bytes()).is_ok() {
                    repaired += 1;
                }
            }
            if let Some(rel) = p
                .strip_prefix(root)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
            {
                tracked.push(rel);
            }
        }
    }
    let newly = append_unique(&root.join(".rpgtl").join("decompiled.txt"), &tracked);
    (repaired, newly, broken)
}

/// Fix unrpyc's rendering of an empty screen: it writes the header without the
/// trailing `:` and with no block, which Ren'Py rejects ("screen statement
/// expects a non-empty block"). Give such a header its `:` and a `pass` body,
/// preserving indentation. Returns `None` when nothing needed repair.
fn repair_decompiled_rpy(content: &str) -> Option<String> {
    let mut out = String::with_capacity(content.len() + 16);
    let mut repaired = false;
    for line in content.split_inclusive('\n') {
        let raw = line.strip_suffix('\n').unwrap_or(line);
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = raw.trim_start();
        if is_empty_screen_header(trimmed) {
            let indent = &raw[..raw.len() - trimmed.len()];
            out.push_str(indent);
            out.push_str(trimmed);
            out.push_str(":\n");
            out.push_str(indent);
            out.push_str("    pass\n");
            repaired = true;
            continue;
        }
        out.push_str(line);
    }
    repaired.then_some(out)
}

/// A single-line, colon-less screen header — exactly how unrpyc renders a
/// screen whose compiled body is empty. Requires the `screen` statement at the
/// start of the trimmed line and a `)`-terminated tail, so `style x is y`,
/// `screen name():` (a screen with a body always ends its header with `:`), and
/// python like `screen_xy = f()` never match.
fn is_empty_screen_header(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("screen ") else {
        return false;
    };
    let rest = rest.trim_end();
    if rest.ends_with(':') || !rest.ends_with(')') {
        return false;
    }
    let Some(open) = rest.find('(') else {
        return false;
    };
    let (name, tail) = (&rest[..open], &rest[open..]);
    !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && tail.matches('(').count() == tail.matches(')').count()
}

/// Append `paths` to the sidecar list file, skipping entries already recorded.
/// Returns how many new lines were added. A missing parent dir (no `.rpgtl/`
/// sidecar — extract run outside a project) means there is nothing to record;
/// the failed write maps to 0 rather than an error, matching the best-effort
/// spirit of the callers.
fn append_unique(list: &Path, paths: &[String]) -> usize {
    if paths.is_empty() {
        return 0;
    }
    let existing = std::fs::read_to_string(list).unwrap_or_default();
    let have: HashSet<&str> = existing
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let fresh: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| !have.contains(p))
        .collect();
    if fresh.is_empty() {
        return 0;
    }
    let added = fresh.len();
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    for p in &fresh {
        out.push_str(p);
        out.push('\n');
    }
    std::fs::write(list, out).is_ok().then_some(added).unwrap_or(0)
}

/// Whether `dir` (recursively, skipping `tl/`) holds any compiled `.rpyc`.
fn has_rpyc(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if !is_tl_dir(&p) {
                    stack.push(p);
                }
            } else if p.extension().and_then(|x| x.to_str()) == Some("rpyc") {
                return true;
            }
        }
    }
    false
}

/// The Python interpreter a Ren'Py game bundles under `<root>/lib/<platform>/`, plus
/// its major version (which selects the [`unrpyc`](super::unrpyc) branch). Only an
/// interpreter matching the *host* OS can be executed, so we match the platform dir
/// against [`std::env::consts::OS`] and prefer 64-bit. Ren'Py's dir naming varies —
/// `py3-windows-x86_64` / `py2-windows-x86_64` (7.4+/8) or a bare `windows-x86_64`
/// (older 6/7) — so the major version is read from the prefix when present, else
/// sniffed from the `libpython2*/3*` runtime beside the interpreter (or a
/// `lib/pythonX.Y` marker). Returns `None` when no runnable interpreter is found.
fn find_bundled_python(root: &Path) -> Option<(PathBuf, PyMajor)> {
    let lib = root.join("lib");
    let os_tok = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "mac",
        _ => "linux",
    };
    let mut best: Option<(PathBuf, PyMajor, u8)> = None; // (exe, major, arch rank)
    for e in std::fs::read_dir(&lib).ok()?.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lname = name.to_ascii_lowercase();
        let host = lname.contains(os_tok) || (os_tok == "mac" && lname.contains("darwin"));
        if !host {
            continue;
        }
        let Some(exe) = python_in(&p) else { continue };
        let rank = if lname.contains("x86_64")
            || lname.contains("amd64")
            || lname.contains("aarch64")
            || lname.contains("arm64")
            || lname.contains("universal")
        {
            2 // 64-bit
        } else {
            1 // 32-bit / unknown
        };
        if best.as_ref().map_or(true, |(_, _, r)| rank > *r) {
            best = Some((exe, python_major(&lname, &p, &lib), rank));
        }
    }
    best.map(|(exe, major, _)| (exe, major))
}

/// The interpreter executable inside a Ren'Py `lib/<platform>/` dir, if any.
fn python_in(dir: &Path) -> Option<PathBuf> {
    ["python.exe", "pythonw.exe", "python", "pythonw"]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
}

/// Decide a bundled interpreter's Python major version: the `py3-`/`py2-` dir prefix
/// when present, else the `libpython3*`/`libpython2*` runtime beside it, else a
/// `lib/python3*`/`lib/python2*` marker dir. Defaults to Py3 (modern Ren'Py).
fn python_major(dirname_lower: &str, platform_dir: &Path, lib: &Path) -> PyMajor {
    if dirname_lower.starts_with("py3-") {
        return PyMajor::Py3;
    }
    if dirname_lower.starts_with("py2-") {
        return PyMajor::Py2;
    }
    for probe in [platform_dir, lib] {
        if let Ok(rd) = std::fs::read_dir(probe) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                if n.contains("python3") {
                    return PyMajor::Py3;
                }
                if n.contains("python2") {
                    return PyMajor::Py2;
                }
            }
        }
    }
    PyMajor::Py3
}

/// True if `dir` carries a Ren'Py game fingerprint other than loose `.rpy`: a
/// packed `.rpa` archive, a compiled `.rpyc`, or the `script_version.txt` marker.
/// Used both to recognize an archived `game/` and to explain (in [`extract`]) why
/// nothing was translatable.
fn is_renpy_game_dir(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|e| {
        let p = e.path();
        p.is_file()
            && (matches!(
                p.extension().and_then(|x| x.to_str()),
                Some("rpa") | Some("rpyc")
            ) || p.file_name().and_then(|n| n.to_str()) == Some("script_version.txt"))
    })
}

fn has_source_script(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if !is_tl_dir(&p) {
                    stack.push(p);
                }
            } else if is_source_script(&p) {
                return true;
            }
        }
    }
    false
}

/// The global `.rpy` this tool writes into a game on export (default language +
/// font remap — see [`setup_language`]). It is our own artifact, never game
/// source, so it must never be re-imported.
const GENERATED_RPY: &str = "zzz_translator.rpy";

fn is_source_script(p: &Path) -> bool {
    p.is_file()
        && matches!(p.extension().and_then(|e| e.to_str()), Some("rpy") | Some("rpym"))
        // Skip our export artifact: its quoted font paths (`fonts/tl_font.ttf`, the
        // remapped game fonts) would otherwise be extracted as if they were dialogue.
        && p.file_name().and_then(|n| n.to_str()) != Some(GENERATED_RPY)
}

/// Ren'Py's `game/tl/<language>/` tree holds *translations* of the source
/// script (one dir per shipped language), not source text — skip it so other
/// languages don't get imported as strings to translate. The source strings all
/// live in the base `.rpy` files outside `tl/`.
fn is_tl_dir(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()) == Some("tl")
}

/// Every source `.rpy` or `.rpym` under `dir` (excluding the `tl/` translations
/// tree), sorted for deterministic unit order.
fn collect_source_scripts(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if !is_tl_dir(&p) {
                    stack.push(p);
                }
            } else if is_source_script(&p) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Forward-slashed path relative to the game dir (stable across platforms).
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
// Line-based extraction
// ---------------------------------------------------------------------------

/// What kind of non-dialogue block a header opens. The body is never dialogue,
/// but `Screen` and `Python` bodies still carry display strings worth harvesting
/// (bare screen literals, python-level quest names / notify messages).
#[derive(Clone, Copy, PartialEq)]
enum SkipKind {
    Screen,
    Python,
    /// image/style/transform/layeredimage/testcase — pure props/assets, harvest
    /// nothing.
    Other,
}

fn skip_kind_of(head: &str) -> Option<SkipKind> {
    match head {
        "python" => Some(SkipKind::Python),
        "screen" => Some(SkipKind::Screen),
        "image" | "style" | "transform" | "layeredimage" | "testcase" => Some(SkipKind::Other),
        _ => None,
    }
}

/// Blocks whose bodies are code/UI, not dialogue — skip everything indented
/// under them (returning what kind of block, so display strings can still be
/// harvested from screen/python bodies).
fn block_skip_kind(trimmed: &str) -> Option<SkipKind> {
    const HEADS: &[(&str, SkipKind)] = &[
        ("python", SkipKind::Python),
        ("screen ", SkipKind::Screen),
        ("screen:", SkipKind::Screen),
        // An `image <name>:` ATL block. Its body is bare quoted strings that are
        // *frame filenames* ("images/walk/walk_0007.png"), which read exactly like
        // narration — so without this they became Dialogue units, went to the model,
        // and came back as the same path, which the asset-path guard in
        // `translate_units` then fails. `image` is in `is_line_skip` too, but that
        // only covers the single-line `image bg = "x.png"` form, not the block body.
        ("image ", SkipKind::Other),
        ("style ", SkipKind::Other),
        ("style:", SkipKind::Other),
        ("transform ", SkipKind::Other),
        ("transform:", SkipKind::Other),
        ("layeredimage ", SkipKind::Other),
        ("testcase ", SkipKind::Other),
    ];
    for (h, k) in HEADS {
        if trimmed.starts_with(h) {
            return Some(*k);
        }
    }
    // `init [priority] <python|screen|style|transform|layeredimage|testcase> …:` —
    // a block whose body is raw code / screen-language / style props, regardless of
    // the optional integer priority (e.g. `init -100 python in phone.application:`,
    // `init -1 style frame:`, `init -501 screen Log_scr():`). Skip it so asset paths
    // and style/property kwargs (`background Frame("gui/frame.png")`,
    // `properties gui.text_properties("input")`, `add "main_menu"`) aren't mistaken
    // for dialogue and translated (which breaks the screen / renames the style and
    // crashes Ren'Py). The bare forms are already in HEADS; this catches the
    // `init`-prefixed forms. Any `_()`-wrapped strings inside are still harvested.
    if let Some(rest) = trimmed.strip_prefix("init") {
        if rest.starts_with(char::is_whitespace) {
            let mut toks = rest.split_whitespace();
            let mut head = toks.next();
            if head.map(|t| t.parse::<i64>().is_ok()).unwrap_or(false) {
                head = toks.next(); // consume the optional priority
            }
            if let Some(h) = head {
                return skip_kind_of(h.trim_end_matches(':'));
            }
        }
    }
    None
}

/// Statements whose leading keyword means any string on the line is not
/// dialogue (asset names, definitions, control flow, inline python).
fn is_line_skip(first: &str) -> bool {
    const KW: &[&str] = &[
        "$",
        "define",
        "default",
        "image",
        "scene",
        "show",
        "hide",
        "play",
        "stop",
        "queue",
        "voice",
        "jump",
        "call",
        "return",
        "label",
        "pass",
        "window",
        "nvl",
        "camera",
        "pause",
        "with",
        "init",
        "python",
        "screen",
        "style",
        "transform",
        "layeredimage",
        "testcase",
    ];
    KW.contains(&first)
}

fn first_token(s: &str) -> &str {
    s.split_whitespace().next().unwrap_or("")
}

/// Find the first single/double-quoted string on a line. Returns
/// `(inner_start, inner_len, after_close)` as byte indices into `line`.
/// Honors `\"` escapes; a `#` reached before any quote means the rest is a
/// comment (no dialogue string).
fn first_string(line: &str) -> Option<(usize, usize, usize)> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => return None,
            q @ (b'"' | b'\'') => {
                let inner_start = i + 1;
                let mut j = inner_start;
                while j < b.len() {
                    if b[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if b[j] == q {
                        return Some((inner_start, j - inner_start, j + 1));
                    }
                    j += 1;
                }
                return None; // unterminated
            }
            _ => i += 1,
        }
    }
    None
}

/// Net change in Python bracket depth `()[]{}` across a line, ignoring anything
/// inside string literals or after a `#` comment. Used to follow multi-line
/// define/default/$ statements so their bodies aren't mistaken for dialogue.
fn bracket_delta(line: &str) -> i32 {
    let b = line.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => break,
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    depth
}

/// Byte spans (relative to `line`) of the inner content of each `_("...")`
/// gettext call — Ren'Py's explicit "this string is translatable" marker, which
/// may appear anywhere including inside screen/python blocks.
fn gettext_spans(line: &str) -> Vec<(usize, usize)> {
    gettext_spans_with_markers(line, false)
}

fn gettext_spans_with_markers(line: &str, sdk: bool) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < b.len() {
        // SDK strings also use __() and _p(); game extraction keeps its existing
        // _() contract. Do not match the tail of an identifier.
        let marker_len = if sdk && (b[i..].starts_with(b"__(") || b[i..].starts_with(b"_p(")) {
            2
        } else {
            1
        };
        if b[i] == b'_'
            && b.get(i + marker_len) == Some(&b'(')
            && !(i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        {
            let mut j = i + marker_len + 1;
            while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                j += 1;
            }
            if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                if let Some((inner_rel, inner_len, after_close)) = first_string(&line[j..]) {
                    if inner_len > 0 {
                        out.push((j + inner_rel, inner_len));
                    }
                    i = j + after_close;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Display-string harvesting (bare screen literals + python-level UI text)
// ---------------------------------------------------------------------------
//
// Two sources of user-visible text that neither the say/menu path nor Ren'Py's
// own `translate` scanner sees (the scanner only collects `_()`/`__()`/`_p()`):
//
//   1. Bare screen literals: `text "Quest Log"` / `textbutton "Close"` in a
//      `screen` block the game dev forgot to `_()`-wrap.
//   2. Python-level display strings: `$ q = Quest("Go to University", …)`,
//      `$ renpy.notify("Objective complete")` — stored in variables and shown
//      later via `text _qn`.
//
// Both are translatable *at display time*: every string a screen renders runs
// through `renpy.substitutions.substitute` → `translate_string`, which consults
// the `translate <lang> strings` table — even when the text came from a
// variable. So these units are exported as strings-block entries (see
// `setup_language`), which translates the display while python-side identity
// (e.g. `find_quest("Go to University")` keyed by the English name) is untouched.

/// Inner byte spans of every single/double-quoted string on a python-ish line
/// (`#` starts a comment; `\` escapes are honored).
fn python_string_spans(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => break,
            b'"' | b'\'' => match first_string(&line[i..]) {
                Some((rel, len, after)) => {
                    out.push((i + rel, len));
                    i += after;
                }
                None => break, // unterminated
            },
            _ => i += 1,
        }
    }
    out
}

/// `s` with `[interpolations]` and `{text tags}` removed, so a string that is
/// *only* markup doesn't count as display text.
fn strip_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let (mut sq, mut br) = (0i32, 0i32);
    for c in s.chars() {
        match c {
            '[' => sq += 1,
            ']' => sq = (sq - 1).max(0),
            '{' => br += 1,
            '}' => br = (br - 1).max(0),
            _ if sq == 0 && br == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Baseline "is this worth showing a translator" filter shared by both harvests:
/// must contain a letter outside markup, and must not look like an asset path or
/// a `#rrggbb` colour.
fn display_text_ok(s: &str) -> bool {
    if s.starts_with('#') {
        return false;
    }
    // A `/` alone doesn't mean a path: real dialogue uses it too ("(Fri/Sat)",
    // "he/she"). Only reject a slash-bearing string that has NO whitespace — a path
    // (`images/week1/scene`) never has spaces, prose almost always does. This keeps
    // sentences like "…late night (Fri/Sat)…" that the old blanket `/` reject dropped.
    if s.contains('/') && !s.trim().contains(char::is_whitespace) {
        return false;
    }
    // An asset filename ("door h.png", "817506__soft-tap.mp3") reads as prose —
    // spaces, letters — but naming it in the translation breaks the lookup.
    const ASSET_EXT: [&str; 12] = [
        ".png", ".jpg", ".jpeg", ".webp", ".gif", ".ogg", ".mp3", ".wav", ".opus", ".webm", ".mp4",
        ".ttf",
    ];
    let lower = s.to_ascii_lowercase();
    if ASSET_EXT.iter().any(|e| lower.ends_with(e)) {
        return false;
    }
    strip_markup(s).chars().any(|c| c.is_alphabetic())
}

/// Does this line's string argument belong to a logging/diagnostic call
/// (`print(…)`, `renpy.log(…)`, `_runtime_voice_log(…)`, `debug_print(…)`)? Looks at
/// the identifier immediately before `(`, so prose that happens to contain "log"
/// is untouched.
fn is_log_call(raw: &str) -> bool {
    let b = raw.as_bytes();
    for (i, _) in raw.match_indices('(') {
        let name_end = i;
        let mut start = name_end;
        while start > 0 {
            let c = b[start - 1];
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
                start -= 1;
            } else {
                break;
            }
        }
        let name = raw[start..name_end].to_ascii_lowercase();
        let name = name.rsplit('.').next().unwrap_or(&name).to_string();
        // Match whole `_`-separated words, not a substring: `notify_dialog(` carries
        // "log" inside "dialog" and shows its argument to the player.
        if name.split('_').any(|w| {
            matches!(
                w,
                "print" | "log" | "logger" | "logging" | "debug" | "trace"
            )
        }) {
            return true;
        }
    }
    false
}

/// Python-string filter: multi-word text is display-worthy; a single word is
/// accepted only from a `renpy.notify(…)` line (`allow_single`) and only when it
/// doesn't look like an identifier/attribute (`_`/`.`) — dict keys, flags and
/// style names stay untouched.
fn python_display_ok(s: &str, allow_single: bool) -> bool {
    if !display_text_ok(s) {
        return false;
    }
    let stripped = strip_markup(s);
    // A single ASCII character is never player-facing text — it is a key name, a
    // flag, a letter a minigame records (`SetVariable("last_pressed", "d")`).
    // Translating one is actively harmful: "d" → "ดี" then rewrote *Cindy* into
    // "Cinดีy" through the runtime substring pass.
    if stripped.trim().chars().count() < 2 && stripped.is_ascii() {
        return false;
    }
    if stripped.trim().contains(char::is_whitespace) {
        return true;
    }
    // Japanese/Chinese/Korean/Thai don't put spaces between words, so the rule above
    // reads a whole JP sentence as "one word" and drops it. That silently lost every
    // python-side display string in a JP game — the room name behind the HUD
    // (`$ place = "キッチン"`), the day counter (`'[day_count]日目'`), a menu label
    // (`return "家の中を探索する"`). A non-ASCII letter is the tell: identifiers, dict
    // keys, style names and flags are ASCII by convention, so a string carrying one
    // is text meant for the player.
    if stripped.chars().any(|c| c.is_alphabetic() && !c.is_ascii()) {
        return true;
    }
    allow_single && !s.contains('_') && !s.contains('.')
}

/// For a screen statement whose argument is display text (`text "…"`,
/// `textbutton "…"`, `label "…"`), the byte offset (into `trimmed`) where that
/// argument starts — and only when the argument is a *string literal directly
/// after the keyword*. `text scene["name"]:` (the string is a dict key) or
/// `text prompt style "input_prompt"` (the string is a style name) must NOT
/// match: splicing those corrupts lookups / renames styles and crashes Ren'Py.
fn screen_text_arg(trimmed: &str) -> Option<usize> {
    for k in ["text ", "textbutton ", "label "] {
        if let Some(rest) = trimmed.strip_prefix(k) {
            let arg = rest.trim_start();
            if arg.starts_with('"') || arg.starts_with('\'') {
                return Some(trimmed.len() - arg.len());
            }
            return None;
        }
    }
    None
}

/// Screen lines whose string arguments are display text rather than an asset path,
/// a style name or a variable name: Ren'Py's own `tooltip` property, and the
/// `Set*Variable` / `Notify` actions games use to feed a tooltip or status widget
/// (`hovered SetVariable("tooltip_text", "Now is not the time…")`). The value is
/// shown through a `text` widget, so it translates via the strings table like any
/// other display string — [`harvest_python_line`]'s whitespace rule already drops
/// the variable-name argument.
fn screen_text_carrier(trimmed: &str) -> bool {
    first_token(trimmed) == "tooltip"
        || trimmed.contains("SetVariable(")
        || trimmed.contains("SetScreenVariable(")
        || trimmed.contains("SetLocalVariable(")
        || trimmed.contains("Notify(")
}

/// `define days_of_week = ["Sunday", "Monday", …]` — a list literal whose elements
/// are *all* string literals. These are UI words the game interpolates
/// (`"Day [day_number] ([days_of_week[i]]), [parts_of_day[p]]"`), and interpolation
/// runs *after* `translate_string`, so a strings-table entry never reaches them:
/// the list in the store has to be replaced (see [`setup_language`]). Returns the
/// variable and each element's text.
fn string_list_define(trimmed: &str) -> Option<(String, Vec<String>)> {
    let body = trimmed
        .strip_prefix("define ")
        .or_else(|| trimmed.strip_prefix("default "))?;
    let eq = assign_eq(body)?;
    let var = body[..eq].trim();
    if !is_ident(var) {
        return None;
    }
    let rhs = body[eq + 1..].trim();
    let rhs = rhs.split('#').next().unwrap_or(rhs).trim(); // drop a trailing comment
    let inner = rhs.strip_prefix('[')?.strip_suffix(']')?;
    let mut items = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        let (r, l, after) = first_string(rest)?; // a non-string element disqualifies the list
        if rest[..r.saturating_sub(1)].trim() != "" {
            return None;
        }
        items.push(rest[r..r + l].to_string());
        rest = rest[after..].trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    }
    if items.is_empty() || !items.iter().all(|s| display_text_ok(s)) {
        return None;
    }
    Some((var.to_string(), items))
}

/// Recognize a literal + comma-joined identifier + literal on a Python line.
/// The returned span anchors a display-only template; it is never injected.
fn joined_display_template(raw: &str) -> Option<(usize, usize, String, String)> {
    if raw.trim_start().starts_with('#') || is_log_call(raw) {
        return None;
    }
    let spans = python_string_spans(raw);
    for trio in spans.windows(3) {
        let [(a, al), (sep, sl), (b, bl)] = trio else {
            continue;
        };
        if &raw[*sep..sep + sl] != ", " || raw[a + al + 1..sep - 1].trim() != "+" {
            continue;
        }
        let rest = raw[sep + sl + 1..b - 1].trim();
        let Some(rest) = rest.strip_prefix(".join(") else {
            continue;
        };
        let Some((var, tail)) = rest.split_once(')') else {
            continue;
        };
        let var = var.trim();
        if var.is_empty()
            || !var
                .bytes()
                .enumerate()
                .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
            || tail.trim() != "+"
        {
            continue;
        }
        let source = format!("{}{{}}{}", &raw[*a..a + al], &raw[*b..b + bl]);
        if source.matches("{}").count() == 1 && python_display_ok(&source, false) {
            return Some((*a, b + bl - a, source, var.to_string()));
        }
    }
    None
}

/// Names appended to the joined list in the same function are display values,
/// including one-word ASCII names that the ordinary Python filter excludes.
fn harvest_joined_names(
    file: &str,
    content: &str,
    py_seen: &mut HashSet<String>,
    out: &mut Vec<TransUnit>,
) {
    let mut offset = 0;
    let lines: Vec<_> = content
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            (start, line.trim_end_matches(['\r', '\n']))
        })
        .collect();
    for (i, (_, line)) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("def ") {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let body: Vec<_> = lines[i + 1..]
            .iter()
            .take_while(|(_, raw)| {
                raw.trim().is_empty()
                    || raw.trim_start().starts_with('#')
                    || raw.len() - raw.trim_start().len() > indent
            })
            .collect();
        let vars: HashSet<_> = body
            .iter()
            .filter_map(|(_, raw)| joined_display_template(raw).map(|(_, _, _, var)| var))
            .collect();
        for (start, raw) in body {
            let trimmed = raw.trim_start();
            for var in &vars {
                let Some(arg) = trimmed.strip_prefix(&format!("{var}.append(")) else {
                    continue;
                };
                let Some((rel, len, after)) = first_string(arg) else {
                    continue;
                };
                if !arg[..rel - 1].trim().is_empty()
                    || arg[after..].trim() != ")"
                    || !python_display_ok(&arg[rel..rel + len], true)
                {
                    continue;
                }
                let source = &arg[rel..rel + len];
                if py_seen.insert(source.to_string()) {
                    let abs = start + raw.len() - arg.len() + rel;
                    out.push(
                        TransUnit::new(file, format!("str#{abs}:{len}"), UnitKind::Term, source)
                            .with_context(Some(format!("Name in joined display list {var}"))),
                    );
                }
            }
        }
    }
}

/// Harvest display strings from one python-ish line (a `$`/`define`/`default`
/// statement, a `python` block body line, or a multi-line expression
/// continuation). Synthetic pointers are display-matched, never spliced into
/// constructors or assignments that may also serve as game-state keys.
fn harvest_python_line(
    file: &str,
    raw: &str,
    line_start: usize,
    seen: &mut HashSet<usize>,
    py_seen: &mut HashSet<String>,
    out: &mut Vec<TransUnit>,
) {
    // Character names have their own pass (`extract_character_names`); docstrings
    // are code commentary, not UI.
    if raw.contains("Character(")
        || raw.contains("\"\"\"")
        || raw.contains("'''")
        || raw.contains("renpy.get_showing_tags(")
    {
        return;
    }
    // A logging call's argument is developer output, never shown to a player —
    // `_runtime_voice_log("voice manifest lookup directives={} …")`. Matching the
    // *callee* keeps a real line that merely mentions the word ("Log Book") safe.
    if is_log_call(raw) {
        return;
    }
    if let Some((rel, len, source, var)) = joined_display_template(raw) {
        if py_seen.insert(source.clone()) {
            out.push(
                TransUnit::new(
                    file,
                    format!("join#{}:{len}", line_start + rel),
                    UnitKind::Term,
                    source,
                )
                .with_context(Some(format!(
                    "{{}} is the comma-separated display list {var}"
                ))),
            );
        }
    }
    // A notify message or a tooltip is often one word ("Map", "2nd Floor") — still
    // display text. The identifier rule below keeps the `SetVariable("tooltip_text",
    // …)` target out.
    let allow_single = raw.contains("renpy.notify(") || screen_text_carrier(raw.trim_start());
    for (rel, len) in python_string_spans(raw) {
        if len == 0 {
            continue;
        }
        let s = &raw[rel..rel + len];
        // The first argument of these actions names a variable, never its label.
        let before = raw[..rel - 1].trim_end();
        if ["SetVariable(", "SetScreenVariable(", "SetLocalVariable("]
            .iter()
            .any(|callee| before.ends_with(callee))
        {
            continue;
        }
        if !python_display_ok(s, allow_single) {
            continue;
        }
        let abs = line_start + rel;
        if !seen.insert(abs) {
            continue; // already harvested as a `_()` string
        }
        // One unit per distinct string project-wide: these are matched by their
        // text (a strings-table entry), so repeats (`find_quest("Go to University")`
        // at 20 call sites) add nothing but grid noise.
        if !py_seen.insert(s.to_string()) {
            continue;
        }
        out.push(TransUnit::new(
            file,
            format!("str#{abs}:{len}"),
            UnitKind::Term,
            s,
        ));
    }
}

/// Harvest a bare screen literal (`text "Quest Log"`). Keeps a real byte-span
/// pointer: the launcher (`tl/`) export path translates it via the strings
/// table, while the in-place fallback can still splice it directly.
/// `arg` is the offset of the literal within the trimmed statement (from
/// [`screen_text_arg`] — the quote directly after the keyword).
fn harvest_screen_literal(
    file: &str,
    raw: &str,
    indent: usize,
    arg: usize,
    line_start: usize,
    seen: &mut HashSet<usize>,
    out: &mut Vec<TransUnit>,
) {
    // `text "who" id "who"` — a say-screen placeholder replaced at runtime; the
    // literal is an id, not display text.
    if raw.contains(" id ") {
        return;
    }
    let Some((rel, len, _)) = first_string(&raw[indent + arg..]) else {
        return;
    };
    if len == 0 {
        return;
    }
    let rel = indent + arg + rel;
    let s = &raw[rel..rel + len];
    if !display_text_ok(s) {
        return;
    }
    let abs = line_start + rel;
    if seen.insert(abs) {
        out.push(TransUnit::new(
            file,
            format!("{abs}:{len}"),
            UnitKind::Term,
            s,
        ));
    }
}

#[derive(Debug)]
struct ScreenDisplaySpec {
    params: Vec<String>,
    displayed: HashSet<String>,
    indexed: HashSet<String>,
}

/// Split a comma-separated argument/parameter list without splitting inside a
/// quoted string or nested `()[]{}`. Returns byte spans into `s`.
fn top_level_arg_spans(s: &str) -> Vec<(usize, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut depth, mut quote, mut escaped) = (0usize, 0i32, None, false);
    for (i, &c) in b.iter().enumerate() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            b'\'' | b'"' => quote = Some(c),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = (depth - 1).max(0),
            b',' if depth == 0 => {
                out.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < s.len() || !s.trim().is_empty() {
        out.push((start, s.len()));
    }
    out
}

fn matching_paren(s: &str, open: usize) -> Option<usize> {
    let b = s.as_bytes();
    let (mut depth, mut quote, mut escaped) = (0i32, None, false);
    for (i, &c) in b.iter().enumerate().skip(open) {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            b'\'' | b'"' => quote = Some(c),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn screen_header(trimmed: &str) -> Option<(String, Vec<String>)> {
    let rest = trimmed.strip_prefix("screen ")?;
    let open = rest.find('(')?;
    let name = rest[..open].trim();
    if !is_ident(name) {
        return None;
    }
    let close = matching_paren(rest, open)?;
    if !rest[close + 1..].trim_start().starts_with(':') {
        return None;
    }
    let args = &rest[open + 1..close];
    let mut params = Vec::new();
    for (a, z) in top_level_arg_spans(args) {
        let raw = args[a..z].trim();
        let raw = raw.trim_start_matches('*').trim();
        let ident = raw.split('=').next().unwrap_or(raw).trim();
        if is_ident(ident) {
            params.push(ident.to_string());
        }
    }
    (!params.is_empty()).then(|| (name.to_string(), params))
}

fn record_displayed_params(trimmed: &str, spec: &mut ScreenDisplaySpec) {
    let Some(rest) = trimmed.strip_prefix("text ") else {
        return;
    };
    let rest = rest.trim_start();
    if rest.starts_with('"') || rest.starts_with('\'') {
        if let Some((rel, len, _)) = first_string(rest) {
            let text = &rest[rel..rel + len];
            for param in &spec.params {
                if text.contains(&format!("[{param}]")) {
                    spec.displayed.insert(param.clone());
                }
            }
        }
        return;
    }
    let expression = first_token(rest).trim_end_matches(':');
    let param = expression.split('[').next().unwrap_or(expression);
    if spec.params.iter().any(|p| p == param) {
        if expression.starts_with(&format!("{param}[")) {
            spec.indexed.insert(param.to_string());
        }
        spec.displayed.insert(param.to_string());
    }
}

fn screen_display_specs(files: &[(String, String)]) -> HashMap<String, ScreenDisplaySpec> {
    let mut specs = HashMap::new();
    for (_, content) in files {
        let mut current: Option<(usize, String, ScreenDisplaySpec)> = None;
        for line in content.lines() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = line.len() - trimmed.len();
            if current.as_ref().is_some_and(|(base, _, _)| indent <= *base) {
                if let Some((_, name, spec)) = current.take() {
                    specs.insert(name, spec);
                }
            }
            if let Some((_, _, spec)) = current.as_mut() {
                record_displayed_params(trimmed, spec);
                continue;
            }
            if let Some((name, params)) = screen_header(trimmed) {
                current = Some((
                    indent,
                    name,
                    ScreenDisplaySpec {
                        params,
                        displayed: HashSet::new(),
                        indexed: HashSet::new(),
                    },
                ));
            }
        }
        if let Some((_, name, spec)) = current {
            specs.insert(name, spec);
        }
    }
    specs.retain(|_, spec| !spec.displayed.is_empty());
    specs
}

/// A one-line `use foo(...)`, `call screen foo(...)`, or `show screen foo(...)`
/// invocation, or a screen definition (literal defaults): `(screen name,
/// opening-paren byte offset)` within `trimmed`.
fn screen_invocation(trimmed: &str) -> Option<(&str, usize)> {
    let rest = trimmed
        .strip_prefix("use ")
        .or_else(|| trimmed.strip_prefix("call screen "))
        .or_else(|| trimmed.strip_prefix("show screen "))
        .or_else(|| trimmed.strip_prefix("screen "))?;
    let name_len = rest
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
        .count();
    let name = &rest[..name_len];
    if !is_ident(name) {
        return None;
    }
    let after_name = &rest[name_len..];
    let spaces = after_name.len() - after_name.trim_start().len();
    if after_name.as_bytes().get(spaces) != Some(&b'(') {
        return None;
    }
    let rest_offset = trimmed.len() - rest.len();
    Some((name, rest_offset + name_len + spaces))
}

fn top_level_assign(arg: &str) -> Option<usize> {
    let b = arg.as_bytes();
    let (mut depth, mut quote, mut escaped) = (0i32, None, false);
    for (i, &c) in b.iter().enumerate() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            b'\'' | b'"' => quote = Some(c),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = (depth - 1).max(0),
            b'=' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// Harvest only literal arguments that flow into a parameter rendered by a
/// screen's `text` widget. The synthetic pointer deliberately cannot be spliced;
/// export translates whole values after interpolation, or before indexed glyph
/// rendering for `screenchars#` units.
fn harvest_screen_call_arguments(files: &[(String, String)], out: &mut Vec<TransUnit>) {
    let specs = screen_display_specs(files);
    if specs.is_empty() {
        return;
    }
    let mut seen: HashSet<String> = out
        .iter()
        .filter(|u| u.kind == UnitKind::Term)
        .map(|u| u.source.clone())
        .collect();
    let mut indexed_seen = HashSet::new();
    for (file, content) in files {
        let mut offset = 0usize;
        for line in content.split_inclusive('\n') {
            let line_start = offset;
            offset += line.len();
            let raw = line.strip_suffix('\n').unwrap_or(line);
            let raw = raw.strip_suffix('\r').unwrap_or(raw);
            let trimmed = raw.trim_start();
            let indent = raw.len() - trimmed.len();
            let Some((name, open)) = screen_invocation(trimmed) else {
                continue;
            };
            let Some(spec) = specs.get(name) else {
                continue;
            };
            let Some(close) = matching_paren(trimmed, open) else {
                continue;
            };
            let args = &trimmed[open + 1..close];
            let mut positional = 0usize;
            for (a, z) in top_level_arg_spans(args) {
                let original = &args[a..z];
                let leading = original.len() - original.trim_start().len();
                let arg = original.trim();
                if arg.is_empty() {
                    continue;
                }
                let (param, value, value_offset) = if let Some(eq) = top_level_assign(arg) {
                    let key = arg[..eq].trim();
                    let tail = &arg[eq + 1..];
                    let ws = tail.len() - tail.trim_start().len();
                    (key, tail.trim_start(), eq + 1 + ws)
                } else {
                    let Some(param) = spec.params.get(positional) else {
                        break;
                    };
                    positional += 1;
                    (param.as_str(), arg, 0)
                };
                if !spec.displayed.contains(param)
                    || !(value.starts_with('"') || value.starts_with('\''))
                {
                    continue;
                }
                let Some((rel, len, after)) = first_string(value) else {
                    continue;
                };
                if !value[after..].trim().is_empty() || len == 0 {
                    continue;
                }
                let source = &value[rel..rel + len];
                let indexed = spec.indexed.contains(param);
                let fresh = if indexed {
                    indexed_seen.insert((name.to_string(), param.to_string(), source.to_string()))
                } else {
                    seen.insert(source.to_string())
                };
                if !display_text_ok(source) || !fresh {
                    continue;
                }
                let abs = line_start + indent + open + 1 + a + leading + value_offset + rel;
                out.push(
                    TransUnit::new(
                        file,
                        if indexed {
                            format!("screenchars#{name}#{param}#{abs}:{len}")
                        } else {
                            format!("screenarg#{abs}:{len}")
                        },
                        UnitKind::Term,
                        source,
                    )
                    .with_context(Some(format!("screen {name}"))),
                );
            }
        }
    }
}

/// Every `.rpy` at or under `dir` (a plain recursive walk — unlike [`collect_source_scripts`],
/// which skips `tl/`, this is used *on* a `tl/<lang>/` subtree).
fn rpy_files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().and_then(|x| x.to_str()) == Some("rpy") {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

/// Select a usable `tl/<lang>/` source. A requested source language wins when
/// present; otherwise the fallback order is English, Japanese, then Chinese.
/// Only loose `.rpy` trees that cover more than Ren'Py's SDK `common.rpy` qualify.
fn preferred_tl_source(dir: &Path, requested_lang: Option<&str>) -> Option<(String, PathBuf)> {
    let tl = dir.join("tl");
    let mut cands: Vec<(u8, String, PathBuf)> = std::fs::read_dir(&tl)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_string();
            let rank = super::source_lang_rank(&name)?; // only en/ja/zh
            let rpys = rpy_files_under(&p);
            if rpys.is_empty() {
                return None; // needs loose .rpy to read from
            }
            // A tree that is *only* `common.rpy` is the Ren'Py SDK's own UI strings
            // ("Are you sure you want to quit?", …), not the game's text — a game
            // whose base language is this one ships it as a matter of course. Never
            // a source tree.
            if rpys
                .iter()
                .all(|f| f.file_name() == Some("common.rpy".as_ref()))
            {
                return None;
            }
            Some((rank, name, p))
        })
        .collect();
    let requested_rank = requested_lang
        .filter(|lang| !lang.eq_ignore_ascii_case("auto"))
        .and_then(super::source_lang_rank);
    cands.sort_by(|a, b| {
        let a_requested = Some(a.0) == requested_rank;
        let b_requested = Some(b.0) == requested_rank;
        b_requested
            .cmp(&a_requested)
            .then(a.0.cmp(&b.0))
            .then(a.1.cmp(&b.1))
    });
    cands.into_iter().next().map(|(_, name, p)| (name, p))
}

/// Which part of a `translate <lang> …:` block we're inside.
enum TlBlock {
    /// A `translate <lang> <id>:` dialogue block — its say line is translatable.
    Dialogue,
    /// A `translate <lang> strings:` block — each `new "…"` is translatable.
    Strings,
    /// A `translate <lang> python:` / `style …:` block, or none — no text.
    Other,
}

/// Extract the translatable **English (etc.) source** strings from one `tl/<src>/`
/// file: the say line inside each `translate <src> <id>:` block, and each `new "…"`
/// inside a `translate <src> strings:` block. Byte-span pointers into this file, so
/// export splices the translation back in and retags the block to the target locale.
/// The commented original (`# c "…"`) is left untouched, while each `old "…"` key is
/// collected into `old_seen` — those are the base-script strings the tree *covers*,
/// which the auto tl-source merge uses to keep uncovered base menu captions out of
/// duplicate territory (see [`merge_auto_tl_source`]).
/// Auto tl-source merge: the tree stays the story's primary source, plus
/// base-script Terms (bare/dynamic screen labels) and menu captions the tree
/// doesn't cover — City Lights ships its replay menus as base-script Chinese
/// literals while the dialogue is English, so without the caption the choice
/// can never be translated (and it renders as tofu once fonts are remapped).
/// `tree_olds` (the strings-block `old` keys) marks captions the tree already
/// covers, so those don't arrive as a second, wrong-language duplicate. Base
/// dialogue/names stay out: mixing those would duplicate the story in two
/// languages. Explicit source selections remain strict and skip this merge.
fn merge_auto_tl_source(
    mut tl_units: Vec<TransUnit>,
    units: Vec<TransUnit>,
    tree_olds: &HashSet<String>,
) -> Vec<TransUnit> {
    tl_units.extend(units.into_iter().filter(|u| match u.kind {
        UnitKind::Term => true,
        UnitKind::Choice => !tree_olds.contains(&u.source),
        _ => false,
    }));
    tl_units
}

/// True for a `strftime`/date-time or bare-`%` format template. Translating one
/// can put Thai (or any non-ASCII) text into a value `time.strftime` later
/// encodes with the C locale; on Windows that raises `UnicodeEncodeError` (the
/// save-slot crash in Ren'Py's `FileTime`). `{#file_time}` is Ren'Py's explicit
/// timestamp marker, and a string that is only conversion fields (`%02d`, `%s`)
/// is machinery the game substitutes into.
fn is_format_template(source: &str) -> bool {
    let text = source.trim();
    if text.contains("{#file_time}") {
        return true;
    }
    let bytes = text.as_bytes();
    let mut codes = 0;
    let mut specs = 0;
    let mut words = 0;
    let mut in_word = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(len) = percent_conversion(bytes, i) {
                if len > 2 {
                    // `%02d`, `%.2f`, `%(name)s` — a printf field, never a
                    // `strftime` one.
                    specs += 1;
                } else if bytes[i + 1] != b'%' {
                    specs += 1;
                    if is_strftime_code(bytes[i + 1]) {
                        codes += 1;
                    }
                }
                i += len;
                in_word = false;
                continue;
            }
        }
        if bytes[i].is_ascii_alphabetic() {
            if !in_word {
                words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
        i += 1;
    }
    // Nothing but conversion fields and punctuation (`%02d`, `%m/%d/%Y`, `%s`)
    // is formatting machinery, not prose. Prose that merely carries a field
    // (`Level %d`, `50% off`) keeps its words and stays translatable.
    (specs > 0 && words == 0) || (codes >= 2 && words <= 3)
}

/// True for a `strftime`/`time.strftime` conversion letter.
fn is_strftime_code(b: u8) -> bool {
    matches!(
        b,
        b'a' | b'A'
            | b'b'
            | b'B'
            | b'c'
            | b'd'
            | b'D'
            | b'e'
            | b'F'
            | b'g'
            | b'G'
            | b'h'
            | b'H'
            | b'I'
            | b'j'
            | b'k'
            | b'l'
            | b'm'
            | b'M'
            | b'n'
            | b'p'
            | b'P'
            | b'r'
            | b'R'
            | b's'
            | b'S'
            | b't'
            | b'T'
            | b'u'
            | b'U'
            | b'V'
            | b'w'
            | b'W'
            | b'x'
            | b'X'
            | b'y'
            | b'Y'
            | b'z'
            | b'Z'
    )
}

/// Length in bytes of the `%` conversion starting at `bytes[i]`, if any.
/// Accepts both `strftime` fields (`%A`, `%d`) and printf fields (`%02d`,
/// `%s`, `%.2f`, `%(name)s`) so a template made only of them is recognisable.
fn percent_conversion(bytes: &[u8], i: usize) -> Option<usize> {
    debug_assert_eq!(bytes[i], b'%');
    let mut j = i + 1;
    if j >= bytes.len() {
        return None;
    }
    if bytes[j] == b'%' {
        return Some(2);
    }
    if bytes[j] == b'(' {
        j += 1 + bytes[j..].iter().position(|b| *b == b')')?;
    }
    while j < bytes.len() && matches!(bytes[j], b'-' | b'+' | b' ' | b'#' | b'0') {
        j += 1;
    }
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'.' {
        j += 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
    }
    if j >= bytes.len() || !bytes[j].is_ascii_alphabetic() {
        return None;
    }
    Some(j + 1 - i)
}

/// Drop date/time format templates from an extraction pass so a later export
/// cannot inject translated prose into a `strftime` value.
fn without_format_templates(units: Vec<TransUnit>) -> Vec<TransUnit> {
    units
        .into_iter()
        .filter(|unit| !is_format_template(&unit.source))
        .collect()
}

fn extract_from_tl(
    file: &str,
    src_lang: &str,
    content: &str,
    out: &mut Vec<TransUnit>,
    old_seen: &mut HashSet<String>,
) {
    let header = format!("translate {src_lang} ");
    let mut block = TlBlock::Other;
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let raw = line.strip_suffix('\n').unwrap_or(line);
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = raw.trim_start();
        let indent = raw.len() - trimmed.len();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // A block header sits at column 0; anything else at column 0 ends the block.
        if indent == 0 {
            block = match trimmed.strip_prefix(header.as_str()).map(str::trim) {
                Some(rest) if rest.starts_with("strings") => TlBlock::Strings,
                Some(rest) if rest.starts_with("python") || rest.starts_with("style") => {
                    TlBlock::Other
                }
                Some(_) => TlBlock::Dialogue, // translate <src> <id>:
                None => TlBlock::Other,
            };
            continue;
        }

        match block {
            TlBlock::Strings if trimmed.starts_with("new ") => {
                if let Some((rel, len, _)) = first_string(raw) {
                    if len > 0 {
                        let abs = line_start + rel;
                        out.push(TransUnit::new(
                            file,
                            format!("{abs}:{len}"),
                            UnitKind::Term,
                            &raw[rel..rel + len],
                        ));
                    }
                }
            }
            TlBlock::Strings if trimmed.starts_with("old ") => {
                if let Some((rel, len, _)) = first_string(raw) {
                    if len > 0 {
                        old_seen.insert(raw[rel..rel + len].to_string());
                    }
                }
            }
            TlBlock::Dialogue => {
                // Only the say line is dialogue; skip voice/nvl/show/… inside the block.
                if is_line_skip(first_token(trimmed)) {
                    continue;
                }
                let Some((rel, len, after)) = first_string(raw) else {
                    continue;
                };
                // Two-argument say: `"Speaker" "line"` — the 2nd string is the line.
                let rest2 = raw[after..].trim_start();
                if rest2.starts_with('"') || rest2.starts_with('\'') {
                    if let Some((r2, l2, _)) = first_string(&raw[after..]) {
                        if l2 > 0 {
                            let start = after + r2;
                            let abs = line_start + start;
                            let speaker = raw[rel..rel + len].to_string();
                            out.push(
                                TransUnit::new(
                                    file,
                                    format!("{abs}:{l2}"),
                                    UnitKind::Dialogue,
                                    &raw[start..start + l2],
                                )
                                .with_context(Some(speaker)),
                            );
                        }
                    }
                } else if len > 0 {
                    let abs = line_start + rel;
                    let prefix = raw[indent..rel - 1].trim();
                    let tok = first_token(prefix);
                    let speaker = if tok.is_empty() || tok == "extend" {
                        None
                    } else {
                        Some(tok.to_string())
                    };
                    out.push(
                        TransUnit::new(
                            file,
                            format!("{abs}:{len}"),
                            UnitKind::Dialogue,
                            &raw[rel..rel + len],
                        )
                        .with_context(speaker),
                    );
                }
            }
            _ => {}
        }
    }
}

/// Editor functions that rewrite .rpy scripts expose diagnostics, not game text.
fn script_editor_ranges(content: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut current: Option<(usize, usize, String)> = None;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if !trimmed.trim().is_empty()
            && !trimmed.starts_with('#')
            && current.as_ref().is_some_and(|(_, base, _)| indent <= *base)
        {
            if let Some((start, _, body)) = current.take() {
                if body.contains(".rpy")
                    && (body.contains(".writelines(") || body.contains(".write("))
                {
                    ranges.push((start, offset));
                }
            }
        }
        if current.is_none() && trimmed.starts_with("def ") {
            current = Some((offset, indent, String::new()));
        }
        if let Some((_, _, body)) = current.as_mut() {
            body.push_str(line);
        }
        offset += line.len();
    }
    if let Some((start, _, body)) = current {
        if body.contains(".rpy") && (body.contains(".writelines(") || body.contains(".write(")) {
            ranges.push((start, offset));
        }
    }
    ranges
}

fn extract_rpy(file: &str, content: &str, out: &mut Vec<TransUnit>, py_seen: &mut HashSet<String>) {
    harvest_joined_names(file, content, py_seen, out);
    let editor_ranges = script_editor_ranges(content);
    let mut skip_indent: Option<(usize, SkipKind)> = None;
    let mut skip_expr_depth: i32 = 0; // open brackets of a multi-line define/default/$
                                      // Open brackets inside the *current* skipped block. A python block's dict or list
                                      // may close its brace back at column 0 (hand-formatted code does this), and
                                      // indent alone would then read that line as the end of the block — silently
                                      // dropping every display string in the rest of it.
    let mut block_expr_depth: i32 = 0;
    let mut seen: HashSet<usize> = HashSet::new(); // inner-start offsets already taken
    let mut offset = 0usize; // byte offset of the current line within the file

    for line in content.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();

        let raw = line.strip_suffix('\n').unwrap_or(line);
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = raw.trim_start();
        let indent = raw.len() - trimmed.len();

        if editor_ranges
            .iter()
            .any(|&(start, end)| line_start >= start && line_start < end)
        {
            continue;
        }

        // Blank/comment lines carry no text and never close a skipped block.
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // `_("...")` strings are explicit and translatable even inside skipped
        // (screen/python) blocks, so harvest them before any skip logic.
        for (rel, len) in gettext_spans(raw) {
            let abs = line_start + rel;
            if seen.insert(abs) {
                out.push(TransUnit::new(
                    file,
                    format!("{abs}:{len}"),
                    UnitKind::Term,
                    &raw[rel..rel + len],
                ));
            }
        }

        // A multi-line define/default/$ (a Python dict/Character(...) spanning
        // lines) — its bare strings are colour values, dict keys, asset paths…
        // except display text (quest names/objectives), which the python harvest
        // picks out. Any `_()` strings were already harvested above.
        let delta = bracket_delta(raw);
        if skip_expr_depth > 0 {
            skip_expr_depth = (skip_expr_depth + delta).max(0);
            harvest_python_line(file, raw, line_start, &mut seen, py_seen, out);
            continue;
        }

        // Leaving a skipped block? A line at or below its indent ends it, and is
        // then processed normally for bare say/menu strings. Inside the block,
        // screen/python bodies still yield display strings.
        if let Some((si, kind)) = skip_indent {
            // A line at or below the block's indent still belongs to it while an
            // expression opened inside is unclosed — the stray `}` at column 0 that
            // ends a hand-indented dict is a continuation, not the block's end.
            if indent > si || block_expr_depth > 0 {
                block_expr_depth = (block_expr_depth + delta).max(0);
                match kind {
                    SkipKind::Python => {
                        harvest_python_line(file, raw, line_start, &mut seen, py_seen, out)
                    }
                    SkipKind::Screen => {
                        if trimmed.starts_with('$')
                            || first_token(trimmed) == "default"
                            || screen_text_carrier(trimmed)
                        {
                            harvest_python_line(file, raw, line_start, &mut seen, py_seen, out);
                        } else if let Some(arg) = screen_text_arg(trimmed) {
                            harvest_screen_literal(
                                file, raw, indent, arg, line_start, &mut seen, out,
                            );
                        }
                    }
                    SkipKind::Other => {}
                }
                continue;
            }
            skip_indent = None;
            block_expr_depth = 0;
        }
        if let Some(kind) = block_skip_kind(trimmed) {
            skip_indent = Some((indent, kind));
            block_expr_depth = 0;
            continue;
        }
        let first = first_token(trimmed);
        if is_line_skip(first) {
            // Inline python (`$ …`), define/default values and a screen invoked
            // with arguments can hold display strings (quest names, notify
            // messages, a dialog's body + title) — harvest before skipping.
            // `call screen notify_dialog("…", title="…")` is a `call`, so without
            // this the whole popup stays in the source language.
            let screen_call = (first == "call" || first == "show")
                && first_token(trimmed[first.len()..].trim_start()) == "screen";
            if trimmed.starts_with('$') || first == "define" || first == "default" || screen_call {
                // A list of display words (weekdays, times of day) is reached only by
                // replacing the store value — `pylist#<var>#<index>`, applied by the
                // zzz `translate <lang> python:` block, never spliced.
                if let Some((var, items)) = string_list_define(trimmed) {
                    for (i, s) in items.iter().enumerate() {
                        out.push(TransUnit::new(
                            file,
                            format!("pylist#{var}#{i}"),
                            UnitKind::Term,
                            s,
                        ));
                    }
                }
                harvest_python_line(file, raw, line_start, &mut seen, py_seen, out);
            }
            // If the statement opens brackets, it continues on the next lines.
            if delta > 0 {
                skip_expr_depth = delta;
            }
            continue;
        }

        let Some((inner_rel, inner_len, after_close)) = first_string(raw) else {
            continue;
        };
        if inner_len == 0 {
            continue;
        }

        // Two-argument say: `"Speaker" "dialogue"`. The first string is the
        // speaker name (not translatable), the real line is the second string.
        let rest = raw[after_close..].trim_start();
        if rest.starts_with('"') || rest.starts_with('\'') {
            if let Some((rel2, len2, _)) = first_string(&raw[after_close..]) {
                let abs2 = line_start + after_close + rel2;
                if len2 > 0 && seen.insert(abs2) {
                    let speaker = raw[inner_rel..inner_rel + inner_len].to_string();
                    let start = after_close + rel2;
                    let source = &raw[start..start + len2];
                    out.push(
                        TransUnit::new(file, format!("{abs2}:{len2}"), UnitKind::Dialogue, source)
                            .with_context(Some(speaker)),
                    );
                }
            }
            continue;
        }

        let abs = line_start + inner_rel;
        // Already harvested as a `_()` string on this line — don't double-count.
        if !seen.insert(abs) {
            continue;
        }
        let source = &raw[inner_rel..inner_rel + inner_len];
        if source.starts_with('#') {
            continue;
        }

        // A trailing `:` marks a menu choice.
        let after = raw[after_close..].trim();
        let is_choice = after.trim_end().ends_with(':');

        // The text before the opening quote is the speaker, when present.
        let prefix = raw[indent..inner_rel - 1].trim();

        // A real menu choice starts with the quote (empty prefix). A trailing `:`
        // after a NON-empty prefix is a control-flow header whose string is Python
        // code, not dialogue — `if`/`elif`/`while`/`for … "code":` (e.g.
        // `elif selected in areas["House"]:`). Translating it corrupts dict keys /
        // comparisons and crashes the game at runtime, so skip it.
        if is_choice && !prefix.is_empty() {
            continue;
        }

        let speaker = if is_choice || prefix.is_empty() {
            None
        } else {
            let tok = first_token(prefix);
            if tok == "extend" || tok.is_empty() {
                None
            } else {
                Some(tok.to_string())
            }
        };

        let kind = if is_choice {
            // A caption that is *only* interpolation tags ("[first_text]") is a
            // template several different runtime strings flow through —
            // translating it would retag every option identically. Only captions
            // carrying literal text can be translated safely.
            if strip_interp_tags(source).trim().is_empty() {
                continue;
            }
            UnitKind::Choice
        } else {
            UnitKind::Dialogue
        };
        out.push(
            TransUnit::new(file, format!("{abs}:{inner_len}"), kind, source).with_context(speaker),
        );
    }
}

/// Remove `[tag]` interpolations from `s` so a caption that is nothing but
/// tags can be detected. `[[` is a literal bracket, not a tag.
fn strip_interp_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '[' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            out.push('[');
            continue;
        }
        for c2 in chars.by_ref() {
            if c2 == ']' {
                break;
            }
        }
    }
    out
}

/// A Python identifier: non-empty, `[A-Za-z_][A-Za-z0-9_]*`.
fn is_ident(s: &str) -> bool {
    let mut cs = s.chars();
    match cs.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Position of a simple assignment `=` in `s` — the first `=` that isn't part of
/// `==`, `<=`, `>=`, `!=`, `+=`, … so `if x == y` / `a += 1` don't look like one.
fn assign_eq(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'=' && b.get(i + 1) != Some(&b'=') {
            let prev = if i == 0 { b' ' } else { b[i - 1] };
            if !matches!(
                prev,
                b'!' | b'<' | b'>' | b'=' | b'+' | b'-' | b'*' | b'/' | b'%'
            ) {
                return Some(i);
            }
        }
    }
    None
}

/// Extract the display names of `Character(...)` definitions so they can be
/// translated. Ren'Py's `translate` never touches a bare `define c = Character("…")`
/// or its `name_var = "…"` (they aren't say-statements or `_()` strings), so a
/// Japanese name stays Japanese — and turns to tofu boxes once its font is remapped to
/// a Thai-only face. Each is surfaced as a [`UnitKind::Name`] unit keyed
/// (`pointer = "name#<char>"`, `context = <char>`) to the character's variable, and
/// [`setup_language`] re-defines that character with the translation on export.
///
/// Handles both shapes seen in the wild — `Character("literal", …)` and
/// `Character(name_var, …)` with `name_var = "literal"` (possibly in another file).
/// Skips `Character(_("…"))` (already translatable via the strings path), `None`, and
/// interpolated `"[var]"` names.
#[derive(Debug, Clone)]
struct CharacterDefinition {
    file: String,
    name: String,
    /// Names declared as `Character(_("…"))` are already collected through
    /// Ren'Py's string translation table, so they need no standalone Name unit.
    gettext: bool,
}

/// Resolve each `define <speaker> = Character(...)` to the human-readable display
/// name. This is shared by Name extraction and dialogue-speaker presentation.
fn character_definitions(files: &[(String, String)]) -> HashMap<String, CharacterDefinition> {
    // Pass 1: every simple `<ident> = "literal"` assignment → (file, literal). The RHS
    // must be exactly one quoted string (a plain string-valued variable).
    let mut vars: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    for (file, content) in files {
        for raw in content.lines() {
            let t = raw.trim_start();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let body = t
                .strip_prefix("define ")
                .or_else(|| t.strip_prefix("default "))
                .unwrap_or(t);
            let Some(eq) = assign_eq(body) else { continue };
            let ident = body[..eq].trim();
            if !is_ident(ident) {
                continue;
            }
            let rhs = body[eq + 1..].trim_start();
            if !(rhs.starts_with('"') || rhs.starts_with('\'')) {
                continue;
            }
            let Some((ir, il, after)) = first_string(rhs) else {
                continue;
            };
            let tail = rhs[after..].trim_start();
            if !tail.is_empty() && !tail.starts_with('#') {
                continue; // RHS is more than a lone string — not a name variable
            }
            vars.entry(ident.to_string())
                .or_insert_with(|| (file.clone(), rhs[ir..ir + il].to_string()));
        }
    }

    // Pass 2: `define <char> = Character(<first arg>, …)`.
    let mut out = HashMap::new();
    for (file, content) in files {
        for raw in content.lines() {
            let t = raw.trim_start();
            let Some(after) = t.strip_prefix("define ") else {
                continue;
            };
            let Some(eq) = after.find('=') else { continue };
            let cident = after[..eq].trim();
            if !is_ident(cident) || out.contains_key(cident) {
                continue;
            }
            let rhs = after[eq + 1..].trim_start();
            let Some(rest) = rhs.strip_prefix("Character") else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(args) = rest.strip_prefix('(').map(str::trim_start) else {
                continue;
            };
            let (name_file, name, gettext) = if let Some(gettext_args) = args.strip_prefix("_(") {
                let Some((ir, il, _)) = first_string(gettext_args) else {
                    continue;
                };
                if il == 0 {
                    continue;
                }
                (file.clone(), gettext_args[ir..ir + il].to_string(), true)
            } else if args.starts_with('"') || args.starts_with('\'') {
                let Some((ir, il, _)) = first_string(args) else {
                    continue;
                };
                if il == 0 {
                    continue;
                }
                (file.clone(), args[ir..ir + il].to_string(), false)
            } else {
                let arg = args
                    .split([',', ')', ' ', '\t'])
                    .next()
                    .unwrap_or("")
                    .trim();
                if !is_ident(arg) || arg == "None" {
                    continue;
                }
                match vars.get(arg) {
                    Some((f, txt)) => (f.clone(), txt.clone(), false),
                    None => continue,
                }
            };
            if name.trim().is_empty() || name.starts_with('[') {
                continue; // empty or interpolated "[var]" — nothing to translate
            }
            out.insert(
                cident.to_string(),
                CharacterDefinition {
                    file: name_file,
                    name,
                    gettext,
                },
            );
        }
    }
    out
}

fn extract_character_names_from_defs(
    defs: &HashMap<String, CharacterDefinition>,
    out: &mut Vec<TransUnit>,
) {
    for (cident, def) in defs {
        if def.gettext {
            continue;
        }
        out.push(
            TransUnit::new(
                &def.file,
                format!("name#{cident}"),
                UnitKind::Name,
                &def.name,
            )
            .with_context(Some(cident.to_string())),
        );
    }
}

#[cfg(test)]
fn extract_character_names(files: &[(String, String)], out: &mut Vec<TransUnit>) {
    extract_character_names_from_defs(&character_definitions(files), out);
}

/// Turn implementation identifiers on dialogue units into a readable UI/prompt label,
/// preserving the original identifier in parentheses for debugging and traceability.
fn remap_speaker_contexts(units: &mut [TransUnit], defs: &HashMap<String, CharacterDefinition>) {
    for unit in units {
        if unit.kind != UnitKind::Dialogue {
            continue;
        }
        let Some(code) = unit.context.as_deref() else {
            continue;
        };
        let Some(def) = defs.get(code) else { continue };
        let name = def.name.trim();
        if !name.is_empty() && name != code {
            unit.context = Some(format!("{name} ({code})"));
        }
    }
}

/// One Ren'Py say statement, located and identified for `tl/<lang>/` output.
#[derive(Debug, Clone)]
pub struct DiaBlock {
    /// The translation identifier Ren'Py will look this line up by.
    pub identifier: String,
    /// Byte span `(start, len)` of the say's inner text — matches the `TransUnit`
    /// pointer so the DB translation can be found.
    pub what_start: usize,
    pub what_len: usize,
    /// Everything on the say line except the text, so the translated line can be
    /// rebuilt as `<prefix> "<translation>"<suffix>`.
    pub prefix: String,
    pub suffix: String,
    /// 1-based source line (for the tl file's location comment).
    pub line: usize,
}

/// Parse each say statement in a `.rpy`, assigning the Ren'Py translation
/// identifier (`label_<md5>` with `_N` collision suffixes). Mirrors
/// [`extract_rpy`]'s say detection exactly so the byte spans line up with the
/// extracted `TransUnit`s, then adds label tracking + `get_code` hashing.
///
/// Menu choices and `_()` strings are NOT returned here — Ren'Py translates
/// those through the string-translation (`translate <lang> strings:`) path.
pub fn dialogue_blocks(content: &str) -> Vec<DiaBlock> {
    let mut skip_indent: Option<usize> = None;
    let mut skip_expr_depth: i32 = 0;
    let mut seen: HashSet<usize> = HashSet::new();
    let mut offset = 0usize;
    let mut line_no = 0usize;

    let mut label: Option<String> = None;
    let mut ids = renpy_tl::IdGen::new();
    let mut out: Vec<DiaBlock> = Vec::new();

    for line in content.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        line_no += 1;

        let raw = line.strip_suffix('\n').unwrap_or(line);
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = raw.trim_start();
        let indent = raw.len() - trimmed.len();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // `_()` strings go to the string-translation path — mark their offsets so
        // an `e _("...")` say isn't also emitted as an id-block (matches extract).
        for (rel, _len) in gettext_spans(raw) {
            seen.insert(line_start + rel);
        }

        let delta = bracket_delta(raw);
        if skip_expr_depth > 0 {
            skip_expr_depth = (skip_expr_depth + delta).max(0);
            continue;
        }

        if let Some(si) = skip_indent {
            if indent > si {
                continue;
            }
            skip_indent = None;
        }
        if block_skip_kind(trimmed).is_some() {
            skip_indent = Some(indent);
            continue;
        }
        if is_line_skip(first_token(trimmed)) {
            // Track the current label for identifier prefixes. A `_`-prefixed
            // label is an "alternate" and does not change the base label.
            if first_token(trimmed) == "label" {
                if let Some(name) = label_name(trimmed) {
                    if !name.starts_with('_') {
                        label = Some(name);
                    }
                }
            }
            if delta > 0 {
                skip_expr_depth = delta;
            }
            continue;
        }

        let Some((inner_rel, inner_len, after_close)) = first_string(raw) else {
            continue;
        };
        if inner_len == 0 {
            continue;
        }

        // Two-argument say `"Speaker" "dialogue"`: who is the encoded speaker
        // string, the translated text is the second string.
        let rest = raw[after_close..].trim_start();
        if rest.starts_with('"') || rest.starts_with('\'') {
            if let Some((rel2, len2, after2)) = first_string(&raw[after_close..]) {
                let abs2 = line_start + after_close + rel2;
                if len2 > 0 && seen.insert(abs2) {
                    let speaker = &raw[inner_rel..inner_rel + inner_len];
                    let start = after_close + rel2;
                    let what = &raw[start..start + len2];
                    let suffix = raw[after_close + after2..].to_string();
                    let say = build_say(renpy_tl::encode_say_string(speaker), what, &suffix);
                    let id = ids.unique(label.as_deref(), &renpy_tl::digest(&[say]));
                    out.push(DiaBlock {
                        identifier: id,
                        what_start: abs2,
                        what_len: len2,
                        prefix: raw[indent..start].to_string(),
                        suffix,
                        line: line_no,
                    });
                }
            }
            continue;
        }

        let abs = line_start + inner_rel;
        if !seen.insert(abs) {
            continue;
        }

        // A trailing `:` marks a menu choice → string-translation path, not a say.
        let after = raw[after_close..].trim();
        if after.trim_end().ends_with(':') {
            continue;
        }

        let prefix_txt = raw[indent..inner_rel - 1].trim();
        if first_token(prefix_txt) == "extend" {
            // `extend` continues the previous say; Ren'Py still gives it its own
            // id from get_code with who="extend".
        }
        let what = &raw[inner_rel..inner_rel + inner_len];
        let suffix = raw[after_close..].to_string();
        let say = build_say_from_prefix(prefix_txt, what, &suffix);
        let id = ids.unique(label.as_deref(), &renpy_tl::digest(&[say]));
        out.push(DiaBlock {
            identifier: id,
            what_start: abs,
            what_len: inner_len,
            prefix: raw[indent..inner_rel].to_string(),
            suffix,
            line: line_no,
        });
    }
    out
}

/// The label name from a `label NAME(...):` / `label NAME:` line, or None.
fn label_name(trimmed: &str) -> Option<String> {
    let after = trimmed.strip_prefix("label")?;
    let after = after.trim_start();
    let end = after
        .find(|c: char| c == ':' || c == '(' || c.is_whitespace())
        .unwrap_or(after.len());
    let name = &after[..end];
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Build a [`Say`] whose `who` is already known (e.g. a two-arg speaker string).
fn build_say(who: String, what: &str, suffix: &str) -> Say {
    let (interact, with_) = parse_suffix(suffix);
    Say {
        who,
        what: what.to_string(),
        interact,
        with_,
        ..Default::default()
    }
}

/// Build a [`Say`] from a normal say's prefix (`who [attrs] [@ temp]`).
fn build_say_from_prefix(prefix: &str, what: &str, suffix: &str) -> Say {
    let mut toks = prefix.split_whitespace();
    let who = toks.next().unwrap_or("").to_string();
    let mut attributes = Vec::new();
    let mut temporary_attributes = Vec::new();
    let mut in_temp = false;
    for t in toks {
        if t == "@" {
            in_temp = true;
        } else if let Some(rest) = t.strip_prefix('@') {
            in_temp = true;
            temporary_attributes.push(rest.to_string());
        } else if in_temp {
            temporary_attributes.push(t.to_string());
        } else {
            attributes.push(t.to_string());
        }
    }
    let (interact, with_) = parse_suffix(suffix);
    Say {
        who,
        attributes,
        temporary_attributes,
        what: what.to_string(),
        interact,
        with_,
        ..Default::default()
    }
}

/// Pull `nointeract` and a `with <expr>` clause out of a say's trailing text.
fn parse_suffix(suffix: &str) -> (bool, Option<String>) {
    let s = suffix.trim();
    let mut interact = true;
    let mut with_ = None;
    if let Some(pos) = s.find("with ") {
        // `with` must be a standalone word.
        let before_ok = pos == 0 || s.as_bytes()[pos - 1] == b' ';
        if before_ok {
            with_ = Some(s[pos + 5..].trim().to_string());
        }
    }
    for t in s.split_whitespace() {
        if t == "nointeract" {
            interact = false;
        }
    }
    (interact, with_)
}

// ---------------------------------------------------------------------------
// tl/<language>/ export (the game's own Ren'Py generates the skeleton; we fill it)
// ---------------------------------------------------------------------------

/// Outcome of a `tl/<lang>/` export.
pub struct TlExport {
    /// Number of `tl/<lang>/` files written.
    pub files: usize,
    /// The `tl/<lang>/` directory that was filled.
    pub dir: PathBuf,
}

/// Read player-facing SDK strings during extraction, before translation starts.
/// Use synthetic pointers so neither injection nor tl-source selection can treat
/// SDK files as game scripts. The SDK is read-only, and exports never add units.
fn harvest_common_ui(root: &Path, game: &Path, units: &mut Vec<TransUnit>) -> Result<()> {
    let bundle = if root == game {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    let common = bundle.join("renpy/common");
    // An allowlist keeps developer tools (director, console, error handling,
    // GUI/speech-bubble editors) out without guessing from the displayed words.
    const PLAYER_UI: &[&str] = &[
        "00accessibility.rpy",
        "00action_file.rpy",
        "00action_other.rpy",
        "00gallery.rpy",
        "00gamepad.rpy",
        "00gltest.rpy",
        "00iap.rpy",
        "00keymap.rpy",
        "00library.rpy",
        "00preferences.rpy",
        "00sync.rpy",
        "00translation.rpy",
        "00updater.rpy",
    ];
    let mut seen: HashSet<String> = units.iter().map(|u| u.source.clone()).collect();
    for name in PLAYER_UI {
        let path = common.join(name);
        if !path.is_file() {
            continue;
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let file = format!("renpy/common/{name}");
        let mut offset = 0;
        for line in content.split_inclusive('\n') {
            if !line.trim_start().starts_with('#') {
                for (rel, len) in gettext_spans_with_markers(line, true) {
                    let source = &line[rel..rel + len];
                    if display_text_ok(source) && seen.insert(source.to_string()) {
                        units.push(TransUnit::new(
                            &file,
                            format!("str#{}:{len}", offset + rel),
                            UnitKind::Term,
                            source,
                        ));
                    }
                }
            }
            offset += line.len();
        }
    }
    Ok(())
}

/// Translate indexed screen text as a whole before the screen splits it into
/// glyphs. Scope values are restored even on errors, preserving saves and locales.
fn append_screen_character_hook(data_dir: &Path, lang: &str, units: &[TransUnit]) -> Result<()> {
    let mut pairs: BTreeMap<(String, String), BTreeMap<String, String>> = BTreeMap::new();
    for unit in units {
        let Some(rest) = unit.pointer.strip_prefix("screenchars#") else {
            continue;
        };
        let parts: Vec<_> = rest.split('#').collect();
        if parts.len() != 3
            || !is_ident(parts[0])
            || !is_ident(parts[1])
            || !unit.status.is_applied()
        {
            continue;
        }
        let Some(tr) = unit.translation.as_deref().filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        pairs
            .entry((parts[0].to_string(), parts[1].to_string()))
            .or_default()
            .insert(unescape_rpy(&unit.source), renpy_tl::decode_escapes(tr));
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let path = data_dir.join(GENERATED_RPY);
    let mut content = std::fs::read_to_string(&path)?;
    content.push_str("\ninit 999 python:\n    _rpgtl_screen_chars = {\n");
    for ((screen, param), values) in pairs {
        content.push_str(&format!("        (\"{screen}\", \"{param}\"): {{\n"));
        for (old, new) in values {
            content.push_str(&format!(
                "            \"{}\": \"{}\",\n",
                renpy_tl::quote_unicode(&old),
                renpy_tl::quote_unicode(&new)
            ));
        }
        content.push_str("        },\n");
    }
    content.push_str("    }\n");
    content.push_str(&format!("    _rpgtl_screen_chars_lang = \"{lang}\"\n"));
    content.push_str(
        r#"    from renpy.sl2.slast import SLScreen as _rpgtl_SLScreen
    if not hasattr(_rpgtl_SLScreen, '_rpgtl_original_execute'):
        _rpgtl_SLScreen._rpgtl_original_execute = _rpgtl_SLScreen.execute
    def _rpgtl_screen_chars_execute(_screen, _context):
        _originals = {}
        try:
            if _preferences.language == _rpgtl_screen_chars_lang:
                for (_name, _param), _values in _rpgtl_screen_chars.items():
                    if _screen.name != _name:
                        continue
                    _value = _context.scope.get(_param)
                    if isinstance(_value, (str, type(u""))) and _value in _values:
                        _originals[_param] = _value
                        _context.scope[_param] = _values[_value]
            return _rpgtl_SLScreen._rpgtl_original_execute(_screen, _context)
        finally:
            _context.scope.update(_originals)
    _rpgtl_SLScreen.execute = _rpgtl_screen_chars_execute
"#,
    );
    write_atomic(&path, content.as_bytes())?;
    Ok(())
}

/// The default multiplier for the bundled Thai face. Sarabun sits slightly taller
/// than most Latin game fonts at the same point size, so 90% is the safest fit.
pub const DEFAULT_THAI_FONT_SCALE: u8 = 90;
pub const MIN_THAI_FONT_SCALE: u8 = 70;
pub const MAX_THAI_FONT_SCALE: u8 = 120;

/// Reject a font scale that would make exported Ren'Py invalid or impractical.
/// The value is later emitted as a Rust-formatted decimal, never user text.
pub fn validate_thai_font_scale(percent: u8) -> Result<u8> {
    if !(MIN_THAI_FONT_SCALE..=MAX_THAI_FONT_SCALE).contains(&percent) {
        return Err(anyhow!(
            "Thai font size must be between {MIN_THAI_FONT_SCALE}% and {MAX_THAI_FONT_SCALE}%"
        ));
    }
    Ok(percent)
}

/// Export translations the Ren'Py-native way: run the game's own bundled Ren'Py
/// to generate the `game/tl/<lang>/` skeleton (so every translation identifier is
/// exactly what Ren'Py expects), then fill it from the project's translations.
/// The source `.rpy` are never touched — Ren'Py won't recompile them, so
/// version/CDS crashes never happen and `<lang>` becomes a selectable in-game
/// language.
///
/// Returns `Ok(None)` if the game has no bundled Ren'Py launcher (the caller then
/// falls back to in-place injection).
pub fn export_tl(
    root: &Path,
    data_dir: &Path,
    units: &[TransUnit],
    target_lang: &str,
    translate_names: bool,
    glossary: &[(String, String)],
) -> Result<Option<TlExport>> {
    export_tl_with_font_scale(
        root,
        data_dir,
        units,
        target_lang,
        translate_names,
        glossary,
        DEFAULT_THAI_FONT_SCALE,
    )
}

/// Same as [`export_tl`], with a validated Thai font multiplier for the generated
/// `zzz_translator.rpy` hook.
pub fn export_tl_with_font_scale(
    root: &Path,
    data_dir: &Path,
    units: &[TransUnit],
    target_lang: &str,
    translate_names: bool,
    glossary: &[(String, String)],
    thai_font_scale: u8,
) -> Result<Option<TlExport>> {
    let thai_font_scale = validate_thai_font_scale(thai_font_scale)?;
    // tl-source mode: the units were read from an existing `tl/<src>/` tree (their file
    // paths live under `tl/`). Produce `tl/<target>/` by retagging that tree — no
    // launcher / `renpy translate` needed, since it already carries the game's ids.
    if let Some(src_lang) = tl_source_lang(units) {
        return export_tl_from_source_with_font_scale(
            data_dir,
            &src_lang,
            units,
            target_lang,
            thai_font_scale,
        )
        .map(Some);
    }
    let Some(exe) = find_launcher(root) else {
        return Ok(None);
    };
    let lang = normalize_lang(target_lang);

    // Compiled-only games carry no source `.rpy` on disk, so Ren'Py's `translate`
    // would emit only the SDK `common.rpy` and leave every line of dialogue
    // untranslated. When the game dir has no source (a compiled-only game whose
    // decompiled `.rpy` were never written, or were lost between import and export —
    // cleaned or re-copied), re-materialize it the same way import does: unpack the
    // `.rpa`, decompile the `.rpyc`, so `translate` sees the game's own scripts.
    // Guarded on "no source present" so a game that already has `.rpy` (shipped or
    // previously decompiled) skips the work — this must not re-decompile every export.
    if collect_source_scripts(data_dir).is_empty() {
        let _ = ensure_unpacked(data_dir);
        let _ = ensure_decompiled(data_dir, root);
    }

    // Remove our own generated file before running the game's Ren'Py. It is written
    // at the END of this function, but `translate` runs the game's init code first —
    // so a `zzz_translator.rpy` from a previous export that this Ren'Py chokes on
    // (a Python 3 call on a Ren'Py 7 game, say) would abort `translate`, and export
    // would die before it could ever write a corrected file. Deleting it first makes
    // that unrecoverable state recoverable: the worst case is one export without the
    // language hook, and the next one restores it.
    let _ = std::fs::remove_file(data_dir.join(GENERATED_RPY));
    let _ = std::fs::remove_file(data_dir.join(format!("{GENERATED_RPY}c")));

    // Generate the skeleton. The `translate` command is headless (returns without
    // launching the game window) and writes `game/tl/<lang>/`.
    let output = Command::new(&exe)
        .arg(root)
        .arg("translate")
        .arg(&lang)
        .output()
        .with_context(|| format!("running {} translate {lang}", exe.display()))?;
    if !output.status.success() {
        return Err(anyhow!(
            "the game's Ren'Py failed to generate translations: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let dir = data_dir.join("tl").join(&lang);
    if !dir.is_dir() {
        return Err(anyhow!(
            "Ren'Py did not generate {} — nothing translatable?",
            dir.display()
        ));
    }

    // Map each source string to its translation (first one wins for duplicates).
    let mut map: HashMap<&str, &str> = HashMap::new();
    for u in units {
        if u.status.is_applied() {
            if let Some(t) = &u.translation {
                map.entry(u.source.as_str()).or_insert(t.as_str());
            }
        }
    }
    // Track which sources the skeleton consumed: whatever remains of the Term
    // units afterwards has no skeleton entry (Ren'Py's scanner only collects
    // `_()` strings — bare screen literals and python display strings are
    // invisible to it) and is emitted as a strings block in zzz_translator.rpy.
    let used: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    let lookup = |s: &str| {
        map.get(s).map(|t| {
            used.borrow_mut().insert(s.to_string());
            t.to_string()
        })
    };

    let mut files = 0usize;
    // Every `old "…"` the generated skeleton already declares. Ren'Py refuses a
    // second translation for the same string — `Exception: A translation for "%b %d,
    // %H:%M" already exists at game/tl/thai/common.rpy:271` — and that exception
    // kills the game at startup, so nothing we add below may collide with these.
    let mut skeleton_olds: HashSet<String> = HashSet::new();
    let mut stack = vec![dir.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|x| x.to_str()) == Some("rpy") {
                let content = std::fs::read_to_string(&p)?;
                for line in content.lines() {
                    if let Some(old) = strings_block_old(line) {
                        skeleton_olds.insert(old);
                    }
                }
                let filled = renpy_tl::fill_tl(&content, &lookup);
                if filled != content {
                    std::fs::write(&p, filled)
                        .with_context(|| format!("writing {}", p.display()))?;
                }
                files += 1;
            }
        }
    }

    // Term units the skeleton never consumed (screen literals, python display
    // strings) → extra strings-block entries, deduped by source. Character names
    // ride the same block: a say-name goes through `substitute(who)` at display
    // time, which translates it like any other string. (Re-`define`ing the
    // Character in a `translate <lang> python:` block instead would work too, but
    // it *writes the store* — the Character then lands in every save file, and
    // pickling one whose `callback=` is an init-python function raises
    // `PicklingError: … not the same object as store.<fn>` when the player saves.)
    let mut extra_seen: HashSet<&str> = HashSet::new();
    let mut extra: Vec<(String, String)> = Vec::new();
    let mut runtime_strings: Vec<(String, String)> = Vec::new();
    // `pylist#<var>#<index>` units are carried into the runtime strings table like
    // other display text. Keeping the game's source values intact is critical: lists
    // such as `time_cycle` are also used as program-state keys (`index(current_time)`).
    // Keep their old/new pairs only to repair saves written by pre-fix exports.
    let mut lists: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    {
        let used = used.borrow();
        for u in units {
            if !matches!(u.kind, UnitKind::Term | UnitKind::Name) || !u.status.is_applied() {
                continue;
            }
            // Keep character names in the source language when the toggle is off,
            // even if a prior Run had translated them.
            if !translate_names && u.is_character_name() {
                continue;
            }
            let Some(t) = &u.translation else { continue };
            if let Some(rest) = u.pointer.strip_prefix("pylist#") {
                if let Some((var, idx)) = rest.split_once('#') {
                    if idx.parse::<usize>().is_ok() {
                        lists
                            .entry(var.to_string())
                            .or_default()
                            .push((u.source.clone(), t.clone()));
                    }
                }
            }
            if !extra_seen.insert(u.source.as_str()) {
                continue;
            }
            let pair = (u.source.clone(), t.clone());
            if used.contains(u.source.as_str())
                || skeleton_olds.contains(&unescape_rpy(&u.source))
            {
                // A string consumed as dialogue (or a native strings entry) may
                // also be a value in a composed quest. Keep it available to the
                // hook without declaring a second native `old` key.
                runtime_strings.push(pair);
            } else {
                extra.push(pair);
            }
        }
    }

    // Glossary entries ride along. A name the game shows through a variable —
    // `menu: "[Mom_name]"` picks its text at runtime — is translated by neither the
    // skeleton (which sees the literal `[Mom_name]`) nor a byte-span splice (there
    // is no literal to splice). The runtime hook is the only thing that can catch
    // the value, and the glossary is exactly the list of words the user has decided
    // must read the same everywhere. Skipped when a unit already provides the pair.
    for (term, tr) in glossary {
        let (term, tr) = (term.trim(), tr.trim());
        if term.is_empty() || tr.is_empty() || term == tr {
            continue;
        }
        if extra_seen.insert(term) {
            let pair = (term.to_string(), tr.to_string());
            if skeleton_olds.contains(term) || used.borrow().contains(term) {
                runtime_strings.push(pair);
            } else {
                extra.push(pair);
            }
        }
    }

    // Make the language selectable (default to it) and remap the game's fonts to a
    // glyph-capable one so the translation isn't rendered as "NO GLYPH" boxes.
    setup_language_with_runtime_strings(
        data_dir,
        &lang,
        &language_label(target_lang, &lang),
        &extra,
        &runtime_strings,
        &lists,
        thai_font_scale,
    )?;

    track_export_overlay(data_dir, &dir, root);
    append_screen_character_hook(data_dir, &lang, units)?;
    Ok(Some(TlExport { files, dir }))
}

/// The `tl/<lang>/` folder the units were extracted *from*, if any — their `file`
/// begins `tl/<lang>/…`. `None` for base-script units (the normal flow).
///
/// Only a **spliceable** unit (a byte-span pointer) counts: those come from
/// importing a game that ships a `tl/<en>/` source tree. Synthetic units with a
/// `str#`/`name#`/`pylist#` pointer are display-matched, and
/// SDK UI units also use synthetic pointers, so they never affect this choice.
///
/// A `tl/` tree also has to **outweigh the base scripts** to win. Plenty of games
/// keep all their dialogue in base `.rpy` and still ship a stray `tl/<lang>/
/// common.rpy` (the SDK's own UI strings, a handful of units). Picking tl-source
/// mode off that handful would retag that one file and skip every line of the
/// game — an export that reports success and translates nothing.
fn tl_source_lang(units: &[TransUnit]) -> Option<String> {
    let mut base = 0usize;
    let mut by_lang: BTreeMap<&str, usize> = BTreeMap::new();
    for u in units {
        if parse_pointer(&u.pointer).is_none() {
            continue; // spliceable byte span only
        }
        match u.file.strip_prefix("tl/").and_then(|r| r.split('/').next()) {
            Some(l) => *by_lang.entry(l).or_default() += 1,
            None => base += 1,
        }
    }
    // Largest tl/ tree wins ties by name, so the choice is deterministic.
    let (lang, n) = by_lang
        .into_iter()
        .max_by_key(|&(l, n)| (n, std::cmp::Reverse(l)))?;
    (n > base).then(|| lang.to_string())
}

/// Produce `tl/<target>/` from the `tl/<src>/` tree the units were read from: for each
/// source file, splice the translations into their byte spans, retag the column-0 block
/// headers `translate <src> …` → `translate <target> …`, and write it under the target
/// locale. Untranslated lines keep the source-language text (better than falling back
/// to the base language). The `tl/<src>/` tree is never modified, so re-export is
/// idempotent. No `renpy translate` / launcher is needed — the source tree already
/// carries the game's real translation ids.
#[cfg(test)]
fn export_tl_from_source(
    data_dir: &Path,
    src_lang: &str,
    units: &[TransUnit],
    target_lang: &str,
) -> Result<TlExport> {
    export_tl_from_source_with_font_scale(
        data_dir,
        src_lang,
        units,
        target_lang,
        DEFAULT_THAI_FONT_SCALE,
    )
}

fn export_tl_from_source_with_font_scale(
    data_dir: &Path,
    src_lang: &str,
    units: &[TransUnit],
    target_lang: &str,
    thai_font_scale: u8,
) -> Result<TlExport> {
    let lang = normalize_lang(target_lang);
    let src_header = format!("translate {src_lang} ");
    let dst_header = format!("translate {lang} ");
    let src_prefix = format!("tl/{src_lang}/");

    // Applied translations grouped by their source file.
    let mut by_file: BTreeMap<&str, Vec<&TransUnit>> = BTreeMap::new();
    for u in units {
        if u.status.is_applied() && u.translation.is_some() {
            by_file.entry(u.file.as_str()).or_default().push(u);
        }
    }

    let src_root = data_dir.join("tl").join(src_lang);
    let mut files = 0usize;
    for src_path in rpy_files_under(&src_root) {
        let rel = rel_path(data_dir, &src_path); // e.g. "tl/english/script.rpy"
        let mut bytes = std::fs::read(&src_path).with_context(|| format!("reading {rel}"))?;
        if let Some(us) = by_file.get(rel.as_str()) {
            let mut us = us.clone();
            // Splice from the end so earlier byte offsets stay valid.
            us.sort_by_key(|u| Reverse(parse_pointer(&u.pointer).map(|(s, _)| s).unwrap_or(0)));
            for u in us {
                let (start, len) = parse_pointer(&u.pointer)
                    .ok_or_else(|| anyhow!("bad Ren'Py tl pointer {} in {}", u.pointer, rel))?;
                if start + len > bytes.len() {
                    return Err(anyhow!(
                        "stale pointer {} in {} — re-extract needed",
                        u.pointer,
                        rel
                    ));
                }
                let tr = u.translation.clone().unwrap_or_default();
                // Escape literal `%` (→ `%%`) the way the source does: Ren'Py
                // `%`-substitutes say text, so a bare `%` (e.g. "50%") followed by a
                // letter crashes at runtime — but a source that itself carries a bare
                // `%` is a raw format string (strftime, screen label) the game consumes
                // as-is. `fill_tl` does the same for the non-source tl path.
                let tr = renpy_tl::escape_percent_like(&u.source, &renpy_tl::decode_escapes(&tr));
                bytes.splice(
                    start..start + len,
                    renpy_tl::quote_unicode(&tr).into_bytes(),
                );
            }
        }
        // Retag the column-0 `translate <src> …` block headers to the target locale.
        let content = String::from_utf8_lossy(&bytes);
        let mut retagged = String::with_capacity(content.len());
        for line in content.split_inclusive('\n') {
            if let Some(tail) = line.strip_prefix(src_header.as_str()) {
                retagged.push_str(&dst_header);
                retagged.push_str(tail);
            } else {
                retagged.push_str(line);
            }
        }
        // tl/<src>/x.rpy → tl/<target>/x.rpy
        let inner = rel.strip_prefix(src_prefix.as_str()).unwrap_or(&rel);
        let out_path = data_dir.join("tl").join(&lang).join(inner);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out_path, retagged)
            .with_context(|| format!("writing {}", out_path.display()))?;
        files += 1;
    }

    // Base-script menu captions (the auto tl-source merge keeps them when the
    // tree doesn't cover them) ride a strings block: Ren'Py matches menu
    // choices in substitute() *before* interpolation, so a caption carrying
    // tags ("[Yua] - …") only translates through old/new — the
    // post-interpolation hook in setup_language never sees the tag form.
    // The tree's own strings blocks are spliced above; these units' pointers
    // target base scripts, so nothing else consumes them.
    let mut menus: Vec<(&str, &str)> = units
        .iter()
        .filter(|u| {
            u.kind == UnitKind::Choice
                && !u.file.starts_with(src_prefix.as_str())
                && u.status.is_applied()
                && u.translation.as_deref().is_some_and(|t| !t.trim().is_empty())
        })
        .filter_map(|u| Some((u.source.as_str(), u.translation.as_deref()?)))
        .collect();
    if !menus.is_empty() {
        menus.sort();
        menus.dedup_by(|a, b| a.0 == b.0);
        let mut s = String::new();
        s.push_str("# Added by Game Translator — menu captions that exist only in the base script.\n");
        s.push_str("# Game Translator v");
        s.push_str(env!("CARGO_PKG_VERSION"));
        s.push_str(" — delete this file to remove it.\n\n");
        s.push_str(&format!("translate {lang} strings:\n"));
        for (old, new) in &menus {
            s.push_str("\n    old \"");
            s.push_str(&renpy_tl::quote_unicode(old));
            s.push_str("\"\n    new \"");
            s.push_str(&renpy_tl::quote_unicode(&renpy_tl::decode_escapes(new)));
            s.push_str("\"\n");
        }
        s.push('\n');
        let out_path = data_dir.join("tl").join(&lang).join("rpgtl_menus.rpy");
        std::fs::write(&out_path, s)
            .with_context(|| format!("writing {}", out_path.display()))?;
        files += 1;
    }

    // Base-script UI Terms are supplemental to the source-language tl tree. They
    // cannot be spliced into it, and a regular strings block could duplicate the
    // tree's preserved `old` key. Put them in the post-interpolation hook only.
    let mut runtime_seen = HashSet::new();
    let runtime_strings: Vec<(String, String)> = units
        .iter()
        .filter(|u| {
            u.kind == UnitKind::Term
                && !u.file.starts_with(&src_prefix)
                && u.status.is_applied()
                && u.translation.is_some()
        })
        .filter_map(|u| {
            let tr = u.translation.as_ref()?;
            (!tr.trim().is_empty() && tr != &u.source && runtime_seen.insert(u.source.clone()))
                .then(|| (u.source.clone(), tr.clone()))
        })
        .collect();

    // Make the target selectable + readable (menu entry, default language, Thai font).
    setup_language_with_runtime_strings(
        data_dir,
        &lang,
        &language_label(target_lang, &lang),
        &[],
        &runtime_strings,
        &BTreeMap::new(),
        thai_font_scale,
    )?;
    append_screen_character_hook(data_dir, &lang, units)?;
    let root = data_dir.parent().unwrap_or(data_dir);
    track_export_overlay(data_dir, &data_dir.join("tl").join(&lang), root);
    Ok(TlExport {
        files,
        dir: data_dir.join("tl").join(&lang),
    })
}

/// Record the additive-export overlay — every file our Ren'Py export created —
/// as root-relative paths in `<root>/.rpgtl/overlay.txt`, so
/// `project::restore_original` can remove the whole translation in one click:
/// the filled `tl/<lang>/` tree (the `.rpy` we fill *and* the `.rpyc` the game
/// compiles from them — an orphan `.rpyc` would keep the translation active),
/// `zzz_translator.rpy(.rpyc)`, and the bundled `fonts/tl_font.ttf` /
/// `fonts/tl_icons.ttf`. Idempotent: repeated exports append nothing new.
fn track_export_overlay(data_dir: &Path, tl_dir: &Path, root: &Path) {
    let mut overlay: Vec<String> = Vec::new();
    let push_rel = |p: &Path, overlay: &mut Vec<String>| {
        if let Some(rel) = p
            .strip_prefix(root)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
        {
            overlay.push(rel);
        }
    };
    let mut stack = vec![tl_dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                push_rel(&p, &mut overlay);
            }
        }
    }
    for name in [
        GENERATED_RPY.to_string(),
        format!("{GENERATED_RPY}c"),
        "fonts/tl_font.ttf".to_string(),
        "fonts/tl_icons.ttf".to_string(),
    ] {
        let p = data_dir.join(&name);
        if p.is_file() {
            push_rel(&p, &mut overlay);
        }
    }
    append_unique(&root.join(".rpgtl").join("overlay.txt"), &overlay);
}

/// Game-safety rule 11 for the Ren'Py export: refuse *before* the first write
/// when the running game already holds one of the overlay files we are about to
/// replace — `fonts/tl_font.ttf` has hit a Windows sharing violation here in
/// the wild. Probing with a write-open (`write(true)` alone never truncates) is
/// exactly what fails in that state, on the platform where it happens.
pub fn ensure_overlay_writable(data_dir: &Path) -> Result<()> {
    let mut held: Vec<String> = Vec::new();
    for name in [
        GENERATED_RPY.to_string(),
        format!("{GENERATED_RPY}c"),
        "fonts/tl_font.ttf".to_string(),
        "fonts/tl_icons.ttf".to_string(),
    ] {
        let p = data_dir.join(&name);
        if !p.is_file() {
            continue;
        }
        match std::fs::OpenOptions::new().write(true).open(&p) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => held.push(name),
        }
    }
    if held.is_empty() {
        return Ok(());
    }
    Err(anyhow!(
        "close the game first — it is holding {} ({})",
        held.len(),
        held.join(", ")
    ))
}

/// The button label for the language menu: the native name for known languages,
/// else the project's target-language string.
fn language_label(target_lang: &str, lang: &str) -> String {
    match lang {
        "thai" => "\u{e44}\u{e17}\u{e22}".to_string(), // ไทย
        _ => target_lang.to_string(),
    }
}

/// Add a `<label>` button to the game's language-selection screen (a
/// `textbutton` or `imagebutton` using `action Language(…)`) so the translation
/// can be chosen from Settings. Idempotent, and touches only screen files (no
/// version-sensitive statements). No-op if the game has no such menu.
fn add_language_option(data_dir: &Path, lang: &str, label: &str) -> Result<()> {
    let already = format!("Language(\"{lang}\")");
    let mut stack = vec![data_dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().and_then(|n| n.to_str()) != Some("tl") {
                    stack.push(p);
                }
                continue;
            }
            if p.extension().and_then(|x| x.to_str()) != Some("rpy") {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&p) else {
                continue;
            };
            let lines: Vec<&str> = content.split_inclusive('\n').collect();
            if content.contains(&already) {
                // v0.19.0 could put its generated textbutton inside an
                // imagebutton block. Repair that exact invalid shape in place;
                // a legitimate existing language control remains untouched.
                let nested = lines.iter().enumerate().find_map(|(idx, line)| {
                    (line.contains(&already) && is_button_statement(line))
                        .then(|| button_ancestor(&lines, idx).map(|owner| (idx, owner)))
                        .flatten()
                });
                if let Some((bad_idx, owner_idx)) = nested {
                    let out = place_language_button(
                        &content,
                        &lines,
                        owner_idx,
                        Some(bad_idx),
                        lang,
                        label,
                    );
                    std::fs::write(&p, out)
                        .with_context(|| format!("repairing language button in {}", p.display()))?;
                }
                continue;
            }
            if !content.contains("action Language(") {
                continue;
            }
            let Some(owner_idx) = lines
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, line)| line.contains("action Language("))
                .find_map(|(action_idx, _)| language_control_owner(&lines, action_idx))
            else {
                continue;
            };
            let out = place_language_button(&content, &lines, owner_idx, None, lang, label);
            std::fs::write(&p, out)
                .with_context(|| format!("adding language button to {}", p.display()))?;
        }
    }
    Ok(())
}

fn leading_indent(line: &str) -> &str {
    let len = line
        .bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count();
    &line[..len]
}

fn is_button_statement(line: &str) -> bool {
    let trimmed = line.trim_start();
    ["textbutton", "imagebutton", "button"]
        .iter()
        .any(|keyword| {
            trimmed.strip_prefix(keyword).is_some_and(|rest| {
                matches!(
                    rest.as_bytes().first(),
                    None | Some(b' ') | Some(b'\t') | Some(b':')
                )
            })
        })
}

/// Return the button statement that owns a `Language` action. For an inline
/// textbutton this is the action line itself; for a block-form imagebutton it is
/// the nearest button ancestor at a shallower indentation level.
fn language_control_owner(lines: &[&str], action_idx: usize) -> Option<usize> {
    if is_button_statement(lines[action_idx]) {
        return Some(action_idx);
    }

    button_ancestor(lines, action_idx)
}

fn button_ancestor(lines: &[&str], child_idx: usize) -> Option<usize> {
    let mut child_indent = leading_indent(lines[child_idx]).len();
    for idx in (0..child_idx).rev() {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = leading_indent(lines[idx]).len();
        if indent >= child_indent {
            continue;
        }
        if is_button_statement(lines[idx]) {
            return Some(idx);
        }
        child_indent = indent;
    }
    None
}

fn place_language_button(
    content: &str,
    lines: &[&str],
    owner_idx: usize,
    remove_idx: Option<usize>,
    lang: &str,
    label: &str,
) -> String {
    let indent = leading_indent(lines[owner_idx]);
    let indent_len = indent.len();
    // A block-form imagebutton/textbutton owns indented properties after its
    // declaration. Insert only after that whole block; inserting after the
    // `action` property itself makes the new textbutton an invalid child.
    let insert_before = (owner_idx + 1..lines.len())
        .find(|idx| {
            let line = lines[*idx];
            let trimmed = line.trim();
            !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && leading_indent(line).len() <= indent_len
        })
        .unwrap_or(lines.len());
    let newline = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let button = format!("{indent}textbutton \"{label}\" action Language(\"{lang}\"){newline}");

    let mut out = String::with_capacity(content.len() + button.len());
    for (idx, line) in lines.iter().enumerate() {
        if idx == insert_before {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(newline);
            }
            out.push_str(&button);
        }
        if Some(idx) != remove_idx {
            out.push_str(line);
        }
    }
    if insert_before == lines.len() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&button);
    }
    out
}

/// Evaluate the escape sequences of a `.rpy` string literal's raw inner text
/// (the form stored as a unit's `source`), yielding the runtime string — which
/// is what a strings-block `old` line must match after Ren'Py evals it.
fn unescape_rpy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other), // \" \' \\ … → the char itself
            None => out.push('\\'),
        }
    }
    out
}

/// Write a small global `.rpy` that (1) defaults the game to `lang` if it has no
/// language of its own, (2) — when a target-language font is available —
/// remaps every font the game uses to it, scoped to `lang` via a
/// `translate <lang> python:` block so English is unaffected, and (3) emits a
/// `translate <lang> strings` block for display strings Ren'Py's own scanner
/// can't collect (bare screen literals, python-level quest names / notify text) —
/// every displayed string passes through `translate_string`, so these entries
/// translate the UI without touching python-side identity.
/// The string an `old "…"` line of a `translate <lang> strings:` block declares,
/// unescaped. Used to see what a generated skeleton already covers, so the block
/// we append can't declare it a second time — Ren'Py treats a duplicate `old` as a
/// fatal error and the game dies on startup.
fn strings_block_old(line: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = t.strip_prefix("old ")?.trim_start();
    let inner = rest.strip_prefix('"')?;
    // Find the closing quote, honouring backslash escapes.
    let b = inner.as_bytes();
    let mut i = 0;
    while i < inner.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Some(unescape_rpy(&inner[..i])),
            _ => i += 1,
        }
    }
    None
}

/// Split a Ren'Py string into the TEXT pieces its tokenizer produces: the runs
/// between `{…}` text tags and `\n` line breaks, each trimmed. `{{` is an escaped
/// literal brace, not a tag. This mirrors `renpy/text/text.py`'s `tokenize`, whose
/// TEXT tokens are what `config.replace_text` is handed one at a time.
fn text_segments(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < s.len() {
        if b[i] == b'{' {
            if b.get(i + 1) == Some(&b'{') {
                cur.push('{'); // escaped literal
                i += 2;
                continue;
            }
            if let Some(end) = s[i..].find('}') {
                out.push(cur.trim().to_string());
                cur = String::new();
                i += end + 1;
                continue;
            }
        }
        // A literal `\n` (backslash + n, as written in the .rpy) is a NEWLINE token.
        if b[i] == b'\\' && b.get(i + 1) == Some(&b'n') {
            out.push(cur.trim().to_string());
            cur = String::new();
            i += 2;
            continue;
        }
        if b[i] == b'\n' {
            out.push(cur.trim().to_string());
            cur = String::new();
            i += 1;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        cur.push(ch);
        i += ch.len_utf8();
    }
    out.push(cur.trim().to_string());
    out
}

#[cfg(test)]
fn setup_language(
    data_dir: &Path,
    lang: &str,
    label: &str,
    strings: &[(String, String)],
    lists: &BTreeMap<String, Vec<(String, String)>>,
) -> Result<()> {
    setup_language_with_font_scale(
        data_dir,
        lang,
        label,
        strings,
        lists,
        DEFAULT_THAI_FONT_SCALE,
    )
}

#[cfg(test)]
fn setup_language_with_font_scale(
    data_dir: &Path,
    lang: &str,
    label: &str,
    strings: &[(String, String)],
    lists: &BTreeMap<String, Vec<(String, String)>>,
    thai_font_scale: u8,
) -> Result<()> {
    setup_language_with_runtime_strings(data_dir, lang, label, strings, &[], lists, thai_font_scale)
}

fn setup_language_with_runtime_strings(
    data_dir: &Path,
    lang: &str,
    label: &str,
    strings: &[(String, String)],
    runtime_strings: &[(String, String)],
    lists: &BTreeMap<String, Vec<(String, String)>>,
    thai_font_scale: u8,
) -> Result<()> {
    let thai_font_scale = validate_thai_font_scale(thai_font_scale)?;
    // Add the language to the game's own Settings language menu, if it has one.
    add_language_option(data_dir, lang, label)?;

    let mut s = String::new();
    s.push_str("# Added by Game Translator — makes the translation selectable + readable.\n");
    s.push_str(&format!(
        "# Game Translator v{} — delete this file (and fonts/tl_font.ttf) to remove it.\n\n",
        env!("CARGO_PKG_VERSION")
    ));
    // Select the translation, unconditionally. This used to fire only when
    // `config.language` was still None — but a game that ships its own localization
    // *defines* one (`define config.language = "japanese"`), and that is exactly the
    // kind of game someone wants translated. The guard meant export wrote a complete,
    // correct `tl/<lang>/` that the game then never read. `init 1000` runs after the
    // game's own `define`s, and a language the player picks in-game is applied from
    // `persistent` after init, so the in-game switcher still wins.
    s.push_str(&format!(
        "init 1000 python:\n    config.language = \"{lang}\"\n\n"
    ));

    // Some games use a custom language picker instead of Ren'Py's stock
    // `Language` preference. Those pickers commonly turn `_preferences.language`
    // into a display label through a closed map; selecting our new language then
    // raises a KeyError before the menu can render. Wrap the helper, when the game
    // provides one, so the exported language has a safe label while all of the
    // game's existing language handling stays intact.
    let lang_label = renpy_tl::quote_unicode(label);
    s.push_str("init 1001 python:\n");
    s.push_str("    try:\n");
    s.push_str("        _rpgtl_language_label = set_but_lang\n");
    s.push_str("        def set_but_lang():\n");
    s.push_str(&format!(
        "            if _preferences.language == \"{lang}\":\n                return \"{lang_label}\"\n"
    ));
    s.push_str("            return _rpgtl_language_label()\n");
    s.push_str("    except Exception:\n");
    s.push_str("        pass\n\n");

    // Display strings with no skeleton entry, plus the character names (a say-name
    // is translated at display time by `substitute(who)`, so a strings entry renames
    // the speaker without touching the store — see the caller). `old` = the runtime
    // string (source unescaped, then re-escaped for the file); `new` gets the same
    // source-mirrored `%`-escaping as every other strings-block translation.
    if !strings.is_empty() {
        s.push_str(&format!("translate {lang} strings:\n"));
        for (old, new) in strings {
            let old = unescape_rpy(old);
            let new = renpy_tl::decode_escapes(new);
            s.push_str(&format!("    old \"{}\"\n", renpy_tl::quote_unicode(&old)));
            s.push_str(&format!(
                "    new \"{}\"\n\n",
                renpy_tl::quote_unicode(&renpy_tl::escape_percent_like(&old, &new))
            ));
        }
    }

    if !strings.is_empty() || !runtime_strings.is_empty() {
        // The same table, plus hook-only entries that would duplicate an `old` in
        // a retagged source translation tree, as a `config.replace_text` hook. The
        // strings block
        // above only fires on the string a statement *names*, and `translate_string`
        // runs **before** `[…]` interpolation — so a line like
        // `m "[renpy.random.choice(hesitation)]"`, whose text is picked at runtime
        // from a list built inside a label, is never translated by it. `replace_text`
        // runs on each TEXT token after interpolation, which is the only place that
        // value can still be caught. Values are unescaped here: `%`-substitution has
        // already happened by then. Installed at init (not under the language) so
        // switching languages can't chain the hook onto itself; the guard inside
        // keeps the source language untouched.
        s.push_str("init 1001 python:\n");
        s.push_str("    _tl_text = {\n");
        let mut seen_keys: HashSet<String> = HashSet::new();
        // A one-character ASCII key is a flag or a keystroke, never player text; a
        // project translated before the extractor learned that still carries one
        // (`"d"` → `"ดี"`). Keep it out of the runtime table entirely rather than
        // rely on a rescan to clear the unit.
        let usable = |k: &str| k.chars().count() > 1 || !k.is_ascii();
        for (old, new) in strings.iter().chain(runtime_strings) {
            let old_u = unescape_rpy(old);
            let new_u = renpy_tl::decode_escapes(new);
            if !usable(&old_u) {
                continue;
            }
            if seen_keys.insert(old_u.clone()) {
                s.push_str(&format!(
                    "        \"{}\": \"{}\",\n",
                    renpy_tl::quote_unicode(&old_u),
                    renpy_tl::quote_unicode(&new_u)
                ));
            }
            // …and the same pair split into TEXT segments. Ren'Py tokenizes a
            // string into TEXT / TAG / NEWLINE **before** calling the hook
            // (`renpy/text/text.py`: `tokens = self.tokenize(text)` then
            // `apply_custom_tags` → `config.replace_text(text)` per TEXT token),
            // so the hook never sees `{color=#fbce6e}Quest done.{/color}` — only
            // `Quest done.`. Without a segment key a line carrying any text tag
            // could not be matched at all. Only added when both sides split into
            // the same number of pieces, so each piece has an unambiguous
            // counterpart; the lookup is exact (a whole token), never a substring,
            // so a short segment like `Time:` can't bleed into other text.
            let (os, ns) = (text_segments(&old_u), text_segments(&new_u));
            if os.len() == ns.len() && os.len() > 1 {
                for (o, n) in os.iter().zip(ns.iter()) {
                    if o != n
                        && !o.is_empty()
                        && !n.is_empty()
                        && usable(o)
                        && seen_keys.insert(o.clone())
                    {
                        s.push_str(&format!(
                            "        \"{}\": \"{}\",\n",
                            renpy_tl::quote_unicode(o),
                            renpy_tl::quote_unicode(n)
                        ));
                    }
                }
            }
        }
        s.push_str("    }\n");
        // Same pairs, longest first, for the substring pass below — but only the
        // ones that are safe to match *inside* other text. A short Latin key is
        // not: `"d"` → `"ดี"` rewrote the character name **Cindy** as "Cinดีy".
        // CJK has no word boundaries, so a short key there is the whole point;
        // Latin does, and a substring hit lands mid-word. Keep a key when it is
        // long enough to be a phrase, or when it carries non-ASCII script.
        // `str.isascii()` is Python 3.7+; a Ren'Py 7 game runs Python 2, where this
        // whole init block would die with AttributeError and take the translation
        // with it. `max(ord(...))` works in both.
        s.push_str("    def _tl_nonascii(_s):\n");
        s.push_str("        for _c in _s:\n");
        s.push_str("            if ord(_c) > 127:\n");
        s.push_str("                return True\n");
        s.push_str("        return False\n");
        s.push_str(
            "    _tl_frags = sorted([_kv for _kv in _tl_text.items() \
             if len(_kv[0]) >= 8 or _tl_nonascii(_kv[0])], key=lambda kv: -len(kv[0]))\n",
        );
        // Entries the game fills in with `.format(...)`: `"{}を手に入れた！"` is
        // formatted in python *before* any translation runs, so the finished text
        // ("牛柄ビキニを手に入れた！") matches no key. Keep the single-placeholder ones
        // so the hook can match around the value.
        s.push_str("    _tl_fmts = [(_k.split(\"{}\"), _v) for _k, _v in sorted(_tl_text.items(), key=lambda kv: -len(kv[0])) if _k.count(\"{}\") == 1 and _v.count(\"{}\") == 1]\n");
        // A joined display list has no entry for the whole value. Translate its
        // individual, exact names only; unknown names and separators stay intact.
        s.push_str("    def _tl_template_name(_name):\n");
        s.push_str("        _exact = _tl_text.get(_name)\n");
        s.push_str("        if _exact is not None:\n            return _exact\n");
        // A name already consumed by the native skeleton has no hook-table
        // entry: consult Ren'Py's existing translation without duplicating `old`.
        s.push_str("        return renpy.translation.translate_string(_name)\n");
        s.push_str("    def _tl_template_value(_value):\n");
        s.push_str("        _exact = _tl_template_name(_value)\n");
        s.push_str("        if _exact != _value:\n            return _exact\n");
        s.push_str("        return \", \".join([_tl_template_name(_name) for _name in _value.split(\", \")])\n");
        // Does the text still hold untranslated source-language script? Cheap guard
        // so a fully-translated line skips the scan, and the all-or-nothing test for
        // the substring pass below. Kana/kanji left in the output means the rewrite
        // didn't finish; a Latin-script game has no such marker, which is why the
        // substring pass is gated on this and the exact/template passes are not.
        s.push_str("    def _tl_has_src(_t):\n");
        s.push_str("        for _c in _t:\n");
        s.push_str("            _o = ord(_c)\n");
        s.push_str("            if 0x3040 <= _o <= 0x30ff or 0x4e00 <= _o <= 0x9fff:\n");
        s.push_str("                return True\n");
        s.push_str("        return False\n");
        s.push_str("    _tl_prev_replace_text = config.replace_text\n");
        s.push_str("    def _tl_replace_text(_t):\n");
        s.push_str("        if _tl_prev_replace_text is not None:\n");
        s.push_str("            _t = _tl_prev_replace_text(_t)\n");
        s.push_str(&format!("        if config.language != \"{lang}\":\n"));
        s.push_str("            return _t\n");
        s.push_str("        _r = _tl_text.get(_t)\n");
        s.push_str("        if _r is not None:\n");
        s.push_str("            return _r\n");
        // A screen builds one Text from a translated literal plus an interpolated
        // value: `text "\u76ee\u7684: [objective]"` renders as "\u0e40\u0e1b\u0e49\u0e32\u0e2b\u0e21\u0e32\u0e22: \u5bb6\u306e\u4e2d\u3092\u63a2\u7d22\u3059\u308b",
        // which matches no key whole \u2014 the literal was translated before `[…]` was
        // substituted, and the value came from python. So fall back to replacing each
        // known source string *inside* the text, longest first.
        // A filled template: match its literal halves, translate the value that sat
        // between them, and rebuild with the translated template. Anchored at both
        // ends, so it is safe in any script — no language gate.
        s.push_str("        for (_a, _b), _v in _tl_fmts:\n");
        s.push_str("            if len(_t) >= len(_a) + len(_b) and _t.startswith(_a) and _t.endswith(_b):\n");
        s.push_str(
            "                _mid = _t[len(_a):len(_t) - len(_b)] if _b else _t[len(_a):]\n",
        );
        s.push_str("                _out = _v.replace(\"{}\", _tl_template_value(_mid))\n");
        s.push_str("                if _out != _t:\n");
        s.push_str("                    return _out\n");
        // Last resort — replace known source strings *inside* the text, longest
        // first. A screen can build one Text from a translated literal plus an
        // interpolated value, which matches no key whole. Unanchored, so it runs
        // only for a CJK source: there a leftover kana proves the rewrite is
        // unfinished and there are no word boundaries to respect, while in a Latin
        // game a substring hit lands mid-word — that is how Cindy became "Cinดีy".
        s.push_str("        if not _tl_has_src(_t):\n");
        s.push_str("            return _t\n");
        s.push_str("        _p = _t\n");
        s.push_str("        for _k, _v in _tl_frags:\n");
        s.push_str("            if _k and _k in _p:\n");
        s.push_str("                _p = _p.replace(_k, _v)\n");
        s.push_str("                if not _tl_has_src(_p):\n");
        s.push_str("                    break\n");
        // All or nothing: a partial pass leaves half-translated text — the
        // one-character key 「僕」 turns 「僕の部屋」 into "ผมの部屋", which reads worse
        // than the untouched original. Keep the rewrite only when nothing
        // source-language is left.
        s.push_str("        return _p if not _tl_has_src(_p) else _t\n");
        s.push_str("    config.replace_text = _tl_replace_text\n\n");
    }

    // Older exports replaced list values (such as `time_cycle`) with translations.
    // Those lists also act as game-state keys, so that made `time_cycle.index("morning")`
    // fail in affected saves. Current exports translate the values through
    // `config.replace_text` instead; emit a load-safe migration for existing saves.
    if !lists.is_empty() {
        s.push_str("init python:\n");
        s.push_str("    _tl_restore_lists = {\n");
        for (var, items) in lists {
            let mut items = items.clone();
            items.sort();
            s.push_str(&format!("        \"{var}\": {{"));
            for (source, translated) in &items {
                s.push_str(&format!(
                    "\"{}\": \"{}\", ",
                    renpy_tl::quote_unicode(&renpy_tl::decode_escapes(translated)),
                    renpy_tl::quote_unicode(&renpy_tl::decode_escapes(source))
                ));
            }
            s.push_str("},\n");
        }
        s.push_str("    }\n");
        s.push_str("    def _tl_restore_runtime_lists():\n");
        s.push_str("        for _v, _m in _tl_restore_lists.items():\n");
        s.push_str("            try:\n");
        s.push_str(
            "                setattr(store, _v, [_m.get(_x, _x) for _x in getattr(store, _v)])\n",
        );
        s.push_str("            except Exception:\n");
        s.push_str("                pass\n");
        s.push_str("    if _tl_restore_runtime_lists not in config.after_load_callbacks:\n");
        s.push_str("        config.after_load_callbacks.append(_tl_restore_runtime_lists)\n\n");
        s.push_str(&format!("translate {lang} python:\n"));
        s.push_str("    _tl_restore_runtime_lists()\n\n");
    }

    // The bundled Sarabun font covers Thai, Latin, ASCII digits, and currency symbols,
    // so only remap fonts for a
    // Thai target — other scripts (CJK, etc.) would render as NO GLYPH in it.
    if lang == "thai" {
        let font_rel = "fonts/tl_font.ttf";
        copy_target_font(&data_dir.join(font_rel))?;
        let has_heart_icon_font = copy_dejavu_icon_font(data_dir)?;
        let refs = collect_font_refs(data_dir);

        // `_tl_font_group` MUST live in `init python`, not `translate python`.
        // Translate blocks re-execute on language change and save-load, creating a
        // new function object each time. When Ren'Py saves the game it pickles
        // `config.font_transforms["rpgtl_thai"]` (pointing at the old object), and
        // on load the new object fails identity check → PicklingError.  init python
        // runs once, so the function object is stable across save-roundtrips.
        s.push_str("init python:\n");
        s.push_str(&format!("    _tl_font = \"{font_rel}\"\n"));
        if has_heart_icon_font {
            s.push_str("    _tl_icon_font = \"fonts/tl_icons.ttf\"\n");
        }
        s.push_str("    _tl_groups = {}\n");
        s.push_str("    def _tl_font_group(_f):\n");
        // The transform receives each segment's font as a string *or* as a
        // FontGroup object: games such as City Lights set
        // `define gui.text_font = <group>` (a CJK face for the Han ranges with
        // a Latin face as the None-default), and Thai has no slot in that
        // group, so it falls through to the Latin face and renders as tofu —
        // while `config.font_replacement_map` can't help either, because its
        // keys are font *names*. So wrap groups too: FontGroup.add flattens a
        // nested group's ranges into ours (first add wins, keeping Thai on the
        // bundled face). Other font objects still pass through untouched.
        s.push_str("        if not isinstance(_f, (str, FontGroup)):\n");
        s.push_str("            return _f\n");
        s.push_str("        _g = _tl_groups.get(_f)\n");
        s.push_str("        if _g is None:\n");
        s.push_str("            try:\n");
        if has_heart_icon_font {
            // Whole-face replacement is still required for custom displayables,
            // but the Thai face has no dingbats such as the common close glyph
            // `✕` (U+2715). Route arrows, geometric shapes and dingbats through
            // Ren'Py's bundled DejaVu face before falling back to the game font.
            s.push_str(
                "                _g = FontGroup().add(_tl_font, 0x0e00, 0x0e7f).add(_tl_icon_font, 0x2190, 0x21ff).add(_tl_icon_font, 0x25a0, 0x27bf).add(_f, None, None)\n",
            );
        } else {
            s.push_str(
                "                _g = FontGroup().add(_tl_font, 0x0e00, 0x0e7f).add(_f, None, None)\n",
            );
        }
        // FontGroup.add copies a nested group's `map` only, so merge its
        // per-codepoint remaps by hand or `.remap()` calls would silently drop.
        s.push_str("                if hasattr(_f, \"char_map\"):\n");
        s.push_str("                    for _k, _v in _f.char_map.items():\n");
        s.push_str("                        if _k not in _g.char_map:\n");
        s.push_str("                            _g.char_map[_k] = _v\n");
        s.push_str("            except Exception:\n");
        s.push_str("                _g = _f\n");
        s.push_str("            _tl_groups[_f] = _g\n");
        s.push_str("        return _g\n");
        s.push_str("    if hasattr(config, \"font_transforms\"):\n");
        s.push_str("        config.font_transforms[\"rpgtl_thai\"] = _tl_font_group\n");
        if has_heart_icon_font {
            s.push_str("    config.font_name_map[\"rpgtl_icons\"] = \"fonts/tl_icons.ttf\"\n");
        }
        // The bundled Thai face renders taller/heavier than the game's Latin font at
        // the same point size, so it crowds boxes laid out for English. Scale just the
        // Thai TTF down (keyed by its filename) — English glyphs keep scale 1.0, so
        // only Thai shrinks, game-wide. The percent was range-checked before it became
        // this fixed decimal literal, so no user input can break the generated Python.
        s.push_str("    if hasattr(config, \"ftfont_scale\"):\n");
        s.push_str(&format!(
            "        config.ftfont_scale[_tl_font] = {:.2}\n",
            f64::from(thai_font_scale) / 100.0
        ));
        s.push_str("\n");

        // Per-language activation + fallback stay in `translate python` where they
        // belong (only active when the language is Thai). The font-infra references
        // (_tl_font, _tl_groups, _tl_font_group) come from the init block above via
        // the Ren'Py store, which init-sets once and the translate block inherits.
        s.push_str(&format!("translate {lang} python:\n"));
        s.push_str("    _tl_fonts = [\n");
        for r in &refs {
            s.push_str(&format!("        {r:?},\n"));
        }
        s.push_str("    ]\n");
        // Preferred: a *glyph-level* fallback. `config.font_transforms` (Ren'Py 8.1+)
        // runs on the font of every text segment — style fonts and inline `{font=…}`
        // alike — and, unlike `config.font_replacement_map`, may return a FontGroup.
        // So Thai code points come from the bundled face and every other glyph keeps
        // the game's own font: symbols the Thai face lacks (⚫ U+26AB in a phone
        // typing indicator, ♡) render instead of turning into tofu boxes.
        s.push_str("    if hasattr(config, \"font_transforms\"):\n");
        s.push_str("        preferences.font_transform = \"rpgtl_thai\"\n");
        // The whole-face map is the *destructive* fallback: it swaps a game
        // face for the Thai face, so any glyph that face lacks turns into
        // tofu — on City Lights the untranslated CJK choices kept rendering
        // through the FontGroup's SourceHanSans member, which the map
        // silently swapped to Sarabun (no CJK) → boxes. Only use it where the
        // non-destructive transform above cannot exist (Ren'Py < 8.1 has no
        // `config.font_transforms`). Icon tags keep their un-mapped alias
        // (installed above) either way.
        s.push_str("    else:\n");
        s.push_str("        for _f in _tl_fonts:\n");
        s.push_str("            for _b in (False, True):\n");
        s.push_str("                for _i in (False, True):\n");
        s.push_str(
            "                    config.font_replacement_map[_f, _b, _i] = (_tl_font, _b, _i)\n",
        );
        if has_heart_icon_font {
            s.push_str("    if hasattr(store, \"heart_icon\"):\n");
            s.push_str("        store.heart_icon = \"{font=rpgtl_icons}♡{/font}\"\n");
        }
        // Thai has no spaces, so Ren'Py's default (space-based) line breaking can't
        // wrap a Thai run — a long line overflows its box / screen edge instead of
        // wrapping (quest objectives ran off the phone screen). `"anywhere"` lets a
        // break fall between any two characters, so every Thai text fits its width.
        // Most game-specific text styles inherit from `text`, not `default`; set both
        // roots under the language so named styles (such as `questtext`) receive the
        // Thai line-break policy too. (No dictionary word-breaking in this Ren'Py;
        // "anywhere" is the widely-used Thai fallback.)
        s.push_str("    style.default.language = \"anywhere\"\n");
        s.push_str("    style.text.language = \"anywhere\"\n");
        // Thai dialogue crowds a say box sized for Latin even after the 0.9 font scale,
        // so drop the dialogue point size ~12%. Derive it from the game's own
        // `gui.text_size` (the stable base, never mutated) rather than the live style
        // size, so re-running this block on a language switch recomputes the same value
        // instead of compounding. Guarded: not every game defines gui.text_size.
        s.push_str("    if getattr(getattr(store, \"gui\", None), \"text_size\", None):\n");
        s.push_str("        style.say_dialogue.size = int(round(gui.text_size * 0.88))\n");
    }

    std::fs::write(data_dir.join(GENERATED_RPY), s)
        .with_context(|| "writing zzz_translator.rpy")?;
    Ok(())
}

/// Sarabun is the shared target-language font: unlike the Thai-only Noto UI subset,
/// it also carries Latin, ASCII digits, and currency glyphs. Inline icon symbols
/// still use the game's DejaVu fallback installed by [`copy_dejavu_icon_font`].
const TL_FONT: &[u8] = super::TARGET_FONT;

/// Write the bundled font into the game.
fn copy_target_font(dst: &Path) -> Result<()> {
    // Already in place with the same bytes (a re-export) — skip the write. Besides
    // saving work, this keeps a re-export from failing when the game is *running* and
    // holding the font open (a Windows sharing violation): the font is already there,
    // so there's nothing to do.
    if std::fs::read(dst).is_ok_and(|b| b == TL_FONT) {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(dst, TL_FONT).with_context(|| {
        format!(
            "writing the Thai font {} — if the game is open, close it and export again",
            dst.display()
        )
    })?;
    Ok(())
}

/// Copy Ren'Py's built-in DejaVu face under an un-mapped alias for inline icons.
/// Games commonly define `[heart_icon]` as `{font=DejaVuSans.ttf}♡{/font}`. Thai
/// whole-face fallback replaces that name, so preserve the original glyph font under
/// a dedicated alias that the generated hook can use just for the icon.
fn copy_dejavu_icon_font(data_dir: &Path) -> Result<bool> {
    let Some(root) = data_dir.parent() else {
        return Ok(false);
    };
    let src = root.join("renpy").join("common").join("DejaVuSans.ttf");
    if !src.is_file() {
        return Ok(false);
    }
    let dst = data_dir.join("fonts").join("tl_icons.ttf");
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&src, &dst).with_context(|| format!("copying icon font {}", src.display()))?;
    Ok(true)
}

/// Every font the game references, so they can all be remapped to the target-language
/// font: both the `.ttf`/`.otf`/`.ttc` files present (path relative to the data dir)
/// and any font paths quoted in `.rpy` scripts. The `tl/` tree is skipped.
fn collect_font_refs(data_dir: &Path) -> Vec<String> {
    let mut refs = std::collections::BTreeSet::new();
    let mut stack = vec![data_dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().and_then(|n| n.to_str()) != Some("tl") {
                    stack.push(p);
                }
                continue;
            }
            match p.extension().and_then(|x| x.to_str()) {
                Some("ttf") | Some("otf") | Some("ttc") => {
                    if let Ok(rel) = p.strip_prefix(data_dir) {
                        refs.insert(rel.to_string_lossy().replace('\\', "/"));
                    }
                }
                Some("rpy") => {
                    if let Ok(txt) = std::fs::read_to_string(&p) {
                        for r in font_strings(&txt) {
                            refs.insert(r);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // Don't remap our own font onto itself.
    refs.remove("fonts/tl_font.ttf");
    // Drop build globs like "game/**.ttf" (from a `build.classify` line) — they're not
    // real font names, so remapping them is dead weight.
    refs.into_iter()
        .filter(|r| !r.contains('*') && !r.contains('?'))
        .collect()
}

/// Quoted font paths (`"…​.ttf"` / `.otf` / `.ttc`) referenced in a `.rpy` script.
fn font_strings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            let start = i + 1;
            let mut j = start;
            while j < b.len() && b[j] != q && b[j] != b'\n' {
                j += 1;
            }
            if j < b.len() && b[j] == q {
                let inner = &text[start..j];
                let low = inner.to_ascii_lowercase();
                if low.ends_with(".ttf") || low.ends_with(".otf") || low.ends_with(".ttc") {
                    // Ren'Py font paths are relative to the game dir; drop a leading `/`.
                    out.push(inner.trim_start_matches('/').to_string());
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The game's bundled Ren'Py launcher: a `<name>.exe` at the bundle root next to a
/// matching `<name>.py`, with a `renpy/` directory present. Running
/// `<exe> <root> translate <lang>` drives Ren'Py's own translation generation.
fn find_launcher(root: &Path) -> Option<PathBuf> {
    if !root.join("renpy").is_dir() {
        return None;
    }
    for e in std::fs::read_dir(root).ok()?.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("exe") {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                if root.join(format!("{stem}.py")).exists() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// A Ren'Py `tl/` language directory name: lowercase ASCII letters/digits/`_`.
fn normalize_lang(lang: &str) -> String {
    let s: String = lang
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_lowercase();
    if s.is_empty() {
        "translated".to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(src: &str) -> Vec<TransUnit> {
        let mut out = Vec::new();
        let mut py_seen = HashSet::new();
        extract_rpy("script.rpy", src, &mut out, &mut py_seen);
        harvest_screen_call_arguments(&[("script.rpy".to_string(), src.to_string())], &mut out);
        out
    }

    #[test]
    fn indexed_screen_arguments_and_defaults_are_display_text() {
        let src = r##"screen manga(text1="Default sound", color1="red", pos=[]):
    for i in range(len(text1)):
        text text1[i] color color1
label start:
    show screen manga(text1="Slurp!", color1="blue", pos=[10, 20])
    call screen manga("Smack!", "green")
screen caller():
    use manga(text1="Slurp!", color1="cyan")
"##;
        let units = extract(src);
        for text in ["Default sound", "Slurp!", "Smack!"] {
            let u = units.iter().find(|u| u.source == text).unwrap();
            assert!(
                u.pointer.starts_with("screenchars#manga#text1#"),
                "{units:?}"
            );
        }
        for code in ["red", "blue", "green", "cyan"] {
            assert!(!units.iter().any(|u| u.source == code), "{units:?}");
        }
        assert_eq!(units.iter().filter(|u| u.source == "Slurp!").count(), 1);
    }

    #[test]
    fn script_editor_diagnostics_and_screen_variable_keys_are_not_text() {
        let src = r##"define outlines = [(3, "#1a1a1aa5", 0, 0)]
init python:
    def edit_script():
        path = renpy.loader.transfn("script.rpy")
        with open(path, "w") as f:
            f.writelines(lines)
        renpy.notify("Source file updated!")
    def save_game():
        renpy.notify("Save failed!")
screen hud():
    timer 1 action SetScreenVariable("parametr", 0)
    timer 1 action SetVariable("tooltip_text", "Map")
    default tag = renpy.get_showing_tags("master", sort=True)[0]
label start:
    a "Hello!"
"##;
        let units = extract(src);
        for text in [
            "#1a1a1aa5",
            "Source file updated!",
            "parametr",
            "tooltip_text",
            "master",
        ] {
            assert!(!units.iter().any(|u| u.source == text), "{units:?}");
        }
        for text in ["Save failed!", "Map", "Hello!"] {
            assert!(units.iter().any(|u| u.source == text), "{units:?}");
        }
    }

    #[test]
    fn indexed_screen_hook_translates_before_glyph_split_and_restores_scope() {
        use crate::model::Status;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(GENERATED_RPY), "# Test overlay\n").unwrap();
        let mut unit = TransUnit::new(
            "script.rpy",
            "screenchars#manga#text1#1:6",
            UnitKind::Term,
            "Slurp!",
        );
        unit.translation = Some("Translated sound".to_string());
        unit.status = Status::Translated;
        append_screen_character_hook(tmp.path(), "thai", &[unit]).unwrap();
        let source = std::fs::read_to_string(tmp.path().join(GENERATED_RPY)).unwrap();
        let block = source.split("init 999 python:\n").nth(1).unwrap();
        let script = format!(
            r#"
import sys, types, textwrap
class SLScreen:
    name = 'manga'
    def execute(self, context):
        if context.scope.get('fail'):
            raise ValueError('test')
        return list(context.scope['text1'])
slast = types.ModuleType('renpy.sl2.slast')
slast.SLScreen = SLScreen
sys.modules['renpy.sl2.slast'] = slast
_preferences = types.SimpleNamespace(language='thai')
exec(compile(textwrap.dedent({block:?}), 'overlay', 'exec'))
context = types.SimpleNamespace(scope={{'text1': 'Slurp!', 'color1': 'red'}})
assert ''.join(SLScreen().execute(context)) == 'Translated sound'
assert context.scope == {{'text1': 'Slurp!', 'color1': 'red'}}
_preferences.language = None
assert ''.join(SLScreen().execute(context)) == 'Slurp!'
_preferences.language = 'thai'
context.scope['fail'] = True
try:
    SLScreen().execute(context)
except ValueError:
    pass
else:
    raise AssertionError('exception not preserved')
assert context.scope['text1'] == 'Slurp!'
"#
        );
        let output = Command::new("python")
            .args(["-c", &script])
            .output()
            .expect("Python for generated overlay test");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn a_dict_closing_at_column_zero_does_not_end_the_python_block() {
        // Hand-formatted game code indents a dict's body but puts its closing brace
        // back at column 0. Indent alone reads that as the end of `init python:`, so
        // everything after it — here the objective text the HUD shows — was silently
        // dropped. Seen on a real game (mnovel00: `story/adv_house.rpy`).
        let src = "init python:
                   
    ADV_HOUSE_NAMES = {
                   
    \"home_room\": \"僕の部屋\",
                   }
                   
    def adv_house_objective_text():
                   
        return \"家の中を探索する\"
";
        let units = extract(src);
        let sources: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        assert!(
            sources.contains(&"家の中を探索する"),
            "the block continues past the column-0 brace: {sources:?}"
        );
        assert!(
            sources.contains(&"僕の部屋"),
            "the dict value itself: {sources:?}"
        );
    }

    #[test]
    fn logging_calls_are_not_display_text() {
        // A voice-runtime plugin logs with format placeholders; that is developer
        // output, not a line anyone reads in game.
        let src = "init python:
                   
    def f():
                   
        _runtime_voice_log(\"voice manifest lookup file={} line={}\")
                   
        print(\"reloading config\")
                   
        renpy.notify(\"ボイス生成完了\")
";
        let units = extract(src);
        let sources: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        assert!(
            !sources.iter().any(|s| s.contains("voice manifest")),
            "{sources:?}"
        );
        assert!(!sources.contains(&"reloading config"), "{sources:?}");
        assert!(
            sources.contains(&"ボイス生成完了"),
            "a notify IS shown: {sources:?}"
        );
    }

    #[test]
    fn extracts_player_ui_before_export_and_skips_developer_tools() {
        let d = tempfile::tempdir().unwrap();
        let game = d.path().join("game");
        let common = d.path().join("renpy/common");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::create_dir_all(&common).unwrap();
        std::fs::write(game.join("script.rpy"), "label start:\n    \"Hello\"\n").unwrap();
        std::fs::write(common.join("00library.rpy"),
            "init python:\n    quit = __(\"Are you sure you want to quit?\")\n    duplicate = _(\"Hello\")\n    again = _(\"Are you sure you want to quit?\")\n    asset = \"gui/button.png\"\n    # _(\"Comment\")\n").unwrap();
        std::fs::write(
            common.join("00director.rpy"),
            "init python:\n    tag = _(\"(transform)\")\n",
        )
        .unwrap();
        std::fs::write(
            common.join("_errorhandling.rpym"),
            "init python:\n    error = _(\"Open traceback\")\n",
        )
        .unwrap();
        let units = RenpyEngine
            .extract(d.path(), &ExtractOpts::default())
            .unwrap();
        assert_eq!(units.len(), 2, "{units:?}");
        let ui = units
            .iter()
            .find(|u| u.source == "Are you sure you want to quit?")
            .unwrap();
        assert_eq!(ui.file, "renpy/common/00library.rpy");
        assert!(ui.pointer.starts_with("str#"));
        assert_eq!(tl_source_lang(&units), None);
        let rescanned = RenpyEngine
            .extract(d.path(), &ExtractOpts::default())
            .unwrap();
        assert_eq!(
            units
                .iter()
                .map(|u| (&u.file, &u.pointer, &u.source))
                .collect::<Vec<_>>(),
            rescanned
                .iter()
                .map(|u| (&u.file, &u.pointer, &u.source))
                .collect::<Vec<_>>()
        );
        let from_game = RenpyEngine.extract(&game, &ExtractOpts::default()).unwrap();
        assert_eq!(from_game.len(), units.len());
    }

    #[test]
    fn export_tl_from_source_retags_and_splices() {
        use crate::model::Status;
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("game");
        let ten = game.join("tl").join("english");
        std::fs::create_dir_all(&ten).unwrap();
        let src = "translate english a1:\n    e \"Hello\"\n\ntranslate english strings:\n    old \"X\"\n    new \"World\"\n";
        std::fs::write(ten.join("script.rpy"), src).unwrap();

        let mut units = Vec::new();
        extract_from_tl("tl/english/script.rpy", "english", src, &mut units, &mut HashSet::new());
        for u in &mut units {
            u.translation = Some(format!("T:{}", u.source));
            u.status = Status::Translated;
        }
        let out = export_tl_from_source(&game, "english", &units, "Thai").unwrap();
        assert!(out.files >= 1);

        let thai =
            std::fs::read_to_string(game.join("tl").join("thai").join("script.rpy")).unwrap();
        assert!(
            thai.contains("translate thai a1:"),
            "retagged dialogue: {thai}"
        );
        assert!(thai.contains("translate thai strings:"), "retagged strings");
        assert!(thai.contains("\"T:Hello\""), "dialogue spliced");
        assert!(thai.contains("\"T:World\""), "strings `new` spliced");
        assert!(thai.contains("old \"X\""), "the `old` key is preserved");
        assert!(!thai.contains("translate english"), "no source tag left");
        // The source tree is never modified (idempotent re-export).
        assert_eq!(
            std::fs::read_to_string(ten.join("script.rpy")).unwrap(),
            src
        );
    }

    /// A menu caption that is nothing but interpolation tags is a template, not
    /// text — translating "[first_text]" would retag every option identically.
    #[test]
    fn extract_rpy_skips_pure_interpolation_menu_captions() {
        let src = "label pick:\n\
                   menu:\n\
                   \"[first_text]\":\n\
                   jump a\n\
                   \"第一次进课堂\":\n\
                   jump b\n\
                   \"季雅和[Yua] - 双人小手\":\n\
                   jump c\n\
                   \"Go left\" if flag:\n\
                   jump d\n";
        let mut units = Vec::new();
        extract_rpy("script.rpy", src, &mut units, &mut HashSet::new());
        let sources: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        assert!(!sources.contains(&"[first_text]"), "{sources:?}");
        assert!(sources.contains(&"第一次进课堂"), "{sources:?}");
        assert!(sources.contains(&"季雅和[Yua] - 双人小手"), "{sources:?}");
        assert!(sources.contains(&"Go left"), "{sources:?}");
        assert!(
            units.iter().all(|u| u.kind == UnitKind::Choice),
            "{units:?}"
        );
    }

    /// City Lights ships its replay menus as base-script Chinese literals the
    /// tl tree never covers; the auto merge must surface them as units, while a
    /// caption the tree's strings block does cover must not be duplicated.
    #[test]
    fn merge_auto_tl_source_keeps_uncovered_base_menu_captions() {
        let tl = vec![TransUnit::new(
            "tl/chinese/script.rpy",
            "27:6",
            UnitKind::Dialogue,
            "季雅说了一句话",
        )];
        let base = vec![
            TransUnit::new("script.rpy", "5:8", UnitKind::Term, "STRENGTH"),
            TransUnit::new("script.rpy", "7:18", UnitKind::Choice, "第一次进课堂"),
            TransUnit::new("script.rpy", "9:6", UnitKind::Choice, "已覆盖"),
            TransUnit::new("script.rpy", "11:16", UnitKind::Dialogue, "English line"),
        ];
        let mut tree_olds = HashSet::new();
        tree_olds.insert("已覆盖".to_string());

        let got = merge_auto_tl_source(tl, base, &tree_olds);
        let sources: Vec<&str> = got.iter().map(|u| u.source.as_str()).collect();
        assert!(sources.contains(&"季雅说了一句话"), "tree stays primary: {sources:?}");
        assert!(sources.contains(&"STRENGTH"), "terms still merge: {sources:?}");
        assert!(
            sources.contains(&"第一次进课堂"),
            "uncovered base caption surfaces: {sources:?}"
        );
        assert!(!sources.contains(&"已覆盖"), "covered caption not duplicated");
        assert!(!sources.contains(&"English line"), "base dialogue stays out");
    }

    /// Base-script menu captions export through a strings block — Ren'Py
    /// matches menu choices before interpolation, so "[Yua]" must stay a tag
    /// in the `old` key or the caption never translates.
    #[test]
    fn export_tl_from_source_writes_base_menu_strings_block() {
        use crate::model::Status;
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("game");
        let src_dir = game.join("tl").join("english");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = "translate english a1:\n    e \"Hello\"\n";
        std::fs::write(src_dir.join("script.rpy"), src).unwrap();

        let mut units = Vec::new();
        extract_from_tl(
            "tl/english/script.rpy",
            "english",
            src,
            &mut units,
            &mut HashSet::new(),
        );
        for u in &mut units {
            u.translation = Some("สวัสดี".to_string());
            u.status = Status::Translated;
        }
        for (source, translation, applied) in [
            ("第一次进课堂", "เข้าห้องเรียนครั้งแรก", true),
            ("季雅和[Yua] - 双人小手", "จียาและ[Yua] - มือคู่", true),
            ("ยังไม่แปล", "", false),
        ] {
            let mut u = TransUnit::new("script.rpy", "7:18", UnitKind::Choice, source);
            u.translation = applied.then(|| translation.to_string());
            u.status = if applied { Status::Translated } else { Status::Untranslated };
            units.push(u);
        }

        export_tl_from_source(&game, "english", &units, "Thai").unwrap();

        let menus =
            std::fs::read_to_string(game.join("tl").join("thai").join("rpgtl_menus.rpy"))
                .unwrap();
        assert!(menus.contains("translate thai strings:"), "{menus}");
        assert!(
            menus.contains("old \"第一次进课堂\"\n    new \"เข้าห้องเรียนครั้งแรก\""),
            "{menus}"
        );
        assert!(
            menus.contains("old \"季雅和[Yua] - 双人小手\"\n    new \"จียาและ[Yua] - มือคู่\""),
            "tags survive as tags: {menus}"
        );
        assert!(!menus.contains("ยังไม่แปล"), "untranslated stay out: {menus}");
        // The retagged tree file is untouched by the menu captions.
        let thai = std::fs::read_to_string(game.join("tl").join("thai").join("script.rpy"))
            .unwrap();
        assert!(thai.contains("\"สวัสดี\""), "{thai}");
        assert!(!thai.contains("第一次进课堂"), "{thai}");
    }

    #[test]
    fn tl_source_export_puts_base_ui_in_runtime_hook_without_duplicate_old() {
        use crate::model::Status;
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("game");
        let ten = game.join("tl").join("english");
        std::fs::create_dir_all(&ten).unwrap();
        let src = "translate english strings:\n    old \"FUERZA\"\n    new \"STRENGTH\"\n";
        std::fs::write(ten.join("script.rpy"), src).unwrap();

        let mut units = Vec::new();
        extract_from_tl("tl/english/script.rpy", "english", src, &mut units, &mut HashSet::new());
        units[0].translation = Some("พละกำลัง".to_string());
        units[0].status = Status::Translated;
        for (pointer, source, translation) in [
            ("10:11", "HABILIDADES", "ทักษะ"),
            ("screenarg#30:6", "FUERZA", "พละกำลัง"),
        ] {
            let mut unit = TransUnit::new("script.rpy", pointer, UnitKind::Term, source);
            unit.translation = Some(translation.to_string());
            unit.status = Status::Translated;
            units.push(unit);
        }

        export_tl_from_source(&game, "english", &units, "Thai").unwrap();

        let thai = std::fs::read_to_string(game.join("tl/thai/script.rpy")).unwrap();
        assert_eq!(thai.matches("old \"FUERZA\"").count(), 1, "{thai}");
        assert!(thai.contains("new \"พละกำลัง\""), "{thai}");

        let hook = std::fs::read_to_string(game.join(GENERATED_RPY)).unwrap();
        assert!(hook.contains("\"HABILIDADES\": \"ทักษะ\""), "{hook}");
        assert!(hook.contains("\"FUERZA\": \"พละกำลัง\""), "{hook}");
        assert!(
            !hook.contains("old \"FUERZA\""),
            "hook-only mapping must not declare a duplicate Ren'Py string: {hook}"
        );
    }

    /// A game whose dialogue lives in base `.rpy` but that also ships a stray
    /// `tl/<lang>/common.rpy` (the SDK UI strings) must stay on the normal
    /// `renpy translate` path. Picking tl-source mode off those few units retagged
    /// that one file and skipped every line of the game, while export still
    /// reported success ("Wrote 1 Ren'Py translation file(s)").
    #[test]
    fn a_stray_tl_tree_does_not_outweigh_the_base_scripts() {
        let mut units = Vec::new();
        // The game's own dialogue: base scripts, spliceable pointers.
        let script = "label a:\n    e \"Hello\"\n    e \"There\"\n    e \"Friend\"\n";
        let mut py_seen = HashSet::new();
        extract_rpy("story.rpy", script, &mut units, &mut py_seen);
        assert!(units.len() >= 3, "base units extracted: {}", units.len());
        // Plus a shipped tl/japanese/common.rpy — a handful of UI strings.
        let common =
            "translate japanese strings:\n    old \"Quit?\"\n    new \"\u{7d42}\u{4e86}?\"\n";
        extract_from_tl("tl/japanese/common.rpy", "japanese", common, &mut units, &mut HashSet::new());
        assert!(
            units.iter().any(|u| u.file.starts_with("tl/")),
            "the stray tl/ unit is in the list"
        );

        assert_eq!(
            tl_source_lang(&units),
            None,
            "base scripts outnumber the tl/ tree ⇒ normal `renpy translate` path"
        );

        // The real tl-source case still wins: strip the base units and the tl/ tree
        // is all that's left.
        let only_tl: Vec<_> = units
            .into_iter()
            .filter(|u| u.file.starts_with("tl/"))
            .collect();
        assert_eq!(tl_source_lang(&only_tl), Some("japanese".to_string()));
    }

    #[test]
    fn export_tl_from_source_escapes_literal_percent() {
        use crate::model::Status;
        // A translation with a literal `%` must be written as `%%`: Ren'Py runs a say
        // string through `%`-substitution, so a bare `%` before a letter crashes at
        // runtime ("unsupported format character"). Regression: the tl-source splice
        // path used to skip the escaping that `fill_tl` applies.
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("game");
        let ten = game.join("tl").join("english");
        std::fs::create_dir_all(&ten).unwrap();
        let src = "translate english a1:\n    e \"Discount\"\n";
        std::fs::write(ten.join("script.rpy"), src).unwrap();

        let mut units = Vec::new();
        extract_from_tl("tl/english/script.rpy", "english", src, &mut units, &mut HashSet::new());
        for u in &mut units {
            u.translation = Some("ลด 50% วันนี้".to_string());
            u.status = Status::Translated;
        }
        export_tl_from_source(&game, "english", &units, "Thai").unwrap();

        let thai =
            std::fs::read_to_string(game.join("tl").join("thai").join("script.rpy")).unwrap();
        assert!(thai.contains("50%%"), "literal percent doubled: {thai}");
        assert!(
            !thai.contains("50% "),
            "no bare `% ` left that Ren'Py would misread"
        );
    }

    #[test]
    fn extract_from_tl_reads_english_dialogue_and_strings() {
        // A tl/english/ file: dialogue blocks (say line = English, the `#` original and
        // the `<id>` are left alone) + a strings block (each `new` = English source).
        let src = r#"translate english start_1a2b:
    # e "Привет"
    e "Hello there"

translate english start_3c4d:
    "Narration line."

translate english strings:
    # game/script.rpy:10
    old "Виктория"
    new "Victoria"

translate english python:
    e = Character("x")
"#;
        let mut out = Vec::new();
        extract_from_tl("tl/english/script.rpy", "english", src, &mut out, &mut HashSet::new());

        let sources: Vec<&str> = out.iter().map(|u| u.source.as_str()).collect();
        assert_eq!(sources, vec!["Hello there", "Narration line.", "Victoria"]);
        // No Cyrillic (the `old`/comment original) and no python-block code leaked in.
        assert!(!sources
            .iter()
            .any(|s| s.contains('В') || s.contains("Character")));
        // Speaker captured from the say prefix; kinds correct.
        assert_eq!(out[0].context.as_deref(), Some("e"));
        assert_eq!(out[0].kind, UnitKind::Dialogue);
        assert_eq!(out[1].context, None); // narration has no speaker
        assert_eq!(out[2].kind, UnitKind::Term); // a strings entry
                                                 // Byte spans are exact: content[span] == the source string.
        for u in &out {
            let (s, l) = parse_pointer(&u.pointer).unwrap();
            assert_eq!(&src[s..s + l], u.source);
        }
    }

    #[test]
    fn extracts_say_menu_and_skips_code() {
        let src = r#"
define e = Character("Eileen")

label start:
    "Narration line."
    e "Hello there."
    e happy "With attributes." with vpunch
    voice "audio/v1.ogg"
    menu:
        "Pick one?"
        "First choice":
            e "You picked first."
        "Second choice" if points > 3:
            pass

screen hud():
    text "This is UI, not dialogue."

init python:
    x = "code string"
"#;
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();

        assert!(texts.contains(&"Narration line."));
        assert!(texts.contains(&"Hello there."));
        assert!(texts.contains(&"With attributes."));
        assert!(texts.contains(&"Pick one?"));
        assert!(texts.contains(&"First choice"));
        assert!(texts.contains(&"Second choice"));
        assert!(texts.contains(&"You picked first."));

        // Code / asset strings must NOT be extracted.
        assert!(!texts.contains(&"audio/v1.ogg"));
        assert!(!texts.iter().any(|t| t.contains("Eileen")));

        // Bare screen literals and multi-word python strings ARE harvested now
        // (as Term units, translated via the strings table at display time).
        let ui = units
            .iter()
            .find(|u| u.source == "This is UI, not dialogue.")
            .unwrap();
        assert_eq!(ui.kind, UnitKind::Term);
        let code = units.iter().find(|u| u.source == "code string").unwrap();
        assert_eq!(code.kind, UnitKind::Term);
        assert!(
            code.pointer.starts_with("str#"),
            "python strings are display-matched, not spliced"
        );
    }

    #[test]
    fn init_prefixed_screen_and_style_blocks_are_skipped() {
        // `init [priority] screen/style/...:` bodies are screen-language / style
        // props, not dialogue. Regression: MilfyCity's screens.rpy uses this form,
        // and asset paths + property kwargs were being mis-extracted as Dialogue.
        let src = r#"
init -1 style frame:
    background Frame("gui/frame.png", gui.frame_borders, tile=gui.frame_tile)

init -1 style input:
    properties gui.text_properties("input", accent=True)

init -501 screen Log_scr():
    tag menu
    add "main_menu"
    text "who" id "who"

label start:
    e "Real dialogue."
"#;
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();

        assert!(texts.contains(&"Real dialogue."), "kept real dialogue");
        for junk in ["gui/frame.png", "input", "main_menu", "who"] {
            assert!(
                !texts.contains(&junk),
                "must skip screen/style junk: {junk}"
            );
        }
    }

    /// An `image <name>:` ATL block holds bare quoted frame filenames that parse
    /// exactly like narration. Regression: a real game's walk-cycle animations gave
    /// 58 Dialogue units of `images/walk/walk_0007.png`, every one of them stuck at
    /// Failed (the model echoes the path, the asset-path guard rejects it).
    #[test]
    fn image_atl_blocks_are_skipped() {
        let src = r#"
image walk_anim:
    "images/walk/walk_0007.png"
    pause 0.12
    "images/walk/walk_0009.png"
    repeat

image endingbg_scroll:
    contains:
        "images/endingbg.png"
        xanchor 0 yanchor 0

image bg room = "images/bg/room.png"

label start:
    e "Real dialogue."
    "Narration too."
"#;
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();

        assert!(
            texts.contains(&"Real dialogue."),
            "kept real dialogue: {texts:?}"
        );
        assert!(
            texts.contains(&"Narration too."),
            "kept narration: {texts:?}"
        );
        for junk in [
            "images/walk/walk_0007.png",
            "images/walk/walk_0009.png",
            "images/endingbg.png",
            "images/bg/room.png",
        ] {
            assert!(
                !texts.contains(&junk),
                "ATL frame path must not be extracted: {junk}"
            );
        }
    }

    /// The python-string harvest keyed "is this display text?" off a space between
    /// words, which Japanese/Chinese/Korean/Thai don't write — so a whole JP
    /// sentence looked like one identifier and was dropped. Regression from a real
    /// game: the HUD room name, the day counter and a `call screen` popup all
    /// stayed Japanese with no unit to translate.
    #[test]
    fn japanese_python_strings_are_harvested_without_spaces() {
        let src = r#"
init python:
    HUD_LAYOUT = {
        "day_label": {"content": '[day_count]日目', "x": 20},
        "place_label": {"content": '[place]', "x": 20},
    }

label start:
    $ place = "キッチン"
    $ chosen_room = "kitchen"
    $ style_name = "input_prompt"
    call screen notify_dialog("家の中を探索して、気になるものを調べる。", title="システム説明")
    e "Real dialogue."
"#;
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();

        for want in [
            "キッチン",
            "[day_count]日目",
            "家の中を探索して、気になるものを調べる。",
            "システム説明",
        ] {
            assert!(
                texts.contains(&want),
                "JP display string must be harvested: {want} in {texts:?}"
            );
        }
        // ASCII single-word identifiers/keys stay out — the whitespace rule still
        // governs Latin text.
        for junk in ["kitchen", "input_prompt", "day_label", "content"] {
            assert!(
                !texts.contains(&junk),
                "ASCII identifier must stay out: {junk}"
            );
        }
    }

    #[test]
    fn speaker_and_kind_are_classified() {
        let units = extract("    e \"Hi.\"\n    \"Narr.\"\n    \"Choice\":\n");
        assert_eq!(units[0].kind, UnitKind::Dialogue);
        assert_eq!(units[0].context.as_deref(), Some("e"));
        assert_eq!(units[1].kind, UnitKind::Dialogue);
        assert_eq!(units[1].context, None); // narrator
        assert_eq!(units[2].kind, UnitKind::Choice);
        assert_eq!(units[2].context, None);
    }

    #[test]
    fn pointer_spans_the_inner_content() {
        let src = "    e \"Hello.\"\n";
        let units = extract(src);
        let (start, len) = parse_pointer(&units[0].pointer).unwrap();
        assert_eq!(&src[start..start + len], "Hello.");
    }

    #[test]
    fn gettext_strings_extracted_even_in_screens() {
        let src = r#"
screen main_menu():
    textbutton _("Start Game") action Start()
    textbutton "Unwrapped" action NullAction()
    text _("Options")

label x:
    $ renpy.notify(_("Progress saved."))
"#;
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        assert!(texts.contains(&"Start Game"));
        assert!(texts.contains(&"Options"));
        assert!(texts.contains(&"Progress saved."));
        // Unwrapped screen text (no _()) is harvested too, as a spliceable Term.
        let unwrapped = units.iter().find(|u| u.source == "Unwrapped").unwrap();
        assert_eq!(unwrapped.kind, UnitKind::Term);
        assert!(
            !unwrapped.pointer.starts_with("str#"),
            "screen literals keep a byte span"
        );
        assert_eq!(
            units
                .iter()
                .find(|u| u.source == "Start Game")
                .unwrap()
                .kind,
            UnitKind::Term
        );
    }

    #[test]
    fn two_argument_say_extracts_dialogue_not_speaker() {
        // `"Speaker" "dialogue"` — extract the line, keep the name as context.
        let units = extract("    \"Sylvie\" \"Hi there!\"\n    \"Me\" \"Let's go.\"\n");
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].source, "Hi there!");
        assert_eq!(units[0].context.as_deref(), Some("Sylvie"));
        assert_eq!(units[0].kind, UnitKind::Dialogue);
        assert_eq!(units[1].source, "Let's go.");
        assert_eq!(units[1].context.as_deref(), Some("Me"));
        // The speaker names must not be extracted as their own units.
        assert!(!units
            .iter()
            .any(|u| u.source == "Sylvie" || u.source == "Me"));
    }

    #[test]
    fn gettext_say_is_not_double_counted() {
        // `e _("Hi")` yields exactly one unit, not one for the say and one for _().
        let units = extract("    e _(\"Hi\")\n");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].source, "Hi");
    }

    #[test]
    fn multiline_define_body_skips_bare_strings_keeps_gettext() {
        let src = "\
define ay = Character(
    _(\"Ayumi\"),
    what_color=\"#fff\",
)

default akane_data = {
    \"name\": _(\"Akane\"),
    \"relation\": _(\"step dad\"),
    \"hair_color\": \"#a83\",
    \"portrait\": \"images/akane.png\",
}

label start:
    ay \"Nice to meet you.\"
";
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        // `_()` strings inside the multi-line data are still harvested.
        assert!(texts.contains(&"Ayumi"));
        assert!(texts.contains(&"Akane"));
        assert!(texts.contains(&"step dad"));
        // Bare colour / asset / dict-key strings in the body are not extracted.
        assert!(!texts.contains(&"#fff"));
        assert!(!texts.contains(&"#a83"));
        assert!(!texts.contains(&"images/akane.png"));
        assert!(!texts.iter().any(|t| t.contains("hair_color")));
        // Normal dialogue after the block still works.
        assert!(texts.contains(&"Nice to meet you."));
    }

    #[test]
    fn font_strings_finds_quoted_font_paths() {
        let src = "define gui.text_font = \"gui/fonts/Dialog Regular.ttf\"\n\
                   define x = \"/gui/fonts/Title.otf\"\n\
                   text \"not a font\"\n\
                   font \"phone/JetBrains.TTC\"\n";
        let mut got = font_strings(src);
        got.sort();
        assert_eq!(
            got,
            vec![
                "gui/fonts/Dialog Regular.ttf".to_string(),
                "gui/fonts/Title.otf".to_string(), // leading slash dropped
                "phone/JetBrains.TTC".to_string(), // case-insensitive extension
            ]
        );
    }

    #[test]
    fn add_language_button_after_last_and_idempotent() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::write(
            root.join("screens.rpy"),
            "    vbox:\n        textbutton \"English\" action Language(None)\n        textbutton \"Espanol\" action Language(\"spanish\")\n",
        )
        .unwrap();

        add_language_option(root, "thai", "\u{e44}\u{e17}\u{e22}").unwrap();
        let c = std::fs::read_to_string(root.join("screens.rpy")).unwrap();
        // Added after the last existing button, with the same 8-space indent.
        assert!(
            c.contains("        textbutton \"\u{e44}\u{e17}\u{e22}\" action Language(\"thai\")")
        );

        // Re-running does not duplicate it.
        add_language_option(root, "thai", "\u{e44}\u{e17}\u{e22}").unwrap();
        let c2 = std::fs::read_to_string(root.join("screens.rpy")).unwrap();
        assert_eq!(c2.matches("Language(\"thai\")").count(), 1);
    }

    #[test]
    fn add_language_button_after_imagebutton_block() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::write(
            root.join("screens.rpy"),
            r#"screen preferences():
    vbox:
        imagebutton:
            idle "english_idle.png"
            action Language(None)
            hover "english_hover.png"
        imagebutton:
            idle "spanish_idle.png"
            action Language("spanish")
            hover "spanish_hover.png"
        text "Language footer"
"#,
        )
        .unwrap();

        add_language_option(root, "thai", "\u{e44}\u{e17}\u{e22}").unwrap();
        let content = std::fs::read_to_string(root.join("screens.rpy")).unwrap();
        let hover = content
            .find("            hover \"spanish_hover.png\"")
            .unwrap();
        let thai = content
            .find("        textbutton \"\u{e44}\u{e17}\u{e22}\" action Language(\"thai\")")
            .unwrap();
        let footer = content.find("        text \"Language footer\"").unwrap();

        assert!(
            thai > hover,
            "the new button must follow the complete imagebutton block"
        );
        assert!(
            thai < footer,
            "the new button must remain beside the other controls"
        );
        assert!(!content.contains(
            "            textbutton \"\u{e44}\u{e17}\u{e22}\" action Language(\"thai\")"
        ));
    }

    #[test]
    fn repairs_language_button_nested_by_v0190() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::write(
            root.join("screens.rpy"),
            r#"screen preferences():
    vbox:
        imagebutton:
            idle "english_idle.png"
            action Language(None)
            textbutton "ไทย" action Language("thai")
            hover "english_hover.png"
        text "Language footer"
"#,
        )
        .unwrap();

        add_language_option(root, "thai", "\u{e44}\u{e17}\u{e22}").unwrap();
        let content = std::fs::read_to_string(root.join("screens.rpy")).unwrap();
        let hover = content
            .find("            hover \"english_hover.png\"")
            .unwrap();
        let thai = content
            .find("        textbutton \"\u{e44}\u{e17}\u{e22}\" action Language(\"thai\")")
            .unwrap();
        let footer = content.find("        text \"Language footer\"").unwrap();

        assert!(hover < thai && thai < footer);
        assert_eq!(content.matches("Language(\"thai\")").count(), 1);
        assert!(!content.contains(
            "            textbutton \"\u{e44}\u{e17}\u{e22}\" action Language(\"thai\")"
        ));
    }

    #[test]
    fn normalize_lang_is_lowercase_ascii() {
        assert_eq!(normalize_lang("Thai"), "thai");
        assert_eq!(normalize_lang("thai"), "thai");
        assert_eq!(
            normalize_lang("Brazilian Portuguese"),
            "brazilianportuguese"
        );
        assert_eq!(normalize_lang("\u{e44}\u{e17}\u{e22}"), "translated"); // non-ASCII -> fallback
    }

    #[test]
    fn stale_companions_maps_rpy_to_rpyc() {
        let eng = RenpyEngine;
        assert_eq!(
            eng.stale_companions("script.rpy"),
            vec!["script.rpyc".to_string()]
        );
        assert_eq!(
            eng.stale_companions("scripts/ch1.rpy"),
            vec!["scripts/ch1.rpyc".to_string()]
        );
        assert!(eng.stale_companions("notes.txt").is_empty());
    }

    // Regression (City Lights & Love Bites, 2026-09-18 — docs/cases): unrpyc
    // renders a screen whose compiled body is empty as a bare `screen name()`
    // header, exits 0 anyway, and the game then refuses to boot.
    #[test]
    fn repair_decompiled_rpy_gives_an_empty_screen_its_pass_body() {
        let broken = "screen ci_replay_transport_controls()\n\
                      # Decompiled by unrpyc: https://github.com/CensoredUsername/unrpyc\n";
        let fixed = repair_decompiled_rpy(broken).expect("should repair");
        assert_eq!(
            fixed,
            "screen ci_replay_transport_controls():\n    pass\n\
             # Decompiled by unrpyc: https://github.com/CensoredUsername/unrpyc\n"
        );
    }

    #[test]
    fn repair_decompiled_rpy_fixes_mid_file_and_keeps_neighbors() {
        let broken = "label start:\n    \"Hello.\"\n\nscreen stub()\n# Decompiled by unrpyc\n";
        let fixed = repair_decompiled_rpy(broken).expect("should repair");
        assert!(fixed.contains("screen stub():\n    pass\n"));
        assert!(fixed.starts_with("label start:\n    \"Hello.\"\n\n"));
    }

    #[test]
    fn repair_decompiled_rpy_leaves_valid_script_alone() {
        // A screen with a body ends its header with `:` — nothing to repair.
        let healthy = "screen back_button():\n    zorder 150\n    text _(\"Back\")\n";
        assert_eq!(repair_decompiled_rpy(healthy), None);
        // unrpyc's valid one-liner style statements must never be touched.
        let styles = "style phone_call_history_date_text is phone_contacts_date_text\n\
                      style.phone_typing_text.emoji_font = None\n";
        assert_eq!(repair_decompiled_rpy(styles), None);
        // Python assignments that merely start with `screen` don't match either.
        let pythonish = "screen_xy = compute_layout(x)\n";
        assert_eq!(repair_decompiled_rpy(pythonish), None);
    }

    #[test]
    fn find_bundled_python_prefers_host_64bit_and_reads_major() {
        // Build lib dirs for the *host* OS so this runs on any CI platform.
        let os_tok = match std::env::consts::OS {
            "windows" => "windows",
            "macos" => "mac",
            _ => "linux",
        };
        let exe = if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        };

        // Ren'Py 7 layout: a bare `<os>-<arch>` dir (no py-prefix) with a
        // libpython2.7 runtime → Py2; the 64-bit build wins over the 32-bit one.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let p64 = root.join("lib").join(format!("{os_tok}-x86_64"));
        let p32 = root.join("lib").join(format!("{os_tok}-i686"));
        for d in [&p64, &p32] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join(exe), b"").unwrap();
            std::fs::write(d.join("libpython2.7.dll"), b"").unwrap();
        }
        let (found, major) = find_bundled_python(root).expect("interpreter found");
        assert_eq!(found, p64.join(exe), "prefers the 64-bit build");
        assert_eq!(major, PyMajor::Py2);

        // Ren'Py 8 layout: a `py3-<os>-<arch>` prefix → Py3.
        let tmp3 = tempfile::tempdir().unwrap();
        let d3 = tmp3.path().join("lib").join(format!("py3-{os_tok}-x86_64"));
        std::fs::create_dir_all(&d3).unwrap();
        std::fs::write(d3.join(exe), b"").unwrap();
        let (_e, m3) = find_bundled_python(tmp3.path()).expect("py3 interpreter found");
        assert_eq!(m3, PyMajor::Py3);

        // No lib/ (or no runnable interpreter) → None, so extract degrades to the
        // actionable error rather than trying to spawn nothing.
        let empty = tempfile::tempdir().unwrap();
        assert!(find_bundled_python(empty.path()).is_none());
    }

    #[test]
    fn missing_sources_targets_only_compiled_without_source() {
        // Game-safety rule 3 (docs/cases/2026-09-18-renpy-redecompile-clobber):
        // decompile must target exactly the `.rpyc`/`.rpymc` lacking a source
        // sibling — never re-decompile (clobber) files that already have one.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("done.rpyc"), b"x").unwrap();
        std::fs::write(dir.join("done.rpy"), "\"hi\"").unwrap();
        std::fs::write(dir.join("todo.rpyc"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/mod.rpymc"), b"x").unwrap();
        std::fs::create_dir_all(dir.join("tl")).unwrap();
        std::fs::write(dir.join("tl/translation.rpyc"), b"x").unwrap(); // never source

        let mut missing = missing_sources(dir);
        missing.sort();
        let mut expect = vec![dir.join("todo.rpyc"), dir.join("sub/mod.rpymc")];
        expect.sort();
        assert_eq!(missing, expect);
    }

    #[test]
    fn needs_decompile_flags_loose_rpyc_without_source() {
        // Regression (Summertime Saga): a game ships a loose `splash.rpy` yet keeps
        // the bulk of its story as `.rpyc`, so gating decompile on "no .rpy at all"
        // left hundreds of scripts unread. needs_decompile must fire on a `.rpyc`
        // that has no `.rpy` sibling, even when other `.rpy` are present.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("splash.rpy"), b"\"hi\"").unwrap(); // a loose source
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/story.rpyc"), b"x").unwrap(); // compiled, no source
        assert!(needs_decompile(dir), "undecompiled .rpyc must be detected");

        // Once its `.rpy` exists, there's nothing left to decompile → idempotent.
        std::fs::write(dir.join("src/story.rpy"), b"\"hi\"").unwrap();
        assert!(!needs_decompile(dir));

        // `.rpyc` under `tl/` are translations, not game source → ignored.
        std::fs::create_dir_all(dir.join("tl/fr")).unwrap();
        std::fs::write(dir.join("tl/fr/story.rpyc"), b"x").unwrap();
        assert!(!needs_decompile(dir));
    }

    #[test]
    fn control_flow_condition_strings_are_not_choices() {
        // Regression: strings inside `if`/`elif`/`while` conditions (which end in
        // `:`) were extracted as menu choices and translated, corrupting dict keys
        // and comparisons (KeyError at runtime).
        let src = "\
label bgm:
    if selected_dest == \"office\" and current_time in [\"morning\", \"noon\"]:
        play music \"a.ogg\"
    elif selected_dest in areas[\"House\"]:
        play music \"b.ogg\"
    menu:
        \"Go home\":
            jump home
";
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        // Code strings in conditions are NOT extracted.
        assert!(!texts.contains(&"office"));
        assert!(!texts.contains(&"House"));
        assert!(!texts.contains(&"morning"));
        // A real menu choice (string at the start of the line) still is.
        assert!(texts.contains(&"Go home"));
        assert_eq!(
            units.iter().find(|u| u.source == "Go home").unwrap().kind,
            UnitKind::Choice
        );
    }

    #[test]
    fn init_priority_python_block_skips_code_strings() {
        // Regression: a `style="empty"` kwarg inside `init -100 python in …:` was
        // extracted and translated, renaming the style and crashing Ren'Py.
        let src = "\
init -100 python in phone.application:
    def Icon(d):
        rv = Fixed(bg, d, style=\"empty\", xysize=(10, 10))
        note = _(\"Messages\")
        return rv

init 5 python:
    x = \"raw_code_string\"

label start:
    e \"Real dialogue.\"
";
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();
        // Code strings inside the priority-init python blocks are NOT extracted.
        assert!(
            !texts.contains(&"empty"),
            "style name must not be translated"
        );
        assert!(!texts.contains(&"raw_code_string"));
        // A `_()`-wrapped string inside the block is still translatable.
        assert!(texts.contains(&"Messages"));
        // Normal dialogue outside the blocks still works.
        assert!(texts.contains(&"Real dialogue."));
    }

    #[test]
    fn escaped_quotes_are_handled() {
        let src = "    e \"She said \\\"hi\\\" softly.\"\n";
        let units = extract(src);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].source, "She said \\\"hi\\\" softly.");
        let (start, len) = parse_pointer(&units[0].pointer).unwrap();
        assert_eq!(&src[start..start + len], "She said \\\"hi\\\" softly.");
    }

    #[test]
    fn extracts_character_names_literal_and_var_and_skips_the_rest() {
        let defs = "\
init python:
    rin_name = \"\u{308a}\u{3093}\"
    p_name=\"\u{7fd4}\u{592a}\"
    unused = \"nope\"
define rin = Character(rin_name, color=\"#FF69B4\")
define p = Character(p_name)
define e = Character(\"Eileen\")
define narrator = Character(None)
define g = Character(_(\"Gwen\"))
";
        let files = vec![("01_definitions.rpy".to_string(), defs.to_string())];
        let mut units = Vec::new();
        extract_character_names(&files, &mut units);

        let got: std::collections::HashMap<&str, &str> = units
            .iter()
            .map(|u| (u.context.as_deref().unwrap(), u.source.as_str()))
            .collect();
        assert_eq!(got.get("rin"), Some(&"\u{308a}\u{3093}")); // via name variable
        assert_eq!(got.get("p"), Some(&"\u{7fd4}\u{592a}"));
        assert_eq!(got.get("e"), Some(&"Eileen")); // literal
        assert!(!got.contains_key("narrator")); // Character(None)
        assert!(!got.contains_key("g")); // Character(_()) — strings path
                                         // A string var not used by any Character isn't emitted.
        assert!(!units.iter().any(|u| u.source == "nope"));
        assert!(units.iter().all(|u| u.kind == UnitKind::Name));
        assert!(units.iter().all(|u| u.pointer.starts_with("name#")));
    }

    #[test]
    fn remaps_speaker_identifiers_to_character_display_names() {
        let definitions = "\
define jas = Character(_(\"Jasmine\"))
define twi = Character(_(\"Both\"))
";
        let files = vec![("definitions.rpy".to_string(), definitions.to_string())];
        let defs = character_definitions(&files);
        let mut units = extract("    jas \"Hi.\"\n    twi \"Hello.\"\n");

        remap_speaker_contexts(&mut units, &defs);

        let speakers: Vec<_> = units
            .iter()
            .map(|unit| unit.context.as_deref().unwrap())
            .collect();
        assert_eq!(speakers, ["Jasmine (jas)", "Both (twi)"]);
    }

    /// A one-character ASCII string is a key name or a flag, never player text —
    /// `SetVariable("last_pressed", "d")` gave a unit whose translation ("ดี") then
    /// rewrote the character name **Cindy** into "Cinดีy" through the runtime
    /// substring pass.
    #[test]
    fn a_single_ascii_character_is_not_display_text() {
        assert!(!python_display_ok("d", true));
        assert!(!python_display_ok("R", true));
        // Two characters can be a real label ("No", "On"), and a single non-ASCII
        // character is a word in CJK.
        assert!(python_display_ok("No", true));
        assert!(python_display_ok("\u{50d5}", true));
    }

    /// Ren'Py hands `config.replace_text` one TEXT token at a time, **after** its
    /// tokenizer has split the tags out (`renpy/text/text.py`). A quest line stored
    /// as `{color=#fbce6e}The main story is completed.{/color}\n{color=…}…{/color}`
    /// therefore reaches the hook as bare `The main story is completed.` — the whole
    /// -string key never matches, and the line stayed English in-game.
    #[test]
    fn setup_language_also_keys_the_hook_by_text_segment() {
        let d = tempfile::tempdir().unwrap();
        let src = "{color=#fbce6e}The main story is completed.{/color}\\n{color=#a4f1ff}Some new conversations are available.{/color}";
        let tr = "{color=#fbce6e}\u{e40}\u{e19}\u{e37}\u{e49}\u{e2d}\u{e40}\u{e23}\u{e37}\u{e48}\u{e2d}\u{e07}\u{e08}\u{e1a}\u{e41}\u{e25}\u{e49}\u{e27}{/color}\\n{color=#a4f1ff}\u{e21}\u{e35}\u{e1a}\u{e17}\u{e2a}\u{e19}\u{e17}\u{e19}\u{e32}\u{e43}\u{e2b}\u{e21}\u{e48}{/color}";
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &[(src.to_string(), tr.to_string())],
            &BTreeMap::new(),
        )
        .unwrap();
        let out = std::fs::read_to_string(d.path().join("zzz_translator.rpy")).unwrap();

        // The whole string is still a key (that is what a `text "…"` literal needs)…
        assert!(
            out.contains("The main story is completed.{/color}"),
            "{out}"
        );
        // …and so is each TEXT segment on its own, which is all the hook ever sees.
        assert!(
            out.contains("\"The main story is completed.\": \""),
            "segment key missing: {out}"
        );
        assert!(
            out.contains("\"Some new conversations are available.\": \""),
            "second segment key missing: {out}"
        );
    }

    /// Games with a bespoke language menu may map `_preferences.language` to a
    /// display label with a closed dictionary. The generated hook must supply our
    /// language label before that menu can look up an unknown `thai` key.
    #[test]
    fn setup_language_guards_custom_language_picker() {
        let d = tempfile::tempdir().unwrap();
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
        let out = std::fs::read_to_string(d.path().join("zzz_translator.rpy")).unwrap();

        assert!(
            out.contains("_rpgtl_language_label = set_but_lang"),
            "{out}"
        );
        assert!(
            out.contains("if _preferences.language == \"thai\":\n                return \"ไทย\""),
            "Thai picker label missing: {out}"
        );
        assert!(out.contains("return _rpgtl_language_label()"), "{out}");
    }

    /// A project translated before the extractor learned to skip one-character
    /// keys still carries `"d" → "ดี"`. It must not reach the runtime table: the
    /// substring pass turned **Cindy** into "Cinดีy".
    #[test]
    fn setup_language_drops_one_character_ascii_keys() {
        let d = tempfile::tempdir().unwrap();
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &[
                ("d".to_string(), "\u{e14}\u{e35}".to_string()),
                (
                    "Start".to_string(),
                    "\u{e40}\u{e23}\u{e34}\u{e48}\u{e21}".to_string(),
                ),
            ],
            &BTreeMap::new(),
        )
        .unwrap();
        let out = std::fs::read_to_string(d.path().join("zzz_translator.rpy")).unwrap();
        assert!(
            !out.contains("\"d\": \""),
            "one-character key leaked: {out}"
        );
        assert!(
            out.contains("\"Start\": \""),
            "real terms still exported: {out}"
        );
    }

    /// City Lights ships `define gui.text_font = <FontGroup>` — a CJK face for
    /// the Han ranges plus a Latin default — so every style font reaches our
    /// transform as a FontGroup *object*, not a name. The hook must wrap groups
    /// (Thai → bundled face) instead of passing them through, or Thai text
    /// falls to the group's Latin face and renders as tofu squares.
    #[test]
    fn setup_language_hook_wraps_fontgroup_fonts() {
        let d = tempfile::tempdir().unwrap();
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
        let out = std::fs::read_to_string(d.path().join("zzz_translator.rpy")).unwrap();

        assert!(
            out.contains("isinstance(_f, (str, FontGroup))"),
            "hook must accept FontGroup fonts: {out}"
        );
        assert!(
            !out.contains("isinstance(_f, str)"),
            "a string-only guard passes game FontGroups straight through: {out}"
        );
        assert!(
            out.contains("_g.char_map[_k] = _v"),
            "char_map merge missing — a group's remaps drop when wrapped: {out}"
        );
    }

    /// The whole-face `font_replacement_map` swap is destructive: on City Lights
    /// it turned untranslated CJK choices into tofu by swapping the FontGroup's
    /// SourceHanSans member to the Thai face. It must only be emitted where the
    /// non-destructive font transform cannot run (no `config.font_transforms`).
    #[test]
    fn setup_language_maps_whole_faces_only_without_font_transforms() {
        let d = tempfile::tempdir().unwrap();
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
        let out = std::fs::read_to_string(d.path().join("zzz_translator.rpy")).unwrap();

        assert!(
            out.contains("    else:\n        for _f in _tl_fonts:"),
            "replacement map must sit under the no-font_transforms else: {out}"
        );
        assert!(
            out.contains("preferences.font_transform = \"rpgtl_thai\""),
            "transform stays the preferred path: {out}"
        );
    }

    /// A name the game renders through a variable (`menu: "[Mom_name]"`) is reached
    /// by neither the skeleton — which sees the literal `[Mom_name]` — nor a
    /// byte-span splice, since there is no literal to splice. The runtime hook is
    /// the only place left, so the glossary is exported into it.
    #[test]
    fn setup_language_exports_glossary_terms_into_the_hook() {
        let d = tempfile::tempdir().unwrap();
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &[
                // as if it came from the glossary
                (
                    "Linda".to_string(),
                    "\u{e25}\u{e34}\u{e19}\u{e14}\u{e32}".to_string(),
                ),
            ],
            &BTreeMap::new(),
        )
        .unwrap();
        let out = std::fs::read_to_string(d.path().join("zzz_translator.rpy")).unwrap();
        assert!(
            out.contains("\"Linda\": \""),
            "name missing from the hook table: {out}"
        );
    }

    /// The generated `zzz_translator.rpy` runs inside the *game's* Python. Ren'Py 7
    /// ships Python 2, where `str.isascii()` does not exist — using it killed the
    /// whole init block with an AttributeError and took the translation with it.
    #[test]
    fn generated_python_avoids_python3_only_calls() {
        let d = tempfile::tempdir().unwrap();
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &[(
                "Start".to_string(),
                "\u{e40}\u{e23}\u{e34}\u{e48}\u{e21}".to_string(),
            )],
            &BTreeMap::new(),
        )
        .unwrap();
        let out = std::fs::read_to_string(d.path().join("zzz_translator.rpy")).unwrap();
        for py3_only in [
            ".isascii(",
            ".removeprefix(",
            ".removesuffix(",
            ".casefold(",
        ] {
            assert!(
                !out.contains(py3_only),
                "Python 3-only call {py3_only} in generated code"
            );
        }
    }

    /// Ren'Py treats a second `old` for the same string as a fatal error —
    /// `Exception: A translation for "%b %d, %H:%M" already exists at
    /// game/tl/thai/common.rpy:271` — and the game dies at startup. Whatever we
    /// append has to know what the generated skeleton already declares.
    #[test]
    fn strings_block_old_reads_the_declared_key() {
        assert_eq!(
            strings_block_old("    old \"%b %d, %H:%M\"").as_deref(),
            Some("%b %d, %H:%M")
        );
        assert_eq!(strings_block_old("old \"Start\"").as_deref(), Some("Start"));
        // An escaped quote inside the key doesn't end it.
        assert_eq!(
            strings_block_old("    old \"say \\\"hi\\\"\"").as_deref(),
            Some("say \"hi\"")
        );
        // Anything else in a tl file is not a declaration.
        assert!(strings_block_old("    new \"เริ่ม\"").is_none());
        assert!(strings_block_old("translate thai strings:").is_none());
        assert!(strings_block_old("    old \"unterminated").is_none());
    }

    #[test]
    fn text_segments_splits_on_tags_and_newlines() {
        assert_eq!(
            text_segments("{color=#f00}Hello{/color}\\n{b}World{/b}"),
            vec!["", "Hello", "", "", "World", ""]
        );
        // An escaped `{{` is a literal brace, not a tag.
        assert_eq!(text_segments("a {{b}} c"), vec!["a {b}} c"]);
        // No tags at all → the string itself.
        assert_eq!(text_segments("plain line"), vec!["plain line"]);
    }

    #[test]
    fn setup_language_translates_character_names_as_strings() {
        let d = tempfile::tempdir().unwrap();
        // A name rides the strings block like any other string — `substitute(who)`
        // translates the say-name at display time. Never a `translate python` re-define:
        // that writes the store, so the Character lands in saves and pickling one whose
        // `callback=` is an init-python function crashes the save.
        let names = vec![("Rin".to_string(), "\u{e23}\u{e34}\u{e19}".to_string())];
        setup_language(
            d.path(),
            "thai",
            "\u{e44}\u{e17}\u{e22}",
            &names,
            &BTreeMap::new(),
        )
        .unwrap();
        let zzz = std::fs::read_to_string(d.path().join(GENERATED_RPY)).unwrap();
        assert!(
            zzz.contains("    old \"Rin\"\n    new \"\u{e23}\u{e34}\u{e19}\""),
            "{zzz}"
        );
        assert!(!zzz.contains("kind=rin"), "no Character re-define: {zzz}");
    }

    #[test]
    fn harvests_screen_tooltip_actions_and_interpolated_word_lists() {
        // NothingWeirdHappensHere: the tooltip never reached the AI (a screen action
        // argument), and the weekday/time words render through interpolation, which
        // runs after `translate_string` — so they need the store value replaced.
        let src = concat!(
            "define days_of_week = [\"Sunday\", \"Monday\", \"Tuesday\"]\n",
            "define parts_of_day = [\"morning\", \"late night\"]\n",
            "define doors = [\"button/door.png\", \"door h.png\"]\n",
            "screen university():\n",
            "    imagebutton:\n",
            "        idle \"button/p map.png\"\n",
            "        hovered SetVariable(\"tooltip_text\", \"Now is not the time.\")\n",
            "        unhovered SetVariable(\"tooltip_text\", \"\")\n",
        );
        let mut units = Vec::new();
        extract_rpy("navigation.rpy", src, &mut units, &mut HashSet::new());

        let tip = units.iter().find(|u| u.source == "Now is not the time.");
        assert!(tip.is_some(), "screen tooltip harvested: {units:?}");
        // The variable name (no whitespace) and the empty reset string stay out.
        assert!(!units.iter().any(|u| u.source == "tooltip_text"));

        let list: Vec<(&str, &str)> = units
            .iter()
            .filter(|u| u.pointer.starts_with("pylist#"))
            .map(|u| (u.pointer.as_str(), u.source.as_str()))
            .collect();
        assert!(
            list.contains(&("pylist#days_of_week#1", "Monday")),
            "{list:?}"
        );
        assert!(
            list.contains(&("pylist#parts_of_day#1", "late night")),
            "{list:?}"
        );
        // Asset lists are not display text — a path (`/`) or a bare filename.
        assert!(
            !list.iter().any(|(p, _)| p.starts_with("pylist#doors#")),
            "{list:?}"
        );
    }

    #[test]
    fn setup_language_restores_lists_mutated_by_older_exports() {
        let d = tempfile::tempdir().unwrap();
        let mut lists = BTreeMap::new();
        lists.insert(
            "days_of_week".to_string(),
            vec![("Monday".to_string(), "จันทร์".to_string())],
        );
        setup_language(d.path(), "thai", "ไทย", &[], &lists).unwrap();
        let zzz = std::fs::read_to_string(d.path().join(GENERATED_RPY)).unwrap();
        assert!(
            zzz.contains("\"days_of_week\": {\"จันทร์\": \"Monday\", },"),
            "{zzz}"
        );
        assert!(
            zzz.contains("config.after_load_callbacks.append(_tl_restore_runtime_lists)"),
            "{zzz}"
        );
        assert!(
            !zzz.contains("_l[_i] = _t"),
            "list state must not be translated: {zzz}"
        );
    }

    #[test]
    fn setup_language_installs_a_glyph_level_font_fallback() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("gui")).unwrap();
        std::fs::write(d.path().join("gui/game.ttf"), b"fake").unwrap();
        setup_language(d.path(), "thai", "ไทย", &[], &BTreeMap::new()).unwrap();
        assert_eq!(
            std::fs::read(d.path().join("fonts/tl_font.ttf")).unwrap(),
            TL_FONT,
            "Ren'Py must receive the bundled Thai font"
        );
        let zzz = std::fs::read_to_string(d.path().join(GENERATED_RPY)).unwrap();
        // Thai code points come from the bundled face, every other glyph from the
        // game's own font — a whole-face swap turns symbols like ⚫ into tofu.
        assert!(
            zzz.contains("FontGroup().add(_tl_font, 0x0e00, 0x0e7f).add(_f, None, None)"),
            "{zzz}"
        );
        assert!(
            zzz.contains("preferences.font_transform = \"rpgtl_thai\""),
            "{zzz}"
        );
        // The whole-face map is only emitted for pre-8.1 Ren'Py (no
        // font_transforms); on 8.1+ it would swap CJK/symbol faces for the
        // Thai face and turn untranslated leftovers into tofu. Detected heart
        // icons use a separate, un-mapped DejaVu alias either way.
        assert!(
            zzz.contains("config.font_replacement_map[_f, _b, _i]"),
            "{zzz}"
        );
        assert!(
            zzz.contains("else:\n        for _f in _tl_fonts:"),
            "the destructive whole-face map must stay behind the no-font_transforms else: {zzz}"
        );
        // Named UI text styles commonly inherit from `text`, rather than `default`.
        // Both roots must allow Thai to break between characters in narrow widgets.
        assert!(
            zzz.contains("style.default.language = \"anywhere\""),
            "{zzz}"
        );
        assert!(zzz.contains("style.text.language = \"anywhere\""), "{zzz}");
    }

    #[test]
    fn setup_language_emits_a_validated_thai_font_scale() {
        let d = tempfile::tempdir().unwrap();
        setup_language_with_font_scale(d.path(), "thai", "ไทย", &[], &BTreeMap::new(), 105)
            .unwrap();
        let zzz = std::fs::read_to_string(d.path().join(GENERATED_RPY)).unwrap();
        assert!(
            zzz.contains("config.ftfont_scale[_tl_font] = 1.05"),
            "{zzz}"
        );
        assert!(validate_thai_font_scale(69).is_err());
        assert!(validate_thai_font_scale(121).is_err());
    }

    #[test]
    fn setup_language_preserves_a_heart_icon_font() {
        let root = tempfile::tempdir().unwrap();
        let game = root.path().join("game");
        let common = root.path().join("renpy/common");
        std::fs::create_dir_all(&common).unwrap();
        std::fs::write(common.join("DejaVuSans.ttf"), b"icon-font").unwrap();

        setup_language(&game, "thai", "ไทย", &[], &BTreeMap::new()).unwrap();

        assert_eq!(
            std::fs::read(game.join("fonts/tl_icons.ttf")).unwrap(),
            b"icon-font"
        );
        let zzz = std::fs::read_to_string(game.join(GENERATED_RPY)).unwrap();
        assert!(
            zzz.contains("config.font_name_map[\"rpgtl_icons\"]"),
            "{zzz}"
        );
        assert!(
            zzz.contains("store.heart_icon = \"{font=rpgtl_icons}♡{/font}\""),
            "{zzz}"
        );
        assert!(
            zzz.contains("_tl_icon_font = \"fonts/tl_icons.ttf\""),
            "{zzz}"
        );
        assert!(
            zzz.contains("add(_tl_icon_font, 0x25a0, 0x27bf)"),
            "dingbats such as the close glyph ✕ must use the icon font: {zzz}"
        );
    }

    #[test]
    fn setup_language_writes_extra_strings_block() {
        let d = tempfile::tempdir().unwrap();
        let strings = vec![
            ("Go to University".to_string(), "ไปมหาวิทยาลัย".to_string()),
            // Source with an escaped quote: `old` must carry the runtime string,
            // re-escaped for the file. Translation with a literal `%` → doubled.
            ("Say \\\"hi\\\"".to_string(), "ลด 50% เลย".to_string()),
            // A source that carries a bare `%` is a raw format string the game feeds to
            // strftime — the translation must keep its `%` single.
            ("%m/%d/%Y".to_string(), "%d/%m/%Y".to_string()),
        ];
        setup_language(d.path(), "thai", "ไทย", &strings, &BTreeMap::new()).unwrap();
        let zzz = std::fs::read_to_string(d.path().join(GENERATED_RPY)).unwrap();
        assert!(
            zzz.contains("translate thai strings:"),
            "strings block present: {zzz}"
        );
        assert!(zzz.contains("    old \"Go to University\"\n    new \"ไปมหาวิทยาลัย\""));
        assert!(
            zzz.contains("old \"Say \\\"hi\\\"\""),
            "escapes normalized: {zzz}"
        );
        // Same table as a post-interpolation hook, so a line whose text is picked at
        // runtime (`m "[renpy.random.choice(hesitation)]"`) still translates.
        assert!(
            zzz.contains("config.replace_text = _tl_replace_text"),
            "{zzz}"
        );
        // The hook also replaces a known source string *inside* a longer text, so a
        // screen's `text "目的: [objective]"` — translated literal, python value —
        // still ends up fully translated.
        assert!(
            zzz.contains("_tl_frags = sorted("),
            "substring fallback: {zzz}"
        );
        assert!(
            zzz.contains("_p = _p.replace(_k, _v)"),
            "substring fallback: {zzz}"
        );
        // …and only keeps the result when it resolved every source-language run.
        assert!(
            zzz.contains("return _p if not _tl_has_src(_p) else _t"),
            "all-or-nothing: {zzz}"
        );
        // …and knows a `.format()` template, whose text is filled in before any
        // translation runs (`"{}を手に入れた！".format(item)`).
        assert!(zzz.contains("_tl_fmts = ["), "format templates: {zzz}");
        assert!(
            zzz.contains("_out = _v.replace(\"{}\", _tl_template_value(_mid))"),
            "format templates: {zzz}"
        );
        assert!(
            zzz.contains("\"Go to University\": \"ไปมหาวิทยาลัย\","),
            "hook table carries the unescaped translation: {zzz}"
        );
        assert!(zzz.contains("50%%"), "literal percent doubled in `new`");
        assert!(
            zzz.contains("    old \"%m/%d/%Y\"\n    new \"%d/%m/%Y\""),
            "strftime format kept single-`%`: {zzz}"
        );
    }

    #[test]
    fn skips_date_time_format_templates_but_keeps_percent_prose() {
        assert!(is_format_template("{#file_time}%A, %B %d %Y, %H:%M"));
        assert!(is_format_template("%m/%d/%Y"));
        assert!(is_format_template("Date: %m/%d/%Y"));
        assert!(!is_format_template("50% off"));
        assert!(!is_format_template("empty slot"));
        assert!(!is_format_template("Level %d"));
    }

    #[test]
    fn skips_bare_format_fields_but_keeps_labelled_percents() {
        // Fields with no prose around them are machinery, never translatable.
        assert!(is_format_template("%02d"));
        assert!(is_format_template("%d"));
        assert!(is_format_template("%s"));
        assert!(is_format_template("%.2f"));
        assert!(is_format_template("%02d/%02d"));
        assert!(is_format_template("%(count)d"));
        // A visible percent sign or a label plus a field stays translatable.
        assert!(!is_format_template("{}%"));
        assert!(!is_format_template("100%"));
        assert!(!is_format_template("Save slot %s: [text]"));
        assert!(!is_format_template("SCENE {:02d}"));
        assert!(!is_format_template("{} OF {} SCENES UNLOCKED"));
    }

    #[test]
    fn composed_quest_rescan_preserves_existing_translations() {
        use crate::project::db;
        let source = include_str!("../../tests/fixtures/renpy-composed/game/script.rpy");
        let mut units = Vec::new();
        extract_rpy("script.rpy", source, &mut units, &mut HashSet::new());
        let template = units
            .iter()
            .find(|u| u.pointer.starts_with("join#"))
            .unwrap();
        assert_eq!(template.source, "Visit {} in the morning.");
        assert!(template
            .context
            .as_deref()
            .unwrap()
            .contains("comma-separated"));
        for name in ["Miho", "Noah", "Yuno"] {
            assert!(units
                .iter()
                .any(|u| u.source == name && u.pointer.starts_with("str#")));
        }
        assert!(!units.iter().any(|u| u.source == "InternalFlag"));
        assert!(parse_pointer(&template.pointer).is_none());

        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        db::init_schema(&conn).unwrap();
        let mut old: Vec<_> = units
            .iter()
            .filter(|u| !u.pointer.starts_with("join#"))
            .cloned()
            .collect();
        let suffix = old
            .iter_mut()
            .find(|u| u.source == " in the morning.")
            .unwrap();
        suffix.translation = Some(" ในตอนเช้า".to_string());
        suffix.status = crate::model::Status::Translated;
        db::insert_units(&mut conn, &old).unwrap();
        assert_eq!(db::merge_units(&mut conn, &units).unwrap().0, 1);
        assert_eq!(db::merge_units(&mut conn, &units).unwrap().0, 0);
        let saved = db::all_units(&conn).unwrap();
        assert_eq!(
            saved
                .iter()
                .find(|u| u.source == " in the morning.")
                .unwrap()
                .translation
                .as_deref(),
            Some(" ในตอนเช้า")
        );
    }

    #[test]
    fn joined_templates_reject_other_expressions() {
        for raw in [
            "# \"Visit \" + \", \".join(names) + \" tomorrow.\"",
            "renpy.log(\"Visit \" + \", \".join(names) + \" tomorrow.\")",
            "\"Visit \" + \", \".join(get_names()) + \" tomorrow.\"",
            "\"Visit \" + \", \".join(names) or \" tomorrow.\"",
            "\"images/\" + \", \".join(names) + \".png\"",
        ] {
            assert!(joined_display_template(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn composed_quest_runtime_translates_name_combinations() {
        let d = tempfile::tempdir().unwrap();
        let strings = vec![
            (
                "Visit {} in the morning.".to_string(),
                "ไปพบ{}ในตอนเช้า".to_string(),
            ),
            ("Noah".to_string(), "โนอาห์".to_string()),
            ("Yuno".to_string(), "ยูโนะ".to_string()),
            (
                r"\n\nOnly one character story can be progressed at a time.".to_string(),
                r"\n\nสามารถดำเนินเนื้อเรื่องตัวละครได้ทีละคนเท่านั้น".to_string(),
            ),
            ("{}を手に入れた！".to_string(), "ได้รับ{}!".to_string()),
            ("Hi {}.".to_string(), "สวัสดี{}".to_string()),
        ];
        // Miho was consumed as dialogue by the skeleton, so export carries it
        // only in the runtime table. A second `old` declaration is unnecessary.
        let runtime_strings = vec![("Miho".to_string(), "มิโฮะ".to_string())];
        setup_language_with_runtime_strings(d.path(), "thai", "ไทย", &strings, &runtime_strings, &BTreeMap::new(), DEFAULT_THAI_FONT_SCALE).unwrap();
        let zzz = std::fs::read_to_string(d.path().join(GENERATED_RPY)).unwrap();
        assert!(!zzz.contains("    old \"Miho\""));
        setup_language_with_runtime_strings(d.path(), "thai", "ไทย", &strings, &runtime_strings, &BTreeMap::new(), DEFAULT_THAI_FONT_SCALE).unwrap();
        assert_eq!(zzz, std::fs::read_to_string(d.path().join(GENERATED_RPY)).unwrap());
        // Execute the generated code when a Python interpreter is available.
        // The game runtime is Python 2/3; the hook uses syntax supported by both.
        let python = ["python", "python3"].into_iter().find(|p| {
            Command::new(p)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        });
        let Some(python) = python else {
            eprintln!("Python unavailable: generated-hook execution skipped");
            assert!(zzz.contains("_tl_template_value(_mid)"));
            return;
        };
        let runner = d.path().join("check.py");
        std::fs::write(&runner, r#"
import itertools, pathlib, textwrap, types, re, sys
s = pathlib.Path(sys.argv[1]).read_text(encoding='utf-8')
block = s.rsplit('init 1001 python:\n', 1)[1].split('\ninit python:', 1)[0]
config = types.SimpleNamespace(language='thai', replace_text=None)
renpy = types.SimpleNamespace(translation=types.SimpleNamespace(translate_string=lambda s: {'SkeletonName': 'ชื่อจากตารางเกม'}.get(s, s)))
exec(compile(textwrap.dedent(block), 'generated-hook', 'exec'), {'config': config, 'renpy': renpy})
hook = config.replace_text
names = [('Miho', 'มิโฮะ'), ('Noah', 'โนอาห์'), ('Yuno', 'ยูโนะ')]
for count in range(1, 4):
    for group in itertools.combinations(names, count):
        source = 'Visit ' + ', '.join(n[0] for n in group) + ' in the morning.'
        expected = 'ไปพบ' + ', '.join(n[1] for n in group) + 'ในตอนเช้า'
        assert hook(source) == expected
        # Ren'Py calls replace_text separately on TEXT tokens after tokenization.
        text = '{color=#FFD700}' + source + '{/color}\n\nOnly one character story can be progressed at a time.'
        tokens = re.split(r'(\{[^}]*\}|\n)', text)
        rendered = ''.join(t if t.startswith('{') or t == '\n' else hook(t) for t in tokens)
        assert rendered == '{color=#FFD700}' + expected + '{/color}\n\nสามารถดำเนินเนื้อเรื่องตัวละครได้ทีละคนเท่านั้น'
        config.language = None
        assert hook(source) == source
        config.language = 'thai'
assert hook('Visit Cindy, Miho in the morning.') == 'ไปพบCindy, มิโฮะในตอนเช้า'
assert hook('Do not Visit Miho in the morning.') == 'Do not Visit Miho in the morning.'
assert hook('Cindy') == 'Cindy'
assert hook('Mihoを手に入れた！') == 'ได้รับมิโฮะ!'
assert hook('Hi Noah.') == 'สวัสดีโนอาห์'
assert hook('Visit SkeletonName, Noah in the morning.') == 'ไปพบชื่อจากตารางเกม, โนอาห์ในตอนเช้า'
"#).unwrap();
        let result = Command::new(python)
            .arg(&runner)
            .arg(d.path().join(GENERATED_RPY))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn harvests_python_quest_strings_and_dedupes() {
        // The Nothing-Weird-Happens-Here case: quest names/objectives are bare
        // python strings, shown later via `text _qn` — extract them once each as
        // display-matched Terms; keys/paths/colors stay out.
        let src = r##"
label quests:
    $ go_to_university = Quest("Go to University", "Start your new life as a student.")
    $ go_to_university.add_objective("Wait for Monday to start studying", completed=False)
    $ uni = find_quest("Go to University")
    $ renpy.notify("Saved")
    $ renpy.notify("✓ Objective complete: Find your classroom")
    $ event_done["aunt_housework_done"] = True
    $ color = "#ffe066"
    $ portrait = "images/quests/uni.png"
    $ q.add_objective("Visit Melissa: living room late night (Fri/Sat), room night (Tue/Thu)")
"##;
        let units = extract(src);
        let terms: Vec<&TransUnit> = units.iter().filter(|u| u.kind == UnitKind::Term).collect();
        let texts: Vec<&str> = terms.iter().map(|u| u.source.as_str()).collect();

        assert!(texts.contains(&"Go to University"));
        assert!(texts.contains(&"Start your new life as a student."));
        assert!(texts.contains(&"Wait for Monday to start studying"));
        // A sentence with a slash ("(Fri/Sat)") is prose, not an asset path — extract it.
        assert!(
            texts.iter().any(|t| t.contains("(Fri/Sat)")),
            "slash-bearing sentence must be extracted: {texts:?}"
        );
        assert!(
            texts.contains(&"Saved"),
            "notify single-word is display text"
        );
        assert!(texts.contains(&"✓ Objective complete: Find your classroom"));
        // Deduped: the find_quest() repeat adds no second unit.
        assert_eq!(
            texts.iter().filter(|t| **t == "Go to University").count(),
            1
        );
        // Keys / colors / paths stay out.
        assert!(!texts.iter().any(|t| t.contains("aunt_housework")));
        assert!(!texts.contains(&"#ffe066"));
        assert!(!texts.iter().any(|t| t.contains("images/")));
        // All python strings are display-matched (`str#`), never spliced.
        assert!(terms.iter().all(|u| u.pointer.starts_with("str#")));
    }

    #[test]
    fn harvests_bare_screen_literals() {
        let src = r##"
screen quest_log():
    modal True
    add "bg phone 2.png"
    key "dismiss" action Hide("quest_log")
    text "Quest Log":
        size 30
        color "#7daad4"
    text "›":
        size 30
    textbutton "Close" action Hide("quest_log")
    label "Objectives"
    text _qn
    text scene["name"]:
        size 26
    text prompt style "input_prompt"
    $ _bg = "#2c3e6618"
"##;
        let units = extract(src);
        let texts: Vec<&str> = units.iter().map(|u| u.source.as_str()).collect();

        assert!(texts.contains(&"Quest Log"));
        assert!(texts.contains(&"Close"));
        assert!(texts.contains(&"Objectives"));
        // Punctuation-only literal, asset path, key name, colors: all out.
        assert!(!texts.contains(&"›"));
        assert!(!texts.contains(&"bg phone 2.png"));
        assert!(!texts.contains(&"dismiss"));
        assert!(!texts.contains(&"quest_log"));
        assert!(!texts.iter().any(|t| t.starts_with('#')));
        // The string must directly follow the keyword: a dict key
        // (`text scene["name"]`) or a style name (`… style "input_prompt"`) is
        // code — splicing it breaks lookups / renames the style.
        assert!(!texts.contains(&"name"));
        assert!(!texts.contains(&"input_prompt"));
        // Screen literals keep spliceable byte spans; content matches the span.
        for u in units.iter().filter(|u| u.kind == UnitKind::Term) {
            let (s, l) = parse_pointer(&u.pointer).unwrap();
            assert_eq!(&src[s..s + l], u.source);
        }
    }

    #[test]
    fn harvests_only_literal_arguments_rendered_by_a_screen() {
        let src = r#"
screen stats():
    use stat_bar("FUERZA", fuerza, 15)
    use stat_bar(nombre="AGILIDAD", valor=agilidad, maximo=15)
    use stat_bar("images/skills.png", fuerza, 15)
    use icon("inventory", "bag.png")

screen stat_bar(nombre, valor, maximo):
    text "[nombre]"
    bar value valor range maximo

screen icon(identifier, path):
    add path
"#;
        let units = extract(src);
        let fuerza = units
            .iter()
            .find(|u| u.source == "FUERZA")
            .expect("positional displayed argument");
        assert_eq!(fuerza.kind, UnitKind::Term);
        assert!(fuerza.pointer.starts_with("screenarg#"));
        assert_eq!(fuerza.context.as_deref(), Some("screen stat_bar"));
        assert!(units.iter().any(|u| u.source == "AGILIDAD"));
        assert!(!units.iter().any(|u| u.source == "images/skills.png"));
        assert!(!units.iter().any(|u| u.source == "inventory"));
        assert!(!units.iter().any(|u| u.source == "bag.png"));
    }
}
