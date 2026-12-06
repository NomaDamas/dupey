# dupey

Office document family detector. Independent of MinSync.

## Core Principles

- **Families, not cleaners**: exact SHA + MinHash near-dup + explainable latest ranking. No auto-delete.
- **Extract then hash**: never MinHash raw bytes of zip/OOXML/PDF.
- **No embeddings** in this crate. Lexical overlap only; images use classical perceptual hashing of decoded pixels, never learned vectors.
- **Latest is a score**, never a boolean SSOT claim.
- **Rust native**: gaoya for MinHash. No C++.
- **Format work is extract**: scoring is shared. v1 formats: txt/md (now), docx, hwpx, pdf text.
- **MinSync consumes this crate**; this crate does not depend on MinSync.

## No Code Comments

- **Do not write code comments** (`//`, `/* */`, `#`, docblocks, inline explanations, section banners, change history, or `TODO` notes). Let clear names, small functions, and types speak for themselves.
- Put rationale, design context, and change history in commit messages or PR descriptions, never in source files.
- Only exception: machine-consumed directives strictly required by tooling or compilers (e.g., `#[allow(...)]`, `// SAFETY:` for Rust `unsafe`, license headers).

See `docs/DIRECTION.md` and `docs/PLAN.md`.
