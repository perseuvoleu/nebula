# Vault env for sessions (secrets provider)

Off by default. When on, the daemon fetches a nebula project's env from a configured provider (`sops` or `infisical`) at each session spawn (agents and terminal tabs), passes it to the child, keeps the vault's bootstrap credentials (`INFISICAL_*`, `SOPS_*`) out of the child, and masks every injected value in the PTY output before the scrollback ring stores it. The `.env` copy into new worktrees (`envfiles`) is unchanged and stays the fallback.

## Configure

In the daemon's `config.json` (`<data dir>/config.json`, read at every spawn):

### SOPS + `age` (`provider: "sops"`)

```json
{
  "secrets": {
    "enabled": true,
    "provider": "sops",
    "key_file": "/home/andrei/.config/sops/age/keys.txt",
    "sops_bin": "/home/andrei/.local/bin/sops",
    "projects": {
      "<nebula project name>": { "file": "/home/andrei/Projects/perseu-secrets/<project>/leaseweb.yaml" }
    }
  }
}
```

- `key_file` is optional (falls back to `SOPS_AGE_KEY_FILE` / sops default) and must be mode `0600` when set.
- `sops_bin` is optional (defaults to `sops` on `PATH`).
- Decrypts locally with `sops -d --output-type json <file>`; string, number and boolean values become env vars, and `INFISICAL_*` / `SOPS_*` keys are dropped.

### Self-hosted Infisical (`provider: "infisical"`)

```json
{
  "secrets": {
    "enabled": true,
    "provider": "infisical",
    "site_url": "https://infisical.example",
    "identity_file": "/Users/me/.config/nebula/infisical-identity",
    "projects": {
      "<nebula project name>": { "project_id": "<infisical project id>", "environment": "dev", "path": "/" }
    }
  }
}
```

- `projects` is keyed by the nebula project's name. A project without an entry gets no vault env and no redaction; its child still loses the `INFISICAL_*` variables (see Scrub).
- `path` defaults to `/`.
- Machine identity (Universal Auth): `INFISICAL_UNIVERSAL_AUTH_CLIENT_ID` and `INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET` in the daemon's environment, else `identity_file`, a file of `KEY=VALUE` lines with those two names. The daemon refuses an identity file that group or other can read (`chmod 600`).

## Behaviour

- Fetch: `POST /api/v1/auth/universal-auth/login`, then `GET /api/v4/secrets?projectId&environment&secretPath`; secrets of the path override its imports. Requests go through `curl` with options on stdin, so no credential appears in the process list. The access token is cached until 60 s before `expiresIn` and dropped when a fetch fails.
- Budget: login plus fetch get 5 s in total. On any failure the daemon logs a warning naming the project and the error, never a value, and spawns without vault env. The spawn blocks for that time.
- Env order: vault env first, then nebula's `NEBULA_*` hook env, so a vault key never shadows those.
- Scrub: every `INFISICAL_*` variable of the daemon's environment is removed from every spawned child, mapped or not, whether `enabled` is true or false and whether `config.json` parses. This scrub is the one difference `enabled: false` makes to the child env. Vault keys named `INFISICAL_*`, from the path or its imports, are dropped from the fetched env.
- Redaction: values of 8 bytes or more, their unpadded standard base64 form, and for a value with `\n` its PTY form with `\r\n` (ONLCR), become `[REDACTED:<KEY>]` in the PTY reader thread, before the ring, `agent read`, attached clients and the web view. A chunk boundary inside a value is handled by holding back only a tail that is still the start of a value; it is released on the next read or at EOF. Where two values match at the same place the longer wins; where they overlap at different places the leftmost wins and the rest of the other is not masked.

## Limits

- Claude, Codex and other agent CLIs write their own JSONL transcripts outside the PTY stream; nebula cannot redact those. A value the agent reads (`echo $VAR`) is in its transcript.
- Values shorter than 8 bytes, URL-encoded or otherwise transformed values, and base64 at a non-zero offset inside a longer base64 string are not masked.
