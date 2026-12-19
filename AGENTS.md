# AGENTS.md

## Conventions

- **Self-explanatory code**: Express *what* through names, types, and tests, and *why* through ADRs in `docs/adr/`. In source files, write only `pub` doc comments and `// SAFETY:` notes—keep implementation bodies comment-free (see `docs/adr/0010-code-without-comments.md`).
- **Commits and PRs**: Follow Conventional Commits for all commit messages and PR titles.

## Agent skills

### Issue tracker

Issues and specs live as GitHub issues on `DOHEX/nsh-camera-kit` (via `gh` CLI; PRs as a request surface: no). See `docs/agents/issue-tracker.md`.

### Triage labels

Default five-role vocabulary (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context repo (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.
