# Multi-Version Typst Support (`0.10.0` – `0.15.1`)

`typst-fleet` builds **11** Typst compiler releases from a single Rust codebase (`core/src/`):

| Series | Versions | Cargo Features | Notes |
|---|---|---|---|
| `0.15.x` | `0.15.1`, `0.15.0` | `html,layout-crate,timing` (default) | Full feature set (paged, HTML, PDF/UA-1, IDE, timing) |
| `0.14.x` | `0.14.2`, `0.14.1`, `0.14.0` | `html,timing,typst_0_14` | Full feature set; pre-`typst-layout` split |
| `0.13.x` | `0.13.1`, `0.13.0` | `html,timing,typst_0_13` | HTML support; `typst::html::HtmlDocument` |
| `0.12.0` | `0.12.0` | `timing,typst_0_12` | No `typst-html` (`compile-html` returns a version diagnostic) |
| `0.11.x` | `0.11.1`, `0.11.0` | `timing,typst_0_11` | `Tracer`-based `compile`, `Prehashed`, no `typst_ide::definition` |
| `0.10.0` | `0.10.0` | `typst_0_10` | Built from `github.com/typst/typst` tag `v0.10.0` with `comemo 0.3.1` |

## Version Abstraction Layer (`core/src/compat.rs`)

All Typst API differences are isolated in [`core/src/compat.rs`](../core/src/compat.rs).  
`world.rs`, `ide.rs`, `diag.rs`, `fonts.rs`, and `renderpool.rs` remain version-agnostic and call `compat::*` helpers.

Feature flags form a cumulative chain in `core/Cargo.toml`:
```text
typst_0_10 -> typst_0_11 -> typst_0_12 -> typst_0_13 -> typst_0_14
```

## Building Locally (No Nix Required)

Prerequisites:
- Rust `nightly` with `rust-src` and `wasm32-unknown-unknown`
- `wasm-bindgen-cli` matching `core/Cargo.toml` (`0.2.121`)
- `binaryen` (`wasm-opt`) and `wasm-tools`

```sh
# Build the default version (0.15.1) into core/pkg/
make core

# Build any other supported version into versions/<v>/pkg/
make core VERSION=0.14.2
make core VERSION=0.10.0

# Build all 11 supported versions
make core-all

# Deploy core + workers + versioned WASMs into a frontend assets directory
make deploy-platform PLATFORM=/path/to/typst-platform
```

When `nix` is installed (such as in GitHub Actions), `Makefile` automatically runs builds inside `nix develop`.

## Adding a New Typst Version

1. Add the version to `SUPPORTED_VERSIONS` in `Makefile` and `.github/workflows/ci.yml`.
2. If it belongs to an existing series, no Rust changes are needed.
3. If Typst introduces breaking APIs in a new minor series, add a new feature flag in `core/Cargo.toml`, update `features_for` in `Makefile`, and implement the shims in `core/src/compat.rs`.
4. Verify locally with `cargo check --manifest-path versions/<v>/Cargo.toml --target wasm32-unknown-unknown ...` before building.
