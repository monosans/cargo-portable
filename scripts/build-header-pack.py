#!/usr/bin/env python3
"""Build the cross-sysroot header pack from pinned zig releases.

The pack is split into parts, so a build downloads only what its target
needs: one part per OS with its C headers (and, for Windows, mingw-w64's
import library definitions, preprocessed per arch), and one of two libcxx parts with
the libc++/libc++abi sources and the lists of files zig compiles for them.
Every part unpacks into the same layout and carries its upstream licenses
and a `parts/<part>` file naming the pack version. The zig binary is never
run: only files from its lib/ directory, and libcxx.zig from its
source, are read. Zig has no illumos headers: that part comes from the
illumos project's sysroot archive.

usage: scripts/build-header-pack.py [--allow-unpinned] <pack version> <output dir>
The pack version is the zig version, a dash and a revision (0.17.1-4).
Writes <output dir>/cross-sysroot-data-<pack version>-<part>.tar.xz for each
part and SHA256SUMS, and prints the sha256 of each part.
Set ZIG_MIRRORS to a comma-separated list of Zig mirror base URLs to try before
falling back to ziglang.org (every download is verified against UPSTREAM_SHA256).

Pinned output sha256s in crates/cross-sysroot/src/data.rs are generated on
ubuntu-24.04 (Python's lzma output can vary across liblzma versions).
"""

import hashlib
import io
import lzma
import os
import re
import sys
import tarfile
import urllib.error
import urllib.request

ZIG_MIRROR_SOURCE = "github-messense-cargo-portable"
LIBCXX_ZIG_URL = "https://codeberg.org/ziglang/zig/raw/tag/{v}/src/libs/libcxx.zig"
LIBCXX18_ZIG_URL = "https://raw.githubusercontent.com/ziglang/zig/0.13.0/src/libcxx.zig"

# The sysroot scripts/update-illumos-stubs.py reads, and the CDDL text of the
# illumos-gate commit it was built from.
ILLUMOS_SYSROOT = "20210501-e0b4275f34-v0"
ILLUMOS_SYSROOT_URL = (
    f"https://github.com/illumos/sysroot/releases/download/{ILLUMOS_SYSROOT}/"
    f"illumos-sysroot-i386-{ILLUMOS_SYSROOT}.tar.gz"
)
ILLUMOS_SYSROOT_SHA256 = "28d8f4f6d84331ff1e99ac3d68b917cf8174897a5c00171c5e493253eb1587f6"
ILLUMOS_LICENSE_URL = (
    "https://raw.githubusercontent.com/illumos/illumos-gate/"
    "2ed5ea5a06df7f669d20d88729c625981a0de7bc/usr/src/OPENSOLARIS.LICENSE"
)
ILLUMOS_LICENSE_SHA256 = "1ffb70c33c4f79f04e947facc5c7851f289609256aacb47fc115f700427d9520"

# Pinned sha256s of upstream inputs per Zig release, so pack rebuilds never
# silently consume modified or floating upstream files. 0.16.0 supplies the
# PowerPC glibc ABI data (scripts/update-powerpc-abilists.py).
UPSTREAM_SHA256 = {
    "0.13.0": {
        "zig": "d45312e61ebcc48032b77bc4cf7fd6915c11fa16e4aad116b66c9468211230ea",
        "libcxx.zig": "211d62692955326ad41da1cc7aa6aa1c3363d3e5106f3173b2f8070a10de7928",
    },
    "0.16.0": {
        "zig": "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
        "libcxx.zig": "ecf95f312968baab5b9dfedd26b1bd0a2dd7f88c9b4c242c82b5067cf9530fe7",
    },
    "0.17.1": {
        "zig": "3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a",
        "libcxx.zig": "8841f6225a2694adad95ec37f2f7054c091589cf0a2281e91c519031e15ea134",
    },
}


def include_part(name):
    """The part a directory of lib/libc/include belongs to, or None."""
    if re.fullmatch(r"(any|[a-z0-9_]+)-linux-[a-z0-9_]+|generic-(glibc|musl)", name):
        return "linux"
    if re.fullmatch(r"any-darwin-any", name):
        return "darwin"
    if re.fullmatch(r"any-windows-any", name):
        return "windows"
    if name == "wasm-wasi-musl":
        return "wasi"
    m = re.fullmatch(r"[a-z0-9_]+-(freebsd|netbsd|openbsd)-[a-z0-9_]+|generic-(freebsd|netbsd|openbsd)", name)
    if m:
        return m.group(1) or m.group(2)
    return None


# Upstream licenses: (file in licenses/, path under zig's lib/, parts).
LICENSES = [
    ("glibc.txt", "libc/glibc/LICENSES", ["linux"]),
    ("musl.txt", "libc/musl/COPYRIGHT", ["linux", "wasi"]),
    ("mingw-w64.txt", "libc/mingw/COPYING", ["windows"]),
    ("wasi-libc.txt", "libc/wasi/LICENSE-MIT", ["wasi"]),
    ("freebsd.txt", "libc/freebsd/COPYRIGHT", ["freebsd"]),
    ("libcxx.txt", "libcxx/LICENSE.TXT", ["libcxx"]),
    ("libcxxabi.txt", "libcxxabi/LICENSE.TXT", ["libcxx"]),
    ("zig.txt", "../LICENSE", None),
]

NOTICES = {
    "linux": """\
  include/*-linux-gnu, generic-glibc, *-linux-any   glibc (LGPL-2.1+ with exceptions) and Linux UAPI headers (GPL-2.0 WITH Linux-syscall-note)
  include/*-linux-musl, generic-musl                musl (MIT)
""",
    "darwin": "  include/any-darwin-any                            Apple (APSL-2.0 and BSD; see the headers)\n",
    "windows": "  include/any-windows-any, mingw                    mingw-w64 (public domain, ZPL and others; see mingw-w64.txt)\n",
    "wasi": "  include/generic-musl                              musl (MIT)\n  include/wasm-wasi-musl                            wasi-libc (MIT, Apache-2.0 WITH LLVM-exception; see wasi-libc.txt)\n",
    "freebsd": "  include/*-freebsd-*, generic-freebsd               FreeBSD (BSD-2-Clause and others; see freebsd.txt)\n",
    "netbsd": "  include/*-netbsd-*, generic-netbsd                 NetBSD (BSD; see the headers)\n",
    "openbsd": "  include/*-openbsd-*, generic-openbsd               OpenBSD (ISC, BSD; see the headers)\n",
    "libcxx": "  libcxx, libcxxabi                                 LLVM (Apache-2.0 WITH LLVM-exception)\n",
}

NOTICE = """\
zig-{v}
This part of the cargo-portable header pack is built from zig {zig}'s lib/
directory by scripts/build-header-pack.py in
https://github.com/messense/cargo-portable. Each file keeps its upstream
license, in the {licenses}/ directory:

{files}"""


def zig_urls(version, mirrors_env=None):
    """Candidate Zig tarball URLs: ZIG_MIRRORS first, then ziglang.org."""
    platform = "linux-x86_64" if version == "0.13.0" else "x86_64-linux"
    filename = f"zig-{platform}-{version}.tar.xz"
    raw = os.environ.get("ZIG_MIRRORS", "") if mirrors_env is None else mirrors_env
    urls = []
    for entry in raw.split(","):
        base = entry.strip().rstrip("/")
        if not base:
            continue
        urls.append(f"{base}/{filename}?source={ZIG_MIRROR_SOURCE}")
    urls.append(f"https://ziglang.org/download/{version}/{filename}")
    return urls


def fetch_any(urls, expected_sha256=None, allow_unpinned=False):
    if not urls:
        raise SystemExit("error: no download URLs configured")
    errors = []
    for idx, url in enumerate(urls):
        print(f"downloading {url}", file=sys.stderr)
        try:
            with urllib.request.urlopen(url, timeout=60) as r:
                data = r.read()
        except (urllib.error.URLError, OSError, TimeoutError) as err:
            reason = f"{url}: {err}"
            errors.append(reason)
            if idx + 1 < len(urls):
                print(f"warning: mirror failed ({reason}); trying next URL", file=sys.stderr)
            continue
        got = hashlib.sha256(data).hexdigest()
        if expected_sha256 is None:
            if not allow_unpinned:
                raise SystemExit(
                    f"error: no pinned sha256 in UPSTREAM_SHA256 for {url} (got {got}); "
                    "add it to UPSTREAM_SHA256 or pass --allow-unpinned"
                )
            print(f"unpinned {url}: sha256={got}", file=sys.stderr)
            return data
        if got.lower() != expected_sha256.lower():
            reason = f"{url} has sha256 {got}, expected {expected_sha256}"
            errors.append(reason)
            if idx + 1 < len(urls):
                print(f"warning: mirror failed ({reason}); trying next URL", file=sys.stderr)
            continue
        return data
    raise SystemExit("error: all download URLs failed:\n  - " + "\n  - ".join(errors))


def fetch(url, expected_sha256=None, allow_unpinned=False):
    return fetch_any([url], expected_sha256, allow_unpinned)


def zig_files(src, name):
    body = re.search(r"const %s = \[_\]\[\]const u8\{(.*?)\n\};" % name, src, re.S).group(1)
    # Commented-out entries are files zig skips.
    lines = [l for l in body.splitlines() if not l.strip().startswith("//")]
    return re.findall(r'"([^"]+)"', "\n".join(lines))


# mingw-w64 import library definitions: lib<arch>/ for one arch, lib-common/
# preprocessed for each. The C runtimes are left out: rust-mingw ships the
# one each Rust target links.
MINGW_ARCHES = {
    "x86_64": ("lib64", {"__x86_64__": 1, "__SIZEOF_LONG_DOUBLE__": 16, "__SIZEOF_DOUBLE__": 8}),
    "aarch64": ("libarm64", {"__aarch64__": 1, "__SIZEOF_LONG_DOUBLE__": 8, "__SIZEOF_DOUBLE__": 8}),
    "i686": ("lib32", {"__i386__": 1, "__SIZEOF_LONG_DOUBLE__": 12, "__SIZEOF_DOUBLE__": 8}),
}
MINGW_CRT = re.compile(r"^(ucrtbase|vcruntime|api-ms-win-crt-|msvcr|msvcp|crtdll|ntdllcrt)", re.I)


def preprocess_def(text, includes, defines):
    """The C preprocessor subset mingw-w64's .def.in files use: #include of
    def-include/, object and one-argument macros, #if/#ifdef/#ifndef/#else."""
    macros = dict(defines)  # name -> int value, or (param, body) for F(x)
    out, stack = [], []  # stack of (active, taken) per #if

    def cond(expr):
        expr = re.sub(r"defined\s*\(?\s*(\w+)\s*\)?", lambda m: " 1 " if m.group(1) in macros else " 0 ", expr)
        expr = expr.replace("&&", " and ").replace("||", " or ")
        expr = re.sub(r"!(?!=)", " not ", expr)
        expr = re.sub(r"\b[A-Za-z_]\w*\b", lambda m: m.group(0) if m.group(0) in ("and", "or", "not")
                      else str(macros.get(m.group(0), 0) if not isinstance(macros.get(m.group(0)), tuple) else 1), expr)
        assert re.fullmatch(r"(\s|\d|[()=<>!]|and|or|not)*", expr), expr
        return bool(eval(expr, {"__builtins__": {}}))

    def expand(line):
        while True:
            new = re.sub(r"\b(\w+)\(([^()]*)\)", lambda m: (
                macros[m.group(1)][1].replace(macros[m.group(1)][0], m.group(2))
                if isinstance(macros.get(m.group(1)), tuple) else m.group(0)), line)
            if new == line:
                return line
            line = new

    def run(text):
        for line in text.splitlines():
            s = line.strip()
            active = all(a for a, _ in stack)
            d = re.match(r"#\s*(\w+)\s*(.*)", s)
            if d:
                kw, rest = d.group(1), d.group(2).split("//")[0].strip()
                name = re.match(r"\w*", rest).group(0)
                if kw in ("if", "ifdef", "ifndef"):
                    v = cond(rest) if kw == "if" else (name in macros) == (kw == "ifdef")
                    stack.append((active and v, v))
                elif kw == "elif":
                    _, taken = stack.pop()
                    v = not taken and cond(rest)
                    stack.append((all(a for a, _ in stack) and v, taken or v))
                elif kw == "else":
                    _, taken = stack.pop()
                    stack.append((all(a for a, _ in stack) and not taken, True))
                elif kw == "endif":
                    stack.pop()
                elif not active:
                    pass
                elif kw == "include":
                    run(includes[rest.strip('"<>')])
                elif kw == "define":
                    m = re.match(r"(\w+)(?:\((\w+)\))?\s*(.*)", rest)
                    if m.group(2):
                        macros[m.group(1)] = (m.group(2), m.group(3))
                    else:
                        macros[m.group(1)] = int(m.group(3)) if m.group(3).isdigit() else 1
                elif kw == "undef":
                    macros.pop(name, None)
                elif kw == "error":
                    raise ValueError(rest)
            elif active and s and not s.startswith("//"):
                out.append(expand(line).rstrip())
    run(text)
    assert not stack
    return "\n".join(out) + "\n"


def i386_def(text):
    """Rewrite an i386 definition from dlltool's MinGW conventions (symbols
    without the leading underscore, stdcall names imported without their @N
    suffix, as dlltool --kill-at does) to the MSVC ones of rust-lld's /def:
    `_Name@N==Name`, the symbol and the name the DLL exports."""
    out, exports = [], False
    for line in text.splitlines():
        code, _, comment = line.partition(";")
        tokens = code.split()
        if not exports or not tokens or tokens[0].startswith("?"):
            exports = exports or (tokens[:1] == ["EXPORTS"])
            out.append(line)
            continue
        sym, rest = tokens[0], tokens[1:]
        if "==" in sym:
            sym, _, ext = sym.partition("==")
        elif rest[:1] == ["=="]:
            ext, rest = rest[1], rest[2:]
        elif rest[:1] and rest[0].startswith("=="):
            ext, rest = rest[0][2:], rest[1:]
        else:
            # A fastcall @Name@N or stdcall Name@N exports as Name.
            ext = re.sub(r"@\d+$", "", sym).lstrip("@")
        symbol = sym if sym.startswith("@") else "_" + sym
        out.append(" ".join([f"{symbol}=={ext}", *rest]))
    return "\n".join(out) + "\n"


def mingw_defs(files):
    """files maps paths under lib/libc/mingw/ to their contents."""
    includes = {p.split("/", 1)[1]: t for p, t in files.items() if p.startswith("def-include/")}
    defs = {}
    for arch, (arch_dir, defines) in MINGW_ARCHES.items():
        chosen = {}
        # The arch's own directory wins over lib-common.
        for d in ("lib-common", arch_dir):
            for p, t in files.items():
                dirname, _, base = p.rpartition("/")
                m = re.fullmatch(r"(.+)\.def(\.in)?", base)
                if dirname != d or not m or MINGW_CRT.match(m.group(1)):
                    continue
                if "crt-aliases" in t or "-common.def.in" in t:
                    continue
                chosen[m.group(1).lower()] = t
        for name, t in chosen.items():
            text = preprocess_def(t, includes, defines)
            if arch == "i686":
                text = i386_def(text)
            defs[f"mingw/{arch}/{name}.def"] = text.encode()
    return defs


def libcxx_part(zig, src, legacy=False):
    if legacy:
        files = [f for f in zig_files(src, "libcxx_files") if not f.startswith("src/support/ibm/")]
    else:
        files = zig_files(src, "libcxx_base_files") + zig_files(src, "libcxx_thread_files")
    members = {}
    dirs = ("libcxx/include/", "libcxx/src/", "libcxx/libc/", "libcxxabi/include/", "libcxxabi/src/")
    for m in zig.getmembers():
        rel = m.name.partition("/lib/")[2]
        if m.isfile() and rel.startswith(dirs):
            members[rel] = zig.extractfile(m).read()
    for lib, sources in [("libcxx", files), ("libcxxabi", zig_files(src, "libcxxabi_files"))]:
        for f in sources:
            assert f"{lib}/{f}" in members, f
        members[f"{lib}-files.txt"] = ("\n".join(sources) + "\n").encode()
    return members


def libcxx18_part(pack_version):
    pins = UPSTREAM_SHA256["0.13.0"]
    data = fetch_any(zig_urls("0.13.0"), pins["zig"])
    src = fetch(LIBCXX18_ZIG_URL, pins["libcxx.zig"]).decode()
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:xz") as zig:
        members = libcxx_part(zig, src, legacy=True)
        for dest, path, wanted in LICENSES:
            if not wanted or "libcxx" in wanted:
                name = os.path.normpath(f"zig-linux-x86_64-0.13.0/lib/{path}")
                members["licenses/" + dest] = zig.extractfile(name).read()
    # Both variants can be unpacked into one CARGO_PORTABLE_DATA directory.
    part = {"libcxx18/" + name: data for name, data in members.items()}
    part["parts/libcxx18"] = NOTICE.format(
        v=pack_version, zig="0.13.0", files=NOTICES["libcxx"], licenses="libcxx18/licenses"
    ).encode()
    return part


def illumos_part(pack_version):
    """The headers of the illumos sysroot, for illumos and Solaris targets."""
    data = fetch(ILLUMOS_SYSROOT_URL, ILLUMOS_SYSROOT_SHA256)
    part = {"licenses/illumos.txt": fetch(ILLUMOS_LICENSE_URL, ILLUMOS_LICENSE_SHA256)}
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as t:
        for m in t.getmembers():
            if m.name.startswith("usr/include/") and (m.isfile() or m.issym()):
                # extractfile follows the few symlinks (iso/*_iso.h).
                part["include/illumos/" + m.name[len("usr/include/"):]] = t.extractfile(m).read()
    part["parts/illumos"] = f"""\
zig-{pack_version}
This part of the cargo-portable header pack holds the C headers of the
illumos sysroot {ILLUMOS_SYSROOT}
({ILLUMOS_SYSROOT_URL}),
written by scripts/build-header-pack.py in
https://github.com/messense/cargo-portable. Each file keeps its upstream
license, in the licenses/ directory:

  include/illumos                                   illumos (CDDL-1.0 and others; see illumos.txt and the headers)
""".encode()
    return part


def main():
    args = sys.argv[1:]
    allow_unpinned = False
    if args and args[0] == "--allow-unpinned":
        allow_unpinned = True
        args = args[1:]
    if len(args) != 2:
        raise SystemExit(
            "usage: scripts/build-header-pack.py [--allow-unpinned] <pack version> <output dir>"
        )
    pack_version, out_dir = args
    version = re.fullmatch(r"(.+)-\d+", pack_version).group(1)
    pins = UPSTREAM_SHA256.get(version, {})
    zig_bytes = fetch_any(zig_urls(version), pins.get("zig"), allow_unpinned)
    zig = tarfile.open(fileobj=io.BytesIO(zig_bytes), mode="r:xz")
    libcxx_zig = fetch(
        LIBCXX_ZIG_URL.format(v=version), pins.get("libcxx.zig"), allow_unpinned
    ).decode()

    parts = {p: {} for p in NOTICES}
    parts["libcxx"] = libcxx_part(zig, libcxx_zig)
    mingw = {}
    licenses = {}
    prefix = f"zig-x86_64-linux-{version}/lib/"
    for m in zig.getmembers():
        if not m.isfile():
            continue
        name = m.name
        if name == f"zig-x86_64-linux-{version}/LICENSE":
            rel = "../LICENSE"
        elif name.startswith(prefix):
            rel = name[len(prefix):]
        else:
            continue
        parts_of = rel.split("/")
        part = None
        if parts_of[:2] == ["libc", "mingw"] and parts_of[2] in ("def-include", "lib-common", *(d for d, _ in MINGW_ARCHES.values())):
            mingw["/".join(parts_of[2:])] = zig.extractfile(m).read().decode()
        elif parts_of[:2] == ["libc", "include"]:
            part = include_part(parts_of[2])
            keep = "include/" + "/".join(parts_of[2:])
            # wasi-libc's headers build on musl's generic ones, as in zig.
            if parts_of[2] == "generic-musl":
                parts["wasi"][keep] = zig.extractfile(m).read()
        for dest, src, _ in LICENSES:
            if rel == src:
                licenses[dest] = zig.extractfile(m).read()
        if part:
            parts[part][keep] = zig.extractfile(m).read()

    parts["windows"].update(mingw_defs(mingw))
    for dest, _, wanted in LICENSES:
        for part in wanted or parts:
            parts[part]["licenses/" + dest] = licenses[dest]
    for part, notice in NOTICES.items():
        parts[part][f"parts/{part}"] = NOTICE.format(
            v=pack_version, zig=version, files=notice, licenses="licenses"
        ).encode()
    parts["libcxx18"] = libcxx18_part(pack_version)
    parts["illumos"] = illumos_part(pack_version)

    os.makedirs(out_dir, exist_ok=True)
    sums = []
    for part, members in parts.items():
        asset = f"cross-sysroot-data-{pack_version}-{part}.tar.xz"
        raw = io.BytesIO()
        with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as t:
            for name in sorted(members):
                info = tarfile.TarInfo(name)
                info.size, info.mode, info.mtime = len(members[name]), 0o644, 0
                t.addfile(info, io.BytesIO(members[name]))
        data = lzma.compress(raw.getvalue(), format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC64, preset=9 | lzma.PRESET_EXTREME)
        with open(os.path.join(out_dir, asset), "wb") as f:
            f.write(data)
        sha = hashlib.sha256(data).hexdigest()
        sums.append(f"{sha}  {asset}\n")
        print(f"{asset}: {len(members)} files, {len(data)} bytes", file=sys.stderr)
        print(f'    ("{part}", "{sha}"),')
    with open(os.path.join(out_dir, "SHA256SUMS"), "w") as f:
        f.writelines(sums)


if __name__ == "__main__":
    main()
