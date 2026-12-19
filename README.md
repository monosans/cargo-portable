# cargo-portable

[![CI](https://github.com/messense/cargo-portable/workflows/CI/badge.svg)](https://github.com/messense/cargo-portable/actions?query=workflow%3ACI)
[![Crates.io](https://img.shields.io/crates/v/cargo-portable.svg)](https://crates.io/crates/cargo-portable)
[![docs.rs](https://docs.rs/cargo-portable/badge.svg)](https://docs.rs/cargo-portable/)
[![User Guide](https://img.shields.io/badge/user%20guide-netlify-00C7B7?logo=netlify)](https://cargo-portable.netlify.app/)

Cross-compile Rust projects to Linux, macOS, Windows, FreeBSD, NetBSD, illumos, Solaris, WASI, iOS, and Android without Docker, `gcc`, or preinstalled cross-compiler sysroots. Most pure Rust targets need only `rustup`. See [Prerequisites](docs/getting-started/installation.md#prerequisites) for C and C++, Windows MSVC, macOS SDK, and Android NDK requirements.

```sh
rustup target add aarch64-unknown-linux-gnu
cargo portable build --release --target aarch64-unknown-linux-gnu.2.17
```

## Highlights

- Cross-compile to Linux (glibc 2.17 to 2.44 and static or dynamic musl), [macOS](docs/guides/macos.md) (`x86_64`, `aarch64`, and `universal2` with built-in framework stubs), Windows (`gnu`, `gnullvm`, and [`msvc`](docs/guides/windows-msvc.md) with Microsoft's CRT and Windows SDK), FreeBSD, NetBSD, illumos, Solaris, and WASI.
- Pin minimum OS runtimes per build (`aarch64-unknown-linux-gnu.2.17`, `aarch64-apple-darwin.13.0`, `x86_64-unknown-freebsd.15`) and keep versioned outputs separate with `--isolated`.
- Build [C and C++ crates](docs/guides/c-and-cpp.md) through `cc-rs`, CMake, `bindgen`, and Autotools using bundled Clang, system Clang or Zig, cached header packs, and `libc++` (or optional static GNU `libstdc++`).
- [Audit ELF, Mach-O, and PE binaries](docs/guides/auditing.md) on any host for architecture, minimum glibc or macOS versions, recursive sysroot dependencies, and RPATH policies.
- Export target-scoped environments with `cargo portable env` for plain Cargo, [`maturin`, and `napi-rs`](docs/guides/integration/maturin-and-napi.md).
- Run cross-builds in CI with the [`messense/setup-cargo-portable`](https://github.com/messense/setup-cargo-portable) GitHub Action.
- Warm and verify caches with `cargo portable prepare` and `cargo portable cache` for [offline builds](docs/guides/offline-and-cache.md).
- Build [iOS ARM64 static libraries](docs/reference/targets.md#ios-static-libraries) without an Apple SDK and [Android JNI shared libraries](docs/reference/targets.md#android-jni-libraries) with NDK r28+ or an [experimental NDK-free backend on Linux](docs/reference/targets.md#experimental-android-builds-without-an-ndk).

## Installation

Install a prebuilt binary from [GitHub releases](https://github.com/messense/cargo-portable/releases). See [host architectures](docs/getting-started/installation.md#standalone-installers) for Linux, macOS, and Windows:

```sh
# Linux and macOS
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/messense/cargo-portable/releases/latest/download/cargo-portable-installer.sh | sh

# Windows (PowerShell)
powershell -ExecutionPolicy Bypass -c "irm https://github.com/messense/cargo-portable/releases/latest/download/cargo-portable-installer.ps1 | iex"

# With cargo-binstall
cargo binstall cargo-portable

# From source
cargo install cargo-portable
```

If you used the shell or PowerShell installer, run [`cargo portable self update`](docs/getting-started/installation.md#updating-cargo-portable) to update.

For GitHub Actions, use [`messense/setup-cargo-portable`](https://github.com/messense/setup-cargo-portable):

```yaml
- uses: dtolnay/rust-toolchain@stable
- uses: messense/setup-cargo-portable@main
  with:
    targets: aarch64-unknown-linux-gnu.2.17
    prepare: 'true'
    cache: 'true'
- run: cargo portable build --release --target aarch64-unknown-linux-gnu.2.17
```

See the [installation guide](docs/getting-started/installation.md) and [GitHub Actions guide](docs/guides/integration/github-actions.md) for details.

## Quick start

Run any Cargo build command through `cargo portable` with `--target`:

```sh
# Cross-compile for Linux ARM64 targeting glibc 2.17 and audit the binary
cargo portable build --release --audit --target aarch64-unknown-linux-gnu.2.17

# Check prerequisites and project native dependencies before building
cargo portable doctor --target aarch64-unknown-linux-gnu.2.17 --project

# Build a universal macOS binary
cargo portable build --release --target universal2-apple-darwin

# Build a manylinux2014 Python wheel with maturin
eval "$(cargo portable env --target aarch64-unknown-linux-gnu.2.17)"
maturin build --release --target aarch64-unknown-linux-gnu --compatibility manylinux2014
```

## Documentation

Read the full user guide at [cargo-portable.netlify.app](https://cargo-portable.netlify.app/), or browse the Markdown source in [`docs/`](docs/index.md):

- **Getting started**: [Installation](docs/getting-started/installation.md), [First steps](docs/getting-started/first-steps.md)
- **Guides**: [Building and running](docs/guides/building.md), [C and C++ dependencies](docs/guides/c-and-cpp.md), [macOS](docs/guides/macos.md), [Android and iOS](docs/guides/mobile.md), [Windows MSVC](docs/guides/windows-msvc.md), [Auditing binaries](docs/guides/auditing.md), [Offline builds and cache](docs/guides/offline-and-cache.md)
- **Integrations**: [GitHub Actions (`setup-cargo-portable`)](docs/guides/integration/github-actions.md), [Plain Cargo, maturin, and napi-rs](docs/guides/integration/maturin-and-napi.md)
- **Reference**: [CLI reference](docs/reference/cli.md), [Supported targets](docs/reference/targets.md), [Environment variables](docs/reference/environment.md), [Application compatibility](docs/reference/app-compatibility.md), [Architecture](ARCHITECTURE.md)

## Supported targets

| Target family | Notes |
| --- | --- |
| Linux glibc (`x86_64`, `aarch64`, `armv7`, `arm`, `thumbv7neon`, `armv5te`, `i686`, `i586`, `powerpc`, `powerpc64le`, `s390x`, `riscv64gc`, `riscv64a23`, `loongarch64`) | Pin any glibc version from 2.17 to 2.44 (2.29+ on `riscv64gc`, 2.36+ on `loongarch64`, 2.39+ on `riscv64a23`, up to 2.43 on `powerpc`) |
| Linux musl (`x86_64`, `aarch64`, `i686`, `powerpc64le`, `arm`, `armv7`) | Static by default; shared libraries and `-C target-feature=-crt-static` link dynamically |
| Linux musl (`riscv64gc`, `loongarch64`, big-endian `powerpc64`) | Dynamic by default, including `cdylib`; use `-C target-feature=+crt-static` for static executables |
| macOS (`x86_64`, `aarch64`, `universal2`) | Deployment version suffix, built-in framework stubs; set `SDKROOT` or run `fetch-macos-sdk` for a full SDK |
| Windows GNU / gnullvm (`x86_64`, `i686`, `aarch64`) | Cached MinGW import libraries and built-in `dlltool` for raw-dylib imports |
| Windows MSVC (`x86_64`, `aarch64`, `i686`) | Uses `fetch-msvc-sdk` or `CARGO_PORTABLE_MSVC_SDK` with `clang-cl` and `lld-link` |
| FreeBSD (`x86_64`, `aarch64`, `i686`) and NetBSD (`x86_64`) | FreeBSD 14+ and NetBSD 10.1+ with optional release suffix |
| illumos and Solaris (`x86_64`) | Linked against the illumos sysroot's libraries; C only |
| WASI (`wasm32-wasip1`, `wasm32-wasip2`, `wasm32-wasip1-threads`) | Rust, C, and C++ (`-fno-exceptions`) |
| [iOS (ARM64 device and simulator)](docs/reference/targets.md#ios-static-libraries) | Separate Rust `staticlib` archives without an Apple SDK; link the app in Xcode |
| [Android (`aarch64`, `armv7`, `x86_64`, `i686`)](docs/reference/targets.md#android-jni-libraries) | Rust and C JNI `cdylib` builds with an explicit API level, for example `aarch64-linux-android.24`. The default backend uses `ANDROID_NDK_HOME`. |

See [Supported targets](docs/reference/targets.md) for the exact triples and default baselines.

## Compared with other tools

| | cargo-portable | [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) | [cargo-xwin](https://github.com/rust-cross/cargo-xwin) | [cross](https://github.com/cross-rs/cross) |
| --- | --- | --- | --- | --- |
| Needs | `rustup`; [bundled or external Clang](docs/guides/c-and-cpp.md) or Zig for C/C++ | `zig` | LLVM (`lld-link`, `clang-cl`) | Docker or Podman |
| Linker | `rust-lld` (or `mold`/`wild` on Linux) | zig's `lld` | `lld-link` | Each target's `gcc` |
| glibc version | Any from 2.17, per build | Any from 2.17, per build | Not applicable | The image's glibc |
| C/C++ | `clang` + header pack; `libc++` (optional static `libstdc++` on Linux, MSVC STL on MSVC) | `zig cc`; `libc++` | `clang-cl` + MSVC SDK; MSVC STL | `gcc`; `libstdc++` |
| Targets | glibc, musl, macOS, Windows (`gnu`/`gnullvm`/`msvc`), FreeBSD, NetBSD, illumos, Solaris, WASI, iOS (`staticlib`), Android (NDK) | glibc, musl, macOS, Windows (`gnu`) | Windows (`msvc`) | Most Rust targets, with `cross test` under QEMU |

## How it works

`cargo-portable` uses `rustc` (`--emit=obj` with `global_asm!`) as the cross-assembler and `rust-lld` as the linker, generating versioned glibc and BSD stub libraries and minimal startup objects on demand and caching them per target. See [ARCHITECTURE.md](ARCHITECTURE.md) for the full design, platform details, header pack layout, and testing setup.

## License

MIT. Vendored ABI data files keep their upstream licenses (see [crates/cross-sysroot/data/LICENSES](crates/cross-sysroot/data/LICENSES)), and the compiler-rt ports in `crates/cross-sysroot/src/rt` keep LLVM's `Apache-2.0 WITH LLVM-exception` license.
