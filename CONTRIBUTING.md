# Contributing to nsh-camera-kit

Thank you for your interest in contributing to `nsh-camera-kit`!

## Local Setup

The repository pins its Rust toolchain in [`rust-toolchain.toml`](rust-toolchain.toml) and CLI tools (`nsh`, `cocogitto`, `lefthook`) in [`mise.toml`](mise.toml).

1. Install [mise](https://mise.jdx.dev) and install the pinned toolchain:
   ```bash
   mise install
   ```
2. Enable local git hooks (`cargo fmt --check`, comment ratchet, and Conventional Commits verification):
   ```bash
   lefthook install
   ```
3. On Linux, install the GTK4 development headers required by `nsh-platform-linux` (for example `libgtk-4-dev` on Debian/Ubuntu).

## Conventions

- **Domain vocabulary**: Use the terms defined in [`GLOSSARY.md`](GLOSSARY.md) consistently across APIs, tests, issues, and docs (avoid the listed synonyms).
- **Architecture decisions**: Record architectural trade-offs and platform constraints as ADRs in [`docs/adr/`](docs/adr/) using the concise format (`# <imperative title>`, decision paragraph, `## Considered Options`, `## Consequences`).
- **Self-explanatory code (ADR 0010)**: Keep implementation bodies free of inline comments; write only `///` / `//!` doc comments on `pub` items in `src/` and `// SAFETY:` notes directly above `unsafe` code. This is enforced by `tests/comments.rs`. If you remove legacy comments listed in `tests/comments.ratchet`, tighten the ratchet with:
  ```bash
  COMMENT_RATCHET=prune cargo test --locked --test comments
  ```
- **Conventional Commits**: All commit messages and PR titles must pass `cog verify` (e.g., `feat(android): ...`, `fix(session): ...`, `docs: ...`, `ci: ...`).

## Verification Before Opening a PR

Run the core checks locally without camera hardware:

```bash
cargo fmt --check
cargo fmt --manifest-path examples/android-camera/ext/camera-probe/Cargo.toml --check
cargo clippy --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
cargo test --locked
cargo package --locked
```

For TSX and headless `FakeCamera` integration tests:

```bash
cd examples/camera-demo
nsh check
nsh build
nsh test
```

If you modify `android/AndroidManifest.xml`, regenerate and verify the manifest-only AAR:

```bash
android/build-aar.sh
android/build-aar.sh --check
```
