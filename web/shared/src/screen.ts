/** Terminal controls, frames and status lines shared by fleet previews and chat transcripts. */
export const ANSI = /\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]/g;
export const FRAME = /^[\s│┃|╭╮╰╯─━═┌┐└┘├┤┬┴┼-]*$/;
export const TOOL_CALL = /^[A-Z][A-Za-z]*\(.*\)?$/;
export const CHROME = /^(tip:|⎿|⏵|\$|\[nebula\]|model:|directory:|warnings?:|weekly\b|>_)|for shortcuts|esc to interrupt|shift\+tab|accept edits|bypass permissions|auto-compact|context left|welcome to claude|[▛▜▐▌▝▘]|claude code v\d|\/effort\b|· done \d{1,2}:\d{2}|ask codex to do anything|^gpt-\d[\w.-]*\s+(?:low|medium|high)\b/i;
/** Vim mode, the context meter, and the spinner or turn-duration line (`Churning…`, `Baked for 9m 23s`). */
export const CHROME_CASED = /^(?:-- )?(?:INSERT|NORMAL)(?: --)?$|^Context \S|^\p{Lu}\p{Ll}+(?:ing|ed)…|^\p{Lu}\p{Ll}+ed for \d+[smh]\b/u;
const RULE = /^\s*[─━═]{3,}\s*$/;
const COMPOSER = /^\s*[❯›](?:\s|$)/u;

/**
 * The screen's lines above the bottom composer box: the last rule directly above a `❯`/`›` prompt and everything
 * below it. A sent prompt always sits above that rule; what sits inside it is a draft or a ghost suggestion.
 */
export function aboveComposer(lines: string[]): string[] {
  for (let i = lines.length - 2; i >= 0; i--) if (RULE.test(lines[i]!) && COMPOSER.test(lines[i + 1]!)) return lines.slice(0, i);
  return lines;
}
