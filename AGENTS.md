Audit all unstructured agent-facing text in this repo (AGENTS.md, skills, cursor rules, architecture/spec markdown docs) and replace as much of it as possible with executable code, types, lints, and tests. Then prove empirically what text actually earns its context window.

1. Inventory: list every doc, rule, and skill file, its byte size, and classify each claim into:
   - Restates code or types (delete)
   - Mechanically enforceable (convert into a linter, compiler check, typed API, or test, then delete the prose)
   - Irreducible judgment call (candidate to keep, only if concise)

2. Prune and enforce: move enforceable rules into CI/lints/tests first, delete the dead prose, and shrink root instructions to only what automated checks cannot catch.

3. Run a blinded ablation eval before keeping any remaining instructions/skills:
   - Pick 1 to 2 representative real tasks from this repo with an objective rubric and stress tests.
   - Pre-register a prune rule before running (for example: drop the larger text set unless its median beats the smaller set by at least 2 points).
   - Run 3 fresh isolated replicates per condition on clean commits that differ ONLY in the text under test:
     - A: full current instructions/skills
     - B: domain-only instructions
     - C: minimal root instructions only (0 skills/extra docs)
   - Audit transcripts for leaks (verify which files were actually opened vs just sitting in the system prompt).
   - Grade blinded diffs + built artifacts only (strip branch names, SHAs, and notes) using a separate judge model + automated probe tests.

4. Report the scorecard, which docs/skills were never opened, where extra text hurt or helped, and delete everything that fails the pre-registered prune rule. Turn any recurring failure modes into tests or lints, not new prose.

## Version Control Instructions (`sd` / SourceDriver)

This repository uses **`sd` (SourceDriver)** and `git` for version control and syncing with Google Drive.

- **Always use `sd`** for status, diffs, commits, branching, merging, history, and remote sync.
- **Do NOT run `git` commands** (`git status`, `git add`, `git commit`, `git push`, `git pull`, etc.) unless the user explicitly asks for `git`.

### Critical Differences from `git`

1. **No staging area (`sd add` does not exist):**
   - `sd commit -m "<msg>"` snapshots the entire working tree directly.
   - Ignore rules live in `.sdignore` (gitignore syntax), not `.gitignore`. Already-tracked files stay tracked until removed on disk or via `sd rm`.
2. **Drafts vs. Published commits (`sd push` does not exist):**
   - `sd commit`, `sd amend`, and `sd uncommit` operate on **local drafts** (`sd drafts`).
   - `sd publish -m "<title>"` squashes all drafts on the current branch into a single `[publish]` commit and syncs to Google Drive.
   - Use `sd publish -a -m "<title>"` to auto-commit uncommitted working-tree changes and publish in one step.
3. **Google Drive Web edits & `.gdoc.json` pointers:**
   - Collaborators may edit files directly in Google Drive Web; `sd fetch` / `sd pull` records those as `[drive-web]` commits.
   - Native Google Docs/Sheets/Slides may be tracked as `<name>.gdoc.json` pointer files (`gdoc_mode=pointer`). Do not manually edit or delete `.gdoc.json` files unless intended.

### Command Mapping (`git` → `sd`)

| Task | Use `sd` command |
|---|---|
| Check working tree status | `sd status` (add `--remote` for ahead/behind, Drive Web edits, and lock state) |
| View uncommitted diff | `sd diff [rev]` (`HEAD` by default; accepts branch, `drive/main`, or ≥4-char hex hash) |
| Inspect a commit / draft | `sd show [rev]` |
| Record all changes as a draft | `sd commit -m "<message>"` |
| Fold changes into top draft | `sd amend [-m "<message>"]` |
| Drop top draft (keep edits) | `sd uncommit` |
| List unpublished drafts | `sd drafts` |
| Undo working-tree edits | `sd restore <paths...>` or `sd restore --all` |
| Delete tracked files | `sd rm <paths...>` |
| View commit history | `sd log [--oneline] [-n <count>]` |
| List / create / delete branches | `sd branch [name]` or `sd branch -d <name>` |
| Switch branch or commit | `sd checkout [-b] <target>` |
| Merge a branch | `sd merge <branch>` |
| Abort a conflicted merge | `sd merge --abort` |
| Mark merge conflicts resolved | `sd resolve <paths...>` then `sd commit -m "<message>"` |
| Fetch / pull from Drive | `sd fetch` / `sd pull` |
| Publish drafts to Drive | `sd publish [-a] -m "<title>" [--description "<text>"]` (or `--resume` if interrupted) |
| Inspect / update config | `sd config [list \| get <key> \| set <key> <value>]` |
| Check health / clear stale lock | `sd doctor [--recover]` / `sd unlock [--force]` |

### Agent Guardrails

- Run `sd status` before committing, restoring, or publishing.
- **Never run `sd publish`** unless the user explicitly asks to push/publish to Drive; keep intermediate work in local drafts via `sd commit -m "..."`.
- **Never run `sd restore --all`, `sd merge --abort`, or `sd unlock --force`** without verifying you will not discard wanted changes or break another teammate's active lock.
- Never edit files inside `.sd/` directly.
- Note: `sd` network commands write brief progress updates to `stderr` while keeping `stdout` clean.
