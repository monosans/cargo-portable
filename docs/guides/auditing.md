# Auditing binaries

`cargo portable audit` inspects ELF, Mach-O, and Windows PE files without executing them or loading host libraries. Because it only parses the binary headers and symbol tables, it works on any host OS for any target architecture.

You can also pass `--audit` to `cargo portable build` to audit every executable and shared library Cargo produces. See [Auditing during builds](building.md#auditing-during-builds).

## Auditing ELF binaries and shared libraries

Run `cargo portable audit` on an ELF executable or shared library to inspect its architecture, interpreter, direct `DT_NEEDED` dependencies, `DT_RPATH` and `DT_RUNPATH` entries, and minimum glibc version:

```console
$ cargo portable audit target/aarch64-unknown-linux-gnu/release/hello
target/aarch64-unknown-linux-gnu/release/hello:
  architecture: aarch64 (ELF64, little-endian)
  interpreter:  /lib/ld-linux-aarch64.so.1
  needed:       libgcc_s.so.1, libc.so.6
  min glibc:    2.34 (GLIBC_2.34 from libc.so.6)
```

In CI, pass `--target` with a glibc version suffix to fail when a binary exceeds the target glibc version or has the wrong architecture. The output lists each imported symbol above the pin:

```console
$ cargo portable audit --target aarch64-unknown-linux-gnu.2.28 target/aarch64-unknown-linux-gnu/release/hello
...
  target:       aarch64-unknown-linux-gnu.2.28: needs glibc 2.34, newer than 2.28, for
    gettid@GLIBC_2.30 (libc.so.6)
    __libc_start_main@GLIBC_2.34 (libc.so.6)
    ...
cargo-portable: error: target/aarch64-unknown-linux-gnu/release/hello needs a newer glibc than aarch64-unknown-linux-gnu.2.28
```

`--target` also checks `PT_INTERP` against the standard loader path for the target, such as `/lib64/ld-linux-x86-64.so.2` on x86-64. Executables and position-independent executables marked `DF_1_PIE` with `DT_NEEDED` dependencies must name a loader. Static binaries (including static PIE) and shared libraries can omit it. To inspect a custom loader path without enforcing the standard path, omit `--target`. A matching path alone does not prove the loader is installed or the program runs.

Without a version suffix, `--target` checks against the oldest glibc Rust supports on that architecture, matching builds. Binaries linked with `-z pack-relative-relocs` require `GLIBC_ABI_DT_RELR`, which glibc 2.36 introduced, and `audit` counts that requirement as glibc 2.36.

The minimum glibc version counts only mandatory requirements. `audit` lists a version as optional only when its version need has `VER_FLG_WEAK` and every symbol at that version index is an undefined `STB_WEAK` import. The import list must be complete and nonempty, and the version sections must match the tables the loader uses. Mixed bindings, copy relocations and ABI markers such as `GLIBC_ABI_DT_RELR` remain mandatory.

If `audit` can read a requirement but cannot confirm that it is optional, it counts the requirement as mandatory. If the version-need chain is truncated or its entry counts and links disagree, `audit` rejects the file even without `--target` because it cannot determine the full set of requirements.

`audit` and `build --audit` warn when an optional version exceeds the pin. That warning alone does not fail the check. For example, a binary can use `pidfd_spawnp@GLIBC_2.39` on newer systems and fall back to another way of spawning processes on glibc 2.38. Missing weak symbols can resolve to NULL. Static inspection cannot tell whether the program checks for NULL or has a safe fallback. Test those code paths on the oldest glibc you support.

`audit` also lists imported `GLIBCXX_*`, `CXXABI_*`, and `GCC_*` symbol versions and the libraries that provide them. Those versions do not count toward the glibc pin.

### Auditing musl, BSD, illumos, and Solaris binaries

A musl, FreeBSD, NetBSD, OpenBSD, illumos, or Solaris `--target` checks the architecture and the target's standard loader path: `/lib/ld-musl-<arch>.so.1` for musl (for example `/lib/ld-musl-x86_64.so.1`), `/libexec/ld-elf.so.1` for FreeBSD, `/usr/libexec/ld.elf_so` for NetBSD, `/usr/libexec/ld.so` for OpenBSD, and `/usr/lib/amd64/ld.so.1` for illumos and Solaris. Static binaries and shared libraries can omit the loader.

For FreeBSD, `audit` also lists imported `FBSD_1.x` symbol versions. Each `FBSD_1.x` first appeared in FreeBSD x+7.0, but FreeBSD backports symbols into older releases under the newer version. For example, FreeBSD 14.1 exports `execvpe` at `FBSD_1.8`. The vendored FreeBSD symbol lists do not record which point release added a symbol, so a version newer than the target release produces a warning, not a failure. Without a release suffix, the check uses the release that builds default to (14.0):

```console
$ cargo portable audit --target x86_64-unknown-freebsd.14.1 target/x86_64-unknown-freebsd/release/app
...
  warning:      FBSD_1.8 from libc.so.7 (execvpe) first appeared in FreeBSD 15.0; 14.1 has it only if backported
  target:       x86_64-unknown-freebsd.14.1: ok
```

Check that the oldest release you support exports the listed symbols, or test on it.

musl, NetBSD, and OpenBSD do not version their C library symbols, so `audit` has no minimum C library version to check for them. illumos and Solaris binaries link against unversioned stubs, so they carry no C library versions either.

### Rejecting absolute RPATH entries

Use `--deny-absolute-rpath`, with or without `--target`, to fail on any colon-separated `DT_RPATH` or `DT_RUNPATH` entry starting with `/` (such as `/home/build/lib`). Relative paths and `$ORIGIN/../lib` pass. By default, `audit` never expands path tokens or checks whether directories exist on the host.

### Checking deployed libraries recursively

Audit an application together with all of its transitive shared libraries inside a staged target root:

```sh
cargo portable audit --recursive --sysroot ./rootfs \
  --target aarch64-unknown-linux-gnu.2.17 ./rootfs/bin/app
```

Stage a target filesystem containing the real runtime libraries. The generated `cargo-portable` sysroot holds link stubs and is not a runtime filesystem.

`--recursive` requires both `--sysroot` and a Linux GNU `--target`. If the input names an interpreter, the audit follows symlinks at that exact path inside the root and checks the loader's ELF architecture, bitness, and byte order. A library with the same name elsewhere cannot substitute for it. A staged custom loader still fails the standard path check.

The audit traverses `DT_NEEDED` breadth-first, validates each library once against the same architecture, glibc pin, and optional `--deny-absolute-rpath` policy, and reports failures with their dependency chain (for example, `app -> libplugin.so -> libcodec.so: not found in sysroot`). `PT_INTERP` alone does not add a library to this graph.

For each dependency edge, the audit compares the consumer's version needs (`DT_VERNEED`) with the resolved library's definitions (`DT_VERDEF`), even when the files lack section headers. A later consumer can require a different version of an already loaded library. For example, `app -> libplugin.so -> libcodec.so: /lib/libcodec.so: version CODEC_2 not found` means the plugin needs a version the staged library does not define. `CODEC_3` alone cannot satisfy `CODEC_2`.

The audit matches the provider name against `DT_NEEDED`, the staged path, and the loaded library's `DT_SONAME`. If a dependency names an already loaded library, the audit reuses that library instead of checking a later filesystem candidate and its children. For example, if `/vendor/codec.so` loads first and declares `libcodec.so.1` as its SONAME, a plugin requesting `libcodec.so.1` must work with `/vendor/codec.so`.

The audit fails if a mandatory version need names no loaded provider, if `PT_DYNAMIC` points to different bytes than the loader maps, or if its file range ends before `DT_NULL`.

Like glibc, this check accepts a provider without a version definition table and skips needs marked `VER_FLG_WEAK`. A weak symbol alone does not make its version need weak. The glibc pin still uses the stricter optional-import rules above. A matching version does not guarantee that a particular symbol will resolve. Test the program in the deployment image.

Path resolution inside `--sysroot` follows these rules:

- Target absolute paths, including symlink targets, resolve relative to `--sysroot`.
- `$ORIGIN` and `${ORIGIN}` resolve to the directory of the object declaring the path. An input outside `--sysroot` has no target origin.
- `RUNPATH` replaces `RPATH` for that object's direct dependencies. Only `RPATH` propagates to descendants.
- After `RPATH` and `RUNPATH`, the search checks `/lib/<multiarch>` and `/usr/lib/<multiarch>` (for example `aarch64-linux-gnu`), then `/lib64` and `/usr/lib64` on 64-bit targets, then `/lib` and `/usr/lib`.
- A dependency name containing `/` resolves directly as a target path.
- An invalid or truncated ELF candidate fails the audit even if a later directory contains a valid library. A different ELF class or machine can still fall through to a compatible library.
- Empty and working-directory-relative search entries are ignored.
- `audit` never executes files or consults host libraries, environment search paths, loader caches, or `ld.so.conf`.

## Auditing Mach-O binaries

`cargo portable audit` parses single-architecture and universal Mach-O files, reporting each slice's architecture, minimum macOS deployment version, linked dylibs, and `LC_RPATH` entries:

```sh
cargo portable audit --target universal2-apple-darwin.12.0 target/universal2-apple-darwin/release/hello
```

A Darwin `--target` verifies that the requested architecture slice is present (both `x86_64` and `aarch64` for `universal2`). When the target includes a version suffix, the check fails if a requested slice lacks a recorded macOS minimum or requires a newer version. This check verifies the deployment version recorded by the linker, not runtime API availability.

`--deny-absolute-rpath` checks every slice's `LC_RPATH` entries.

## Auditing Windows PE executables and DLLs

`cargo portable audit` reads PE32 and PE32+ images on any host without loading DLLs or searching disk:

```sh
cargo portable audit app.exe plugin.dll
cargo portable audit --json --target x86_64-pc-windows-msvc app.exe plugin.dll
```

Passing a Windows target (`gnu`, `gnullvm`, or `msvc`) validates PE format, machine architecture, and bitness. `--deny-absolute-rpath` has no effect on PE files.

Keep these PE inspection limits in mind:

- The declared subsystem version is a header value, not a verified minimum Windows release.
- Runtime names identify direct DLL dependencies, not which compiler built the image.
- Delay-loaded DLLs may only be required when specific functions execute.
- Static libraries, transitive DLL dependencies, and libraries loaded dynamically through `LoadLibrary` are not listed.

## Machine-readable JSON output

Pass `--json` to write a JSON array of per-file results to stdout in input order, even when auditing a single file:

```sh
cargo portable audit --json --deny-absolute-rpath \
  --target x86_64-unknown-linux-gnu.2.28 app libplugin.so > audit.json
```

`audit` exits `0` if every file passes and `1` if any check fails. In JSON mode, `audit` continues inspecting remaining files after a file fails. Invalid CLI arguments still print a diagnostic to stderr instead of JSON.

Every entry includes `file`, `ok` (boolean), and `errors` (array of strings, empty on success). Unreadable or unparseable files contain only those three fields. Parsed files add format-specific fields:

### ELF fields

| Fields | Meaning |
| --- | --- |
| `format`, `arch`, `bits`, `endian` | `"elf"`, architecture, `32` or `64`, `"little"` or `"big"` |
| `interpreter`, `min_glibc`, `target` | Interpreter path, minimum glibc version such as `"2.34"`, and checked target; each is a string or `null` |
| `needed`, `rpath`, `runpath` | Ordered arrays of direct dependencies and search path entries, empty when absent |
| `requirements` | Array of version needs such as `{"library":"libc.so.6","name":"GLIBC_2.39","symbols":["pidfd_spawnp"],"optional":true}`; glibc entries include `optional`. Imported symbols are sorted and may be empty. |
| `warnings` | Optional glibc versions above the pin, or FreeBSD symbol versions newer than the release, for this file, as diagnostic strings. Empty without `--target`. |
| `dependencies` | Added with `--recursive`; each entry has a `chain` (input followed by dependency names), target `path` (`null` if unresolved), `ok`, `errors`, and the ELF fields above on first parse. Later edges with missing versions get their own error entries. |

In recursive mode, `min_glibc` on each object describes that individual file, while the input's top-level `ok` and `errors` reflect the full traversal. A glibc 2.17 executable fails a 2.17 check if one of its libraries imports a `GLIBC_2.34` symbol.

### Mach-O fields

| Fields | Meaning |
| --- | --- |
| `format`, `target` | `"macho"` and the requested target string (or `null`) |
| `slices` | Array of objects, each containing `arch`, `min_macos`, `dylibs`, and `rpaths` |

### PE fields

| Fields | Meaning |
| --- | --- |
| `format`, `kind`, `machine`, `arch`, `bits`, `endian` | `"pe"`, `"exe"` or `"dll"`, numeric COFF machine code, architecture, `32` or `64`, `"little"` |
| `subsystem`, `subsystem_version` | Subsystem name and declared `major.minor` string (for example `"console"` and `"6.0"`) |
| `imports`, `delay_imports` | DLL names in import table order, empty arrays when absent |
| `runtimes` | Recognized imports from both tables, such as `{"family":"MSVC","library":"VCRUNTIME140.dll"}`; families include `UCRT` (including `api-ms-win-crt-*`), `MSVCRT`, `MSVC`, and `MinGW` |

## Detecting portability regressions between releases

A glibc pin can miss a change in the C++ runtime. For example, `@parcel/watcher-linux-x64-glibc` 2.4.1 and 2.5.0 both require glibc 2.14 and list the same five shared libraries. But 2.5.0 raised the highest `GLIBCXX` requirement from 3.4.19 to 3.4.22 and `CXXABI` from 1.3.5 to 1.3.9. Debian 8's `libstdc++.so.6` provides all the versions the older addon needs and lacks several the newer one needs.

In CI, compare the same ELF executable or shared library from two releases, **previous release first**. This Bash example requires `jq`. Replace the target and paths with yours:

```bash
set -eo pipefail
cargo portable audit --json --target x86_64-unknown-linux-gnu.2.28 \
  previous/app current/app | jq -e '
  def version: (. // "0") | split(".") | map(tonumber);
  def minimums:
    reduce (.requirements[] | .library as $lib |
      .name | capture("^(?<family>GLIBCXX|CXXABI|GCC)_(?<v>[0-9.]+)$") |
      {key: ($lib + ":" + .family), v}) as $r
      ({glibc: .min_glibc};
       .[$r.key] = ([.[$r.key], $r.v] | max_by(version)));

  if any(.[]; .ok == false) then error(map(.errors[]) | join("; ")) else . end |
  map(minimums) as [$old, $new] |
  {added_libraries: (.[1].needed - .[0].needed),
   raised_minimums: [$new | to_entries[] |
     select((.value | version) > ($old[.key] | version)) |
     {runtime: .key, from: $old[.key], to: .value}]}
'
```

The job fails if either audit fails. The comparison **reports changes for review**: it compares version components numerically, keeps each library's requirements separate, and reports `from: null` for a new requirement. To fail on any new or higher minimum, add `| .raised_minimums == []` after the output object inside the `jq` filter.

Check whether your oldest supported system supplies the new versions. Review `added_libraries` separately: a wheel can bundle a library under a new hashed name without adding a system dependency. Comparing every imported symbol also creates noise when the symbols change but the runtime minimum stays the same.
