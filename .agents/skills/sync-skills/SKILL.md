---
name: sync-skills
description: "Push the user's agent skills and global instructions (claude, codex, pi) to a remote nebula host so sessions there see the same skills as the laptop. Trigger: \"sync skills\", \"update skills on the server / on findl\", \"copy my skills remote\", \"nss\", or a remote agent complaining a skill is missing."
user-invocable: true
---

## Primary path: GitHub (`perseu-stack`)

All shared skills live in `perseu-stack/skills/`. To update any machine (laptop or server), pull `perseu-stack` and re-link across all installed CLIs (`.claude`, `.codex`, `.pi`, `.gemini`):

```bash
git -C ~/Projects/perseu-stack pull --ff-only
~/Projects/perseu-stack/bin/link-skills
~/Projects/perseu-stack/bin/install-hooks
~/Projects/perseu-stack/bin/perseu-doctor
```

Use `scripts/sync-skills.sh` below only when mirroring machine-local global files outside `perseu-stack` (`CLAUDE.md`, `AGENTS.md`, custom commands/rules) or pushing to a host that cannot pull from GitHub.

## Legacy / fallback rsync mirror (`scripts/sync-skills.sh`)

Remote nebula projects (`nebula add host:/path`) run the agent CLI on the far host, which reads
skills from *its* home. Nothing keeps that home in step with the laptop — this does. It is a plain
rsync mirror, `scripts/sync-skills.sh`, also on PATH as `nebula-sync-skills` (alias `nss`).

## Run it

```bash
scripts/sync-skills.sh <host>     # any ssh destination / ~/.ssh/config alias, e.g. findl, leaseweb
```

The host's `~/.agents/.perseu-stack-sha` holds the newest perseu-stack commit that host may hold. A sync
records its own commit there after its checks and before the first mirror, so an interrupted sync can be
retried from the same source and refuses an older one. It refuses, with nothing written, when:

- `~/Projects/perseu-stack` here has uncommitted or untracked files, or is not a git checkout →
  commit them, or sync from the machine that has the checkout. With no such directory here, it refuses
  only a host that has a recorded commit.
- the host's recorded commit is not an ancestor of `HEAD` here, or is unknown here → fetch and merge
  that commit first.
- the host's `~/Projects/perseu-stack` is itself a git checkout whose `HEAD` is not an ancestor, whose
  tracked files have changes, or that git there cannot read → bring that checkout to a clean commit
  this source contains. A sync updates its files, not its `HEAD`, so it needs this again after each one.
- the host has no recorded commit → compare the host's copy with this one, and when it holds nothing
  this one lacks, run `scripts/sync-skills.sh --first-sync <host>` once. The option skips no other check.
- another sync recorded its commit between this one's check and its first write → run it again.

There is no lock: two syncs running at once on one host are not protected from each other.

`scripts/sync-skills.sh --check <host>` changes nothing: it prints `differ: N`, the mirrored
files whose content (cksum) or link target differs, or that exist on one side only — what
`nebula remote <host> status` reports as `skills: …`.

After the mirrors, a sync runs the remote's `~/Projects/perseu-stack/bin/install-hooks`, which
writes only the `_perseuManaged` hook entries in `settings.json` and `hooks.json`, prints
`hooks on <host>: …` and fails the sync when it fails; `--check` adds `hooks: current`, `stale`,
or `unknown` (no install-hooks there, or it could not decide: run it there for the reason).

A sync ends with two lines: `skills on <host>: N claude, M codex, K broken links`, then `hooks on <host>: …`.
Compare N/M with the laptop (`ls ~/.claude/skills | wc -l`, `ls ~/.codex/skills | wc -l`); `broken
links` should match the laptop's own dangling symlinks (check with
`find ~/.claude/skills ~/.codex/skills -maxdepth 1 -type l ! -exec test -e {} \; -print`), and
a higher number means the source dir for that symlink wasn't mirrored — add it to the script.

## What it mirrors

| Local | Remote | Why |
|---|---|---|
| `~/Projects/perseu-stack` | `~/Projects/perseu-stack` | the perseu-stack repo (skills, core rules, config); entries in `~/.agents/skills` are relative symlinks into its `skills/`, so it syncs first |
| `~/.agents/skills` | `~/.agents/skills` | the shared skill source; claude/codex entries symlink into it |
| `~/.agents/pstack-models.md`, only when it is a symlink | same | models per role, a relative link into `perseu-stack/config`; a regular file is this machine's override: it is not copied, the host's file stays, and `--check` ignores it |
| `~/.claude/{skills,commands,agents,rules,shared,CLAUDE.md}` | same | Claude Code's global config; `CLAUDE.md` `@include`s `shared/` and `commands/shared/` |
| `~/.codex/{skills,agents,AGENTS.md}` | same | Codex's global skills, subagent definitions, instructions |
| `~/.pi/agent/skills` | same | Pi skills |
| `~/.gemini/config/skills`, `~/.gemini/GEMINI.md` | same | Antigravity CLI (`agy`) global skills and instructions; `~/.gemini/settings.json` and `~/.gemini/config/hooks.json` stay machine-local |

Directories sync with `--delete` (a skill removed locally disappears remotely) and skip
`node_modules`, `.git`, `.DS_Store`. Symlinks are copied as symlinks; ones that point at
`/Users/<me>/.agents/…` are rewritten to the remote `$HOME` afterwards, so the mirror works on Linux.

## What it must never touch

`auth.json`, `.credentials.json`, `settings.json`, `config.toml`, session/history databases — these
hold credentials or machine-local paths. The one exception is install-hooks, which edits only the
`_perseuManaged` entries in `settings.json` and `hooks.json`. The script only names the entries in the table above; do
not widen it to whole `~/.claude` or `~/.codex` directories.

## Adding an entry

Add one `sync <local> <remote>` line to the script — it handles a file or a directory and creates the
remote parent. If the new entry is a symlink target used by another entry, place it *before* the
symlink's directory so the link resolves on the first run.

## Failure shapes

- `rsync: command not found` on the remote → `ssh <host> 'sudo -n apt-get install -y rsync'`
  (Debian/Ubuntu); the script needs rsync on both ends.
- `Permission denied (publickey)` → the host isn't set up for key auth from this machine; the
  script never prompts (BatchMode), fix `~/.ssh/config` first.
- A skill present locally but not remote after a run → it lives somewhere outside the table
  (check `readlink` on the local entry) and needs its own `sync` line.
