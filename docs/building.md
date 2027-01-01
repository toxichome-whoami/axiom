<div align="center">

# Axiom Build & Toolchain Guide

### High-Performance Pure Rust & Cargo Build Pipeline

**Universal Cargo Build · Zero External Shims · Sub-15MB Binary**

[![Version](https://img.shields.io/badge/version-0.1.33-111827.svg?style=flat-square)](https://github.com/toxichome-whoami/axiom/releases)
[![Rust](https://img.shields.io/badge/rust-1.88%2B-b7410e.svg?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-111827.svg?style=flat-square)](../LICENSE)
[![Platforms](https://img.shields.io/badge/platform-linux%20%C2%B7%20macos%20%C2%B7%20windows-111827.svg?style=flat-square)](https://github.com/toxichome-whoami/axiom/releases)

</div>

## Contents

1. [Overview](#1-overview)
2. [Prerequisites](#2-prerequisites)
3. [Quick Start](#3-quick-start)
4. [Standard Development Commands](#4-standard-development-commands)
5. [Version Automation Tool](#5-version-automation-tool)
6. [Release Optimization & Binary Footprint](#6-release-optimization--binary-footprint)
7. [Directory Lifecycle & Clean-Up](#7-directory-lifecycle--clean-up)
8. [Troubleshooting & FAQ](#8-troubleshooting--faq)

## 1. Overview

Axiom is engineered as a 100% pure Rust workspace with a TypeScript Web UI. The build produces three artifacts that load at runtime: the launcher binary `axiom`, the backend library `axiom_backend`, and the frontend asset library `axiom_frontend`. The `xtask` crate builds all three across Windows, Linux, and macOS.

High-performance native components (such as SQLite / LibSQL, mimalloc memory allocator, and cryptographic primitives) compile seamlessly using standard native toolchains:

- **Windows**: MSVC C++ Build Tools or MinGW GNU toolchain
- **Linux**: Standard GCC or Clang (`build-essential`)
- **macOS**: Xcode Command Line Tools (`clang`)

## 2. Prerequisites

| Tool        | Minimum | Recommended                                                    | Purpose                             |
| ----------- | ------- | -------------------------------------------------------------- | ----------------------------------- |
| **Rust**    | `1.88+` | `stable` (MSVC on Windows, GNU on Linux, Apple Clang on macOS) | Rust workspace compiler and `cargo` |
| **Node.js** | `18+`   | `20 LTS`                                                       | Admin Web UI compilation (`ui/`)    |

## 3. Quick Start

### 3-Step Build

```bash
# 1. Clone repository
git clone https://github.com/toxichome-whoami/axiom.git
cd axiom

# 2. Build the Web UI, both libraries, and the launcher
cargo xtask build all --release
```

The compiled artifacts will be placed together at:

- **Windows**: `target/release/axiom.exe`, `axiom_backend.dll`, `axiom_frontend.dll`
- **Linux / macOS**: `target/release/axiom`, `libaxiom_backend.*`, `libaxiom_frontend.*`

Verify the output:

```bash
./target/release/axiom --version
```

> [!NOTE]
> The launcher binary needs `axiom_backend` next to it (or set `AXIOM_BACKEND_LIB`). The backend needs `axiom_frontend` next to it (or set `AXIOM_FRONTEND_LIB`). In development, the frontend loader can also fall back to `ui/dist/`.

## 4. Standard Development Commands

Axiom uses standard Cargo workspace commands:

| Command                                | Purpose                                                          |
| -------------------------------------- | ---------------------------------------------------------------- |
| **`cargo xtask build all --release`**  | Build UI, frontend library, backend library, and launcher        |
| **`cargo xtask build all`**            | Fast unoptimized debug build in `target/debug/`                  |
| **`cargo xtask build server`**         | Build only the launcher binary                                   |
| **`cargo check --workspace`**          | Sub-second workspace type check and syntax verification          |
| **`cargo clippy --workspace`**         | Workspace-wide linting and safety checks                         |
| **`cargo test --workspace`**           | Run full workspace test suite (all crates and integration tests) |
| **`cargo test -p <crate>`**            | Run tests for a specific crate (e.g. `cargo test -p axiom-db`)   |
| **`cargo test --test e2e_simulation`** | Run full 8-phase end-to-end integration simulation               |
| **`cargo run -p axiom -- server`**     | Compile and launch the gateway server daemon in development mode |

## 5. Version Automation Tool

Axiom uses the `xtask` crate to synchronize SemVer across all workspace manifests and documentation files:

```bash
# Inspect current version from Cargo.toml
cargo xtask version get

# Preview next patch bump without writing to disk
cargo xtask version bump patch --dry-run

# Increment patch version and sync Cargo.lock
cargo xtask version bump patch

# Increment minor or major version
cargo xtask version bump minor
cargo xtask version bump major

# Set explicit version
cargo xtask version set 0.2.0
```

The `xtask` crate is a workspace member and is not part of the production release artifacts.

## 6. Release Optimization & Binary Footprint

Axiom enforces aggressive release profile settings in the root `Cargo.toml` to produce minimal release artifacts:

```toml
[profile.release]
opt-level = 3          # Maximum compiler optimizations
lto = "thin"           # Cross-crate Thin Link-Time Optimization
codegen-units = 1      # Single unit maximizes inlining opportunities
panic = "abort"        # Drops unwinding tables and landing pads
strip = true           # Strips symbols, debug info, and symbol tables
```

### Release Artifacts

| Artifact                  | Crate                    | Role                                                                              |
| ------------------------- | ------------------------ | --------------------------------------------------------------------------------- |
| **`axiom` / `axiom.exe`** | `crates/server`          | Launcher and CLI management utility                                               |
| **`axiom_backend`**       | `crates/backend_dll`     | Gateway runtime: REST and Admin APIs, database access, BLAKE3 blob engine, caches |
| **`axiom_frontend`**      | `crates/frontend_assets` | Embedded Web UI dashboard bundle (Vite single-page app)                           |

Keep all three artifacts in the same directory. The launcher loads `axiom_backend`, and the backend loads `axiom_frontend` at runtime.

## 7. Directory Lifecycle & Clean-Up

Axiom keeps generated build artifacts cleanly partitioned:

| Directory  | Generated by    | Tracked in Git?   | Safe to delete?                                    |
| ---------- | --------------- | ----------------- | -------------------------------------------------- |
| `target/`  | Cargo compiler  | No (`.gitignore`) | **Yes** — run `cargo clean`                        |
| `ui/dist/` | `npm run build` | No (`.gitignore`) | **Yes** — re-built via `npm --prefix ui run build` |

## 8. Troubleshooting & FAQ

| Problem                                 | Cause                                                  | Solution                                                                                  |
| --------------------------------------- | ------------------------------------------------------ | ----------------------------------------------------------------------------------------- |
| **`C compiler not found` during build** | System lacks a standard C/C++ compiler for native deps | Install Visual Studio Build Tools (Windows), `build-essential` (Linux), or Xcode (macOS). |
| **Web UI returns 404 or blank page**    | Frontend library is missing or stale                   | Run `cargo xtask build all` and keep `axiom_frontend` next to the binary.                 |
| **`Failed to locate axiom_backend`**    | Backend library is missing next to `axiom`             | Build with `cargo xtask build all` or set `AXIOM_BACKEND_LIB`.                            |
| **Linker error during release build**   | Outdated Rust toolchain or missing system C runtime    | Ensure Rust is updated (`rustup update stable`).                                          |
