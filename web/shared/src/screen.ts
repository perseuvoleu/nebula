/** Terminal controls, frames and status lines shared by fleet previews and chat transcripts. */
export const ANSI = /\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]/g;
export const FRAME = /^[\s│┃|╭╮╰╯─━═┌┐└┘├┤-]*$/;
export const TOOL_CALL = /^[A-Z][A-Za-z]*\(.*\)?$/;
export const CHROME = /^(tip:|⎿|⏵|\$|\[nebula\]|model:|directory:|warnings?:|weekly\b|>_)|for shortcuts|esc to interrupt|shift\+tab|accept edits|bypass permissions|auto-compact|context left|welcome to claude/i;
export const CHROME_CASED = /^(?:-- )?(?:INSERT|NORMAL)(?: --)?$|^Context \S/;
