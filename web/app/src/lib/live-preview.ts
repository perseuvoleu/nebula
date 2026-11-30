const RULE = /^─{8,}$/;
const SPINNER = /^[·✢✳✶✻✽] (.+)$/;
const TAIL_LINES = 30;

/** The live tail of an agent's terminal screen, without Claude Code's input box, footer, tips and spinner. */
export function livePreview(screen: string): { activity: string | null; text: string } {
  let lines = screen.split("\n").map((line) => line.trimEnd());
  const rules = lines.flatMap((line, index) => (RULE.test(line) ? [index] : []));
  if (rules.length) lines = lines.slice(0, rules.at(-2) ?? rules[0]);
  let activity: string | null = null;
  lines = lines.filter((line) => {
    const status = SPINNER.exec(line);
    if (status?.[1].includes("…")) activity = status[1];
    return !status && !/^\s*⎿\s+Tip:/.test(line);
  });
  const prompt = lines.findLastIndex((line) => line.startsWith("❯"));
  const answer = lines.slice(prompt + 1).map((line) => line.replace(/^⏺ /, ""));
  const text = answer.join("\n").trim().split("\n").slice(-TAIL_LINES).join("\n");
  return { activity, text };
}
