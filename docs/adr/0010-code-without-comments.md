# Keep source code free of inline comments outside public docs and SAFETY notes

Following the convention established in `nsh-scanner`, implementation files carry no inline comments—only doc comments on `pub` items and `// SAFETY:` justifications on `unsafe` blocks, enforced by a test ratchet. Expressive naming and tests explain *what* the code does, ADRs in `docs/adr/` explain *why* architectural trade-offs were chosen, and issues track temporary shortcuts.

## Considered Options

- **Conventional inline comments**: Easier to jot quick notes next to code, but comments drift out of sync with refactors and duplicate rationale that belongs in ADRs or clearer abstractions.

## Consequences

- Contributors and agents must encode intent in names, types, tests, and ADRs rather than inline prose; adding an ordinary comment in implementation code will fail `cargo test`.
