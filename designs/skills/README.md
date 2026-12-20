# Skills

Reusable instruction sets discovered from the filesystem. A skill is a directory containing `SKILL.md` with YAML frontmatter and a body. The turn loop puts only each model-visible skill's name and description into the system instruction; the body is loaded on demand through the builtin `skill` tool.

Code: `crates/core/src/skills.rs`, `crates/core/src/tools/skill.rs`, `crates/server/src/agent/skills.rs`, `crates/desktop/src/lib/skills.ts`.

## 1. Discovery roots

`skills::roots(cwd)` returns roots nearest first:

1. `<cwd>/.srud/skills`
2. `<cwd>/.agents/skills`
3. `$SRUD_HOME/skills` when `SRUD_HOME` is an absolute non-empty path, otherwise `~/.srudagent/skills`
4. `~/.agents/skills`

Rules:

- An empty `cwd` contributes no project roots, so a client asking before a workspace exists sees only the user-wide library.
- A missing or unreadable root is simply empty.
- `discover` walks each root's immediate subdirectories; a subdirectory counts only if it is a directory containing `SKILL.md`.
- The first root to claim a name wins. A later skill with the same name is recorded as a conflict (`{ name, winner, loser }`) and skipped. Results are sorted by name.
- An invalid or unreadable skill is skipped; it never hides other skills.
- Discovery runs fresh on every use; there is no cache and no persistence.

## 2. `SKILL.md` format

```markdown
---
name: pdf
description: Read and fill PDF forms.
license: MIT
compatibility: Linux
allowed-tools: [Bash, Read]
metadata:
  version: "1.2"
---

Instructions for the model...
```

Frontmatter:

- The opening `---` must be the first line; a missing closing `---` makes the file invalid. CRLF is accepted.
- `name` (required): matches `^[a-z0-9]+(?:-[a-z0-9]+)*$`, at most `MAX_NAME_CHARS = 64`.
- `description` (required): folded onto one line (whitespace collapsed); must be non-empty and at most `MAX_DESCRIPTION_CHARS = 1024`.
- `disable-model-invocation` (optional bool): `true` hides the skill from the model catalog and refuses loading by the `skill` tool. Default `false`.
- `user-invocable` (optional bool): records whether a user-facing command may invoke it. Default `true`. Not enforced by the agent.
- `license`, `compatibility` (optional strings): trimmed; blank values are dropped.
- `allowed-tools` (optional string or list): trimmed entries; recorded, not enforced.
- `metadata` (optional map): arbitrary JSON values.
- Unknown keys are ignored.

The body is everything after the closing fence, with leading newlines trimmed (`skills::body`).

## 3. Catalog in the instruction

Before a turn, the runtime discovers skills for the session's `cwd` and renders the catalog through `skills::render_catalog`:

```
Available skills. Load one with the `skill` tool before following it.
Relative paths mentioned in a skill resolve against the directory that contains its `SKILL.md`.
- pdf: Read and fill PDF forms.
- xlsx: Edit spreadsheets.
```

Only model-invocable skills appear. The body and absolute path stay out; the catalog costs one line per skill. When no model-visible skills exist, the `Skills` section is dropped.

The catalog is part of the instruction blocks compared each turn: when a skill is added or removed between turns, the runtime inserts an `<env-context-update>` block naming `<skill-added>` / `<skill-removed>` instead of rewriting the settled instruction.

## 4. The `skill` tool

`SkillTool` (`crates/core/src/tools/skill.rs`):

- parameters: `{ "name": string }` only (`additionalProperties: false`); validated as a skill name before execution;
- on call, re-discovers skills for the context's `cwd` and finds the exact name;
- failures (as tool outcomes, not crashes):
  - unknown name → `No skill named \`<name>\`.` with a hint to use the catalog;
  - hidden skill (`disable-model-invocation: true`) → `Skill \`<name>\` is not model-invocable.`;
  - unreadable file → `Cannot read <path>: <error>`;
- success returns the body framed as:

```
<skill name="pdf" location="/abs/path/SKILL.md">
<body>
</skill>
```

- the body is truncated at `MAX_BODY_BYTES = 8000` bytes on a character boundary, with a trailing `[skill body truncated at 8000 bytes]` marker;
- attribute values are escaped (`&`, `"`, `<`, `>`).

The returned path lets the model resolve relative references in the body against the skill's own directory, which is the rule the catalog states once.

## 5. Client methods

| Method | Params | Result |
| --- | --- | --- |
| `_srud/unstable/skills/list` | `{ cwd? }` | `{ skills: SkillInfo[], conflicts: SkillConflictInfo[] }` |
| `_srud/unstable/skills/read` | `{ cwd?, name }` | `{ skill: SkillDetail }` |

- A non-absolute or missing `cwd` is treated as empty (user-wide library only).
- `SkillInfo`: `{ name, description, path, modelInvocable, userInvocable }`.
- `SkillConflictInfo`: `{ name, winnerPath, loserPath }`.
- `SkillDetail` adds `license?`, `compatibility?`, `allowedTools`, `metadata`, `body`, and `supportingFiles`.
- Unknown name → `INVALID_PARAMS`; unreadable file → `INTERNAL_ERROR`.
- `supportingFiles` lists files bundled in the skill directory, relative and sorted, excluding `SKILL.md`, dot-files, `node_modules`, and symlinks.

These methods are for the UI (the skills modal); the agent does not use them for its own turn logic.

## 6. Constraints

- Skills are not selected over the wire and are not persisted in the session log. The rendered catalog appears only through the settled instruction (`System` record) and subsequent `<env-context-update>` blocks.
- `allowed-tools` and `user-invocable` are recorded for clients and not enforced by the runtime.
- No remote skill registry, installation, or sandboxing of skill files beyond the filesystem roots above.
