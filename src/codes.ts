// Engine-aware inline-code checks. Each engine has its own inline codes that
// must survive translation unchanged; codesMismatch warns when a translation
// drops, duplicates, or alters the codes present in the source.

// RPGMaker: \C[2], \V[7], \FS[24], \N[1], \., \!, \\ … plus VisuMZ/Yanfly
// angle-bracket text codes (<center>, <Show Switch: 24>, <Choice Width: 320>,
// font tags <Cinzel-VariableFont_wght>). A letter must follow `<`/`</`, so prose
// like "I <3 you" or "3 < 5" is not a code. Also MPP_ChoiceEX conditional-choice
// markers en(cond)/if(cond) that trail a choice label (\b so "garden(x)" is prose).
// Mirrors mask_mvmz / vmz_angle_len / mpp_cond_len.
const RPGMAKER_RE = /<\/?[A-Za-z][^>\n]*>|\\[A-Za-z]+(?:\[[^\]]*\])?|\\[^A-Za-z]|%\d+|\b(?:en|if)\([^)\n]*\)/g;
// Ren'Py: [interpolation], {text tags}, {} format slots, and backslash escapes (\", \n). Escaped
// [[ / {{ are literal text, so a bare doubled bracket contributes no code.
const RENPY_RE = /\\.|\[[^[\]]+\]|(?<!\{)\{[^{}]*\}/g;
// TyranoScript / KiriKiri KAG: [tags] (inline and block) and backslash escapes.
const TYRANO_RE = /\\.|\[[^\]]*\]/g;
// SugarCube story and temporary variables, including property and index access.
export const SUGARCUBE_VARIABLE = /(?<![A-Za-z0-9_$])[$_][A-Za-z_$][A-Za-z0-9_$]*(?:\.[A-Za-z_$][A-Za-z0-9_$]*|\[(?:[0-9]+|[$_][A-Za-z_$][A-Za-z0-9_$]*|"[^"\r\n]*"|'[^'\r\n]*')\])*/g;
// Godot: BBCode [tag], String.format braces {0}/{name}, printf %s/%d/%.2f/%1$s,
// and backslash escapes. (No space flag: "50% off" is prose, not `% o`.)
const GODOT_RE = /\\.|\[[^\]]+\]|\{[^{}]+\}|%(?:\d+\$)?[-+0#]*\d*(?:\.\d+)?[sdifgeExXoc]|%%/g;
// Lucky Live content JSON is a web-game text format. It may contain HTML, common
// JavaScript placeholders and printf substitutions; mirrors `mask_gamecreator`.
const WEB_JSON_RE = /<\/?[A-Za-z][^>\n]*>|\{[^{}]+\}|\[[^\]]+\]|%(?:\d+\$)?[-+0#]*\d*(?:\.\d+)?[sdifgeExXoc]|%%/g;
// Forger .acod: HTML-ish angle tags by shape (open vocabulary incl. <LF>) — a
// name then either `=` attributes or a bare/self-closing token, so prose like
// "5 < 10" or "<low then flee>" isn't a code; {variable}, [bracket] (no nesting,
// mirroring the backend), and printf %s/%d. No backslash. Mirrors mask_forger.
const FORGER_RE = /<\s*\/?\s*[A-Za-z][A-Za-z0-9]*(?:[^<>]*=[^<>]*)?\s*\/?>|\{[^{}]+\}|\[[^[\]]+\]|%(?:\d+\$)?[-+0#]*\d*(?:\.\d+)?[sdifgeExXoc]|%%/g;
// AC Origins aclocexport text: shape-based angle tags (incl. <LF>/<CR>) and [cue]
// audio brackets only. Unlike Forger, {…} (a whole-line wrap) and % (prose) are
// NOT codes here. Mirrors mask_ac_loctext.
const AC_LOCTEXT_RE = /<\s*\/?\s*[A-Za-z][A-Za-z0-9]*(?:[^<>]*=[^<>]*)?\s*\/?>|\[[^[\]]+\]/g;
// XUnity.AutoTranslator: Unity rich text (<b>, <color=#f00>, </size>) by the same
// letter-after-< rule as RPGMaker, XUnity's \n / \r / \t line-break escapes, and
// {{A}} substitution parameters. Mirrors mask_xunity.
const XUNITY_RE = /<\/?[A-Za-z][^>\n]*>|\{\{[^{}]*\}\}|\\[nrt]/g;
// Rebirth Pub LocalizeData JSON: Text Animator / TMPro angle tags (<shake>,
// <interval=0.5>, <param=PlayerName>, the game's <?customFunction=0> events),
// {0}/{size} placeholders, [Squelch-…] sound-cue bracket groups (may span lines),
// and a literal \n escape. Mirrors mask_rebirth.
const REBIRTH_RE = /<[/?]?[A-Za-z][^>\n]*>|\{[^{}]+\}|\[[^\]]+\]|\\[nrt]/g;

function codeRe(engineId?: string | null): RegExp {
  if (engineId === "renpy") return RENPY_RE;
  if (engineId === "tyrano" || engineId === "kirikiri") return TYRANO_RE;
  if (engineId === "godot") return GODOT_RE;
  if (engineId === "twine-sugarcube") return SUGARCUBE_VARIABLE;
  if (engineId === "luckylive") return WEB_JSON_RE;
  if (engineId === "forger-acod") return FORGER_RE;
  if (engineId === "ac-loctext") return AC_LOCTEXT_RE;
  if (engineId === "xunity") return XUNITY_RE;
  if (engineId === "rebirth") return REBIRTH_RE;
  return RPGMAKER_RE;
}

/** The sorted signature of inline codes in a string, for equality comparison. */
function codeKey(s: string, re: RegExp): string {
  return (s.match(re) ?? []).slice().sort().join(" ");
}

/** True if the translation's set of inline codes differs from the source's. */
export function codesMismatch(
  source: string,
  translation: string | null,
  engineId?: string | null
): boolean {
  if (!translation) return false;
  const re = codeRe(engineId);
  return codeKey(source, re) !== codeKey(translation, re);
}
