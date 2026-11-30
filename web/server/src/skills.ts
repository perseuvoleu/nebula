import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export interface SkillRecord {
  name: string;
  description: string;
  source: string;
  path: string;
}

function parseFrontmatter(text: string): { name?: string; description?: string } {
  const m = text.match(/^---\r?\n([\s\S]*?)\r?\n---/);
  if (!m) return {};
  const out: { name?: string; description?: string } = {};
  for (const line of m[1].split(/\r?\n/)) {
    const kv = line.match(/^(name|description)\s*:\s*(.*)$/);
    if (!kv) continue;
    let val = kv[2].trim();
    if ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'"))) {
      val = val.slice(1, -1);
    }
    if (kv[1] === "name") out.name = val;
    if (kv[1] === "description") out.description = val;
  }
  return out;
}

export function scanLocalSkills(): SkillRecord[] {
  const home = homedir();
  const roots: [string, string][] = [
    ["claude", join(home, ".claude/skills")],
    ["agents", join(home, ".agents/skills")],
    ["perseu-stack", join(home, "Projects/perseu-stack/skills")],
  ];
  const map = new Map<string, SkillRecord>();
  for (const [source, dir] of roots) {
    if (!existsSync(dir)) continue;
    let entries: string[] = [];
    try { entries = readdirSync(dir); } catch { continue; }
    for (const entry of entries) {
      if (entry.startsWith(".")) continue;
      const skillMd = join(dir, entry, "SKILL.md");
      try {
        if (!existsSync(skillMd) || !statSync(skillMd).isFile()) continue;
        const content = readFileSync(skillMd, "utf8").slice(0, 4096);
        const fm = parseFrontmatter(content);
        const name = (fm.name || entry).trim();
        if (!name || map.has(name)) continue;
        map.set(name, {
          name,
          description: (fm.description || "").trim().slice(0, 320),
          source,
          path: skillMd,
        });
      } catch {
        // skip unreadable skill
      }
    }
  }
  return [...map.values()].sort((a, b) => a.name.localeCompare(b.name));
}
