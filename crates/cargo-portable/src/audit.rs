//! `cargo portable audit`: read an ELF binary's architecture, interpreter,
//! direct dependencies, search paths and symbol versions, without
//! loading it or looking at the host's libraries.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use anyhow::{Context, Result, bail, ensure};
use goblin::container::Ctx;
use goblin::elf::{
    Elf, SectionHeader,
    dynamic::{DT_NULL, DT_VERDEF, DT_VERDEFNUM, DT_VERNEED, DT_VERNEEDNUM, DT_VERSYM},
    header,
    program_header::{PT_DYNAMIC, PT_INTERP, PT_LOAD},
    section_header::{SHT_GNU_VERDEF, SHT_GNU_VERNEED, SHT_GNU_VERSYM},
    sym::STB_WEAK,
    symver::{VER_FLG_WEAK, VerdefSection, VerneedSection},
};
use serde_json::{Value, json};

use crate::{GlibcVersion, Libc, Target, cross_sysroot::Bsd};

/// What `audit` reads from one ELF file.
#[derive(Debug)]
pub struct Audit {
    /// Rust's `target_arch` name for `e_machine`, such as `x86_64` or `arm`.
    pub arch: &'static str,
    pub is_64: bool,
    pub little_endian: bool,
    pub interpreter: Option<String>,
    requires_interpreter: bool,
    dynamic_mapped: bool,
    pub soname: Option<String>,
    /// `DT_NEEDED` entries in order.
    pub needed: Vec<String>,
    /// Colon-separated search paths split into entries, in loader order.
    pub rpath: Vec<String>,
    pub runpath: Vec<String>,
    /// Every `GLIBC_*` version the file requires, oldest first.
    pub glibc: Vec<GlibcRequirement>,
    /// GLIBCXX, CXXABI, GCC and FreeBSD's FBSD_1.x requirements,
    /// independent of the glibc pin.
    pub runtime: Vec<RuntimeRequirement>,
    // Version-node checks precede symbol binding and are independent of the pin.
    required: BTreeMap<String, Vec<(u32, String)>>,
    definitions: BTreeSet<(u32, String)>,
}

#[derive(Debug)]
pub struct RuntimeRequirement {
    pub library: String,
    pub name: String,
    pub symbols: Vec<String>,
}

/// A `GLIBC_*` entry in `.gnu.version_r` and the symbols bound to it.
#[derive(Debug, PartialEq, Eq)]
pub struct GlibcRequirement {
    /// The library the version comes from, such as `libc.so.6`.
    pub library: String,
    /// The version name, such as `GLIBC_2.34` or `GLIBC_ABI_DT_RELR`.
    pub name: String,
    /// The oldest glibc that defines the version.
    pub glibc: GlibcVersion,
    /// The loader can leave these imports unresolved. Call sites may still need them.
    pub optional: bool,
    /// Imported symbols bound to the version, sorted.
    pub symbols: Vec<String>,
}

impl Audit {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if !bytes.starts_with(b"\x7fELF") {
            bail!("not an ELF file; audit reads Linux ELF binaries and shared libraries");
        }
        let elf = Elf::parse(bytes).context("failed to parse ELF")?;
        let mut interpreter = None;
        for ph in elf
            .program_headers
            .iter()
            .filter(|ph| ph.p_type == PT_INTERP)
        {
            if interpreter.is_some() {
                bail!("multiple ELF interpreter segments (PT_INTERP)");
            }
            let path = bytes.get(ph.file_range()).and_then(|data| {
                let path = std::ffi::CStr::from_bytes_until_nul(data).ok()?;
                path.to_str().ok().filter(|s| !s.is_empty())
            });
            interpreter = Some(
                path.context("invalid ELF interpreter (PT_INTERP)")?
                    .to_owned(),
            );
        }
        let str_at = |offset| elf.dynstrtab.get_at(offset).unwrap_or("").to_string();

        // Join version needs to imported symbols by version index (vna_other).
        let mut by_index = BTreeMap::new();
        let dynamic_mapped = dynamic_segment_matches(&elf);
        let complete = dynamic_mapped && loader_version_tables_match(&elf);
        let ctx = Ctx::new(elf.header.container()?, elf.header.endianness()?);
        let mut required = BTreeMap::<String, Vec<_>>::new();
        let needs = version_section(&elf, SHT_GNU_VERNEED, DT_VERNEED, DT_VERNEEDNUM)?;
        if let Some(section) = needs.as_ref().or_else(|| {
            elf.section_headers
                .iter()
                .find(|s| s.sh_type == SHT_GNU_VERNEED)
        }) {
            let verneed = VerneedSection::parse(bytes, std::slice::from_ref(section), ctx)?
                .context("missing ELF version need section")?;
            // Goblin ends both iterators silently on truncated data. Check the
            // advertised counts and the terminating links before trusting them.
            let count = section.sh_info;
            ensure!(count != 0, "invalid ELF version need count");
            let mut iter = verneed.iter();
            for i in 0..count {
                let need = iter.next().context("truncated ELF version need chain")?;
                if need.vn_version != 1
                    || (need.vn_next == 0) != (i + 1 == count)
                    || need.vn_cnt == 0
                {
                    bail!("invalid ELF version need chain");
                }
                let library = elf
                    .dynstrtab
                    .get_at(need.vn_file)
                    .context("invalid ELF version need library")?;
                let mut auxiliaries = need.iter();
                for j in 0..need.vn_cnt {
                    let aux = auxiliaries
                        .next()
                        .context("truncated ELF version need auxiliary chain")?;
                    if (aux.vna_next == 0) != (j + 1 == need.vn_cnt) {
                        bail!("invalid ELF version need auxiliary chain");
                    }
                    let name = elf
                        .dynstrtab
                        .get_at(aux.vna_name)
                        .context("invalid ELF version need name")?
                        .to_owned();
                    if needs.is_some() && aux.vna_flags & VER_FLG_WEAK == 0 {
                        required
                            .entry(library.to_owned())
                            .or_default()
                            .push((aux.vna_hash, name.clone()));
                    }
                    let glibc = glibc_version(&name);
                    if glibc.is_some()
                        || name.starts_with("GLIBCXX_")
                        || name.starts_with("CXXABI_")
                        || name.starts_with("GCC_")
                        || freebsd_release(&name).is_some()
                    {
                        let req = RuntimeRequirement {
                            library: library.to_owned(),
                            name,
                            symbols: Vec::new(),
                        };
                        // The loader checks version availability before resolving symbols.
                        // Weak symbols alone cannot relax a mandatory version check.
                        let index = aux.vna_other & 0x7fff;
                        let weak = complete
                            && index > 1
                            && aux.vna_flags & VER_FLG_WEAK != 0
                            && !req.name.starts_with("GLIBC_ABI_");
                        if by_index.insert(index, (glibc, req, weak)).is_some() {
                            bail!("ambiguous ELF version need index {index}");
                        }
                    }
                }
            }
        }
        let mut definitions = BTreeSet::new();
        if let Some(section) = version_section(&elf, SHT_GNU_VERDEF, DT_VERDEF, DT_VERDEFNUM)? {
            let count = section.sh_info;
            let defs = VerdefSection::parse(bytes, &[section], ctx)?
                .context("missing ELF version definitions")?;
            let mut iter = defs.iter();
            for i in 0..count {
                let def = iter
                    .next()
                    .context("truncated ELF version definition chain")?;
                ensure!(
                    def.vd_version == 1 && def.vd_cnt > 0 && (def.vd_next == 0) == (i + 1 == count),
                    "invalid ELF version definition chain"
                );
                // Later Verdaux entries name parents, not additional definitions.
                let aux = def
                    .iter()
                    .next()
                    .context("missing ELF version definition name")?;
                let name = elf
                    .dynstrtab
                    .get_at(aux.vda_name)
                    .context("invalid ELF version definition name")?;
                definitions.insert((def.vd_hash, name.to_owned()));
            }
        }
        if let Some(versym) = &elf.versym {
            for (i, sym) in elf.dynsyms.iter().enumerate() {
                let Some(v) = versym.get_at(i) else { continue };
                if let Some((_, req, weak)) = by_index.get_mut(&v.version()) {
                    // A copy relocation defines storage in the executable, but
                    // the loader still needs the provider's versioned symbol.
                    let name = str_at(sym.st_name);
                    *weak &= sym.st_shndx == 0 && sym.st_bind() == STB_WEAK && !name.is_empty();
                    req.symbols.push(name);
                }
            }
        }
        let mut glibc = Vec::new();
        let mut runtime = Vec::new();
        for (version, mut req, weak) in by_index.into_values() {
            req.symbols.sort();
            req.symbols.dedup();
            if let Some(version) = version {
                glibc.push(GlibcRequirement {
                    library: req.library,
                    name: req.name,
                    glibc: version,
                    optional: weak && !req.symbols.is_empty(),
                    symbols: req.symbols,
                });
            } else {
                runtime.push(req);
            }
        }
        glibc.sort_by(|a, b| (a.glibc, &a.name).cmp(&(b.glibc, &b.name)));
        runtime.sort_by(|a, b| (&a.name, &a.library).cmp(&(&b.name, &b.library)));

        let paths = |tags: &[&str]| {
            tags.iter()
                .flat_map(|s| s.split(':'))
                .map(str::to_owned)
                .collect()
        };

        Ok(Self {
            arch: elf_arch(elf.header.e_machine, elf.is_64),
            is_64: elf.is_64,
            little_endian: elf.little_endian,
            interpreter,
            dynamic_mapped,
            soname: elf.soname.map(str::to_owned),
            // Goblin distinguishes PIE from shared objects using DF_1_PIE.
            // Static PIE can have a dynamic section without needing a loader.
            requires_interpreter: !elf.is_lib && !elf.libraries.is_empty(),
            needed: elf.libraries.iter().map(|s| s.to_string()).collect(),
            rpath: paths(&elf.rpaths),
            runpath: paths(&elf.runpaths),
            glibc,
            runtime,
            required,
            definitions,
        })
    }

    /// Recursive resolution depends on the loader seeing the same dynamic tags.
    pub fn check_dynamic_mapping(&self) -> Result<()> {
        ensure!(
            self.dynamic_mapped,
            "PT_DYNAMIC is unterminated or does not match the loader mapping"
        );
        Ok(())
    }

    /// Names from mandatory version needs, including aliases of loaded objects.
    pub fn version_providers(&self) -> impl Iterator<Item = &str> {
        self.required.keys().map(String::as_str)
    }

    /// glibc accepts providers without DT_VERDEF, with a warning.
    pub fn missing_versions<'a>(
        &'a self,
        library: &str,
        provider: &'a Audit,
    ) -> impl Iterator<Item = &'a str> {
        self.required
            .get(library)
            .into_iter()
            .flatten()
            .filter(|version| {
                !provider.definitions.is_empty() && !provider.definitions.contains(*version)
            })
            .map(|(_, name)| name.as_str())
    }

    pub fn json(&self) -> Value {
        let requirements: Vec<_> = self.glibc.iter().map(|r| json!({
            "library": r.library, "name": r.name, "symbols": r.symbols, "optional": r.optional
        }))
            .chain(self.runtime.iter().map(|r| json!({"library": r.library, "name": r.name, "symbols": r.symbols})))
            .collect();
        json!({
            "format": "elf", "arch": self.arch, "bits": if self.is_64 {64} else {32},
            "endian": if self.little_endian {"little"} else {"big"},
            "interpreter": self.interpreter, "needed": self.needed,
            "rpath": self.rpath, "runpath": self.runpath,
            "min_glibc": self.min_glibc().map(|r| r.glibc.to_string()),
            "requirements": requirements,
        })
    }

    pub fn search_paths(&self) -> [(&'static str, &[String]); 2] {
        [("RPATH", &self.rpath), ("RUNPATH", &self.runpath)]
    }

    /// The oldest glibc that has every mandatory version in this file.
    pub fn min_glibc(&self) -> Option<&GlibcRequirement> {
        self.glibc.iter().rfind(|r| !r.optional)
    }

    /// Requirements `target` may lack that static inspection cannot prove
    /// missing: optional glibc versions above the pin, and FreeBSD versions
    /// newer than the release, which FreeBSD backports symbols into.
    pub fn warnings(&self, target: &Target) -> Vec<String> {
        match target.libc {
            Libc::Glibc(pin) => self.glibc.iter().filter(|r| r.optional && r.glibc > pin).map(|r| {
                format!("optional {} from {} exceeds glibc {pin} ({}); missing symbols may resolve to NULL, fallback safety is unknown", r.name, r.library, r.symbols.join(", "))
            }).collect(),
            Libc::Bsd(Bsd::FreeBsd, major, minor) => self
                .runtime
                .iter()
                .filter_map(|r| {
                    let release = freebsd_release(&r.name).filter(|&release| release > major)?;
                    Some(format!(
                        "{} from {} ({}) first appeared in FreeBSD {release}.0; {major}.{minor} has it only if backported",
                        r.name,
                        r.library,
                        r.symbols.join(", ")
                    ))
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Check the file against a Linux, BSD, illumos or Solaris target: the architecture and
    /// interpreter must match and no mandatory glibc requirement may exceed
    /// the pin. Returns the glibc requirements that exceed it.
    pub fn check(&self, target: &Target) -> Result<Vec<&GlibcRequirement>> {
        if !target.is_elf() {
            bail!("ELF audit requires a Linux, BSD, illumos or Solaris target, not `{target}`");
        }
        self.check_arch(target)?;
        if self.requires_interpreter || self.interpreter.is_some() {
            let expected = match target.libc {
                Libc::Glibc(_) => cross_sysroot::glibc::ldso(target)?.to_owned(),
                Libc::Bsd(os, ..) => cross_sysroot::bsd::ldso(os).to_owned(),
                Libc::Solarish(_) => cross_sysroot::solarish::LDSO.to_owned(),
                _ => cross_sysroot::musl::ldso(target)?,
            };
            if self.interpreter.as_deref() != Some(&*expected) {
                bail!(
                    "ELF interpreter is {}, expected {expected} for `{target}`",
                    self.interpreter.as_deref().unwrap_or("missing")
                );
            }
        }
        let Libc::Glibc(pin) = target.libc else {
            return Ok(Vec::new());
        };
        Ok(self
            .glibc
            .iter()
            .filter(|r| !r.optional && r.glibc > pin)
            .collect())
    }

    /// Check an ELF object independently of its libc version requirements.
    pub fn check_arch(&self, target: &Target) -> Result<()> {
        let want = target_arch(target.arch());
        let big_endian = matches!(
            target.arch(),
            "s390x"
                | "powerpc"
                | "powerpc64"
                | "aarch64_be"
                | "mips"
                | "mips64"
                | "mipsisa32r6"
                | "mipsisa64r6"
        );
        let bits32 = matches!(want, "arm" | "x86" | "riscv32" | "mips" | "powerpc")
            || target.triple.ends_with("gnux32");
        if !target.is_elf()
            || self.arch != want
            || self.little_endian == big_endian
            || self.is_64 == bits32
        {
            bail!(
                "the file is {}, but `{target}` is {want}",
                self.arch_description()
            );
        }
        Ok(())
    }

    fn arch_description(&self) -> String {
        format!(
            "{} (ELF{}, {}-endian)",
            self.arch,
            if self.is_64 { 64 } else { 32 },
            if self.little_endian { "little" } else { "big" }
        )
    }
}

impl fmt::Display for Audit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "  architecture: {}", self.arch_description())?;
        writeln!(
            f,
            "  interpreter:  {}",
            self.interpreter.as_deref().unwrap_or("none")
        )?;
        let needed = if self.needed.is_empty() {
            "none".to_string()
        } else {
            self.needed.join(", ")
        };
        writeln!(f, "  needed:       {needed}")?;
        for (tag, paths) in self.search_paths() {
            if !paths.is_empty() {
                writeln!(f, "  {tag}: {}", paths.join(":"))?;
            }
        }
        for req in &self.runtime {
            writeln!(f, "  requires:     {} from {}", req.name, req.library)?;
        }
        for req in self.glibc.iter().filter(|r| r.optional) {
            writeln!(
                f,
                "  optional:     {} from {}: {}",
                req.name,
                req.library,
                req.symbols.join(", ")
            )?;
        }
        match self.min_glibc() {
            Some(r) => writeln!(
                f,
                "  min glibc:    {} ({} from {})",
                r.glibc, r.name, r.library
            ),
            None => writeln!(
                f,
                "  min glibc:    none (no mandatory GLIBC_* version requirements)"
            ),
        }
    }
}

/// One line per symbol, `pthread_create@GLIBC_2.34 (libc.so.6)`, or one line
/// for the version itself when no symbol uses it.
impl fmt::Display for GlibcRequirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.symbols.is_empty() {
            write!(f, "{} ({}", self.name, self.library)?;
            if !self.name.ends_with(&self.glibc.to_string()) {
                write!(f, ", glibc {}", self.glibc)?;
            }
            return f.write_str(")");
        }
        for (i, sym) in self.symbols.iter().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            write!(f, "{sym}@{} ({})", self.name, self.library)?;
        }
        Ok(())
    }
}

// Goblin's version iterators take section headers, but the loader follows
// dynamic pointers even when the section headers have been stripped.
fn version_section(
    elf: &Elf<'_>,
    kind: u32,
    pointer: u64,
    number: u64,
) -> Result<Option<SectionHeader>> {
    let label = if kind == SHT_GNU_VERNEED {
        "ELF version need"
    } else {
        "ELF version definition"
    };
    let Some(dynamic) = &elf.dynamic else {
        return Ok(None);
    };
    let tag = |kind| -> Result<Option<u64>> {
        let mut entries = dynamic.dyns.iter().filter(|d| d.d_tag == kind);
        let value = entries.next().map(|d| d.d_val);
        ensure!(entries.next().is_none(), "ambiguous {label} table");
        Ok(value)
    };
    let (addr, count) = match (tag(pointer)?, tag(number)?) {
        (None, None) => return Ok(None),
        (Some(addr), Some(count @ 1..=0xffff_ffff)) => (addr, count as u32),
        _ => bail!("invalid {label} table"),
    };
    let (offset, mut size) = elf
        .program_headers
        .iter()
        .filter(|p| p.p_type == PT_LOAD)
        .find_map(|p| {
            let delta = addr.checked_sub(p.p_vaddr)?;
            let size = p.p_filesz.min(p.p_memsz).checked_sub(delta)?;
            (size > 0).then_some((p.p_offset.checked_add(delta)?, size))
        })
        .with_context(|| format!("unmapped {label} table"))?;
    if let Some(section) = elf.section_headers.iter().find(|s| s.sh_type == kind) {
        ensure!(section.sh_info == count, "invalid {label} count");
        if section.sh_offset == offset {
            size = size.min(section.sh_size);
        }
    }
    ensure!(
        matches_load(elf, addr, offset, size),
        "invalid {label} mapping"
    );
    Ok(Some(SectionHeader {
        sh_type: kind,
        sh_offset: offset,
        sh_size: size,
        sh_info: count,
        ..Default::default()
    }))
}

fn matches_load(elf: &Elf<'_>, addr: u64, offset: u64, size: u64) -> bool {
    let Some(end) = addr.checked_add(size) else {
        return false;
    };
    let mut loads = elf.program_headers.iter().filter(|p| {
        p.p_type == PT_LOAD && p.p_vaddr < end && addr < p.p_vaddr.saturating_add(p.p_memsz)
    });
    let Some(load) = loads.next() else {
        return false;
    };
    let Some(delta) = addr.checked_sub(load.p_vaddr) else {
        return false;
    };
    loads.next().is_none()
        && load.p_offset.checked_add(delta) == Some(offset)
        && end - load.p_vaddr <= load.p_filesz.min(load.p_memsz)
}

// Goblin reads PT_DYNAMIC at p_offset; glibc uses its mapped address.
fn dynamic_segment_matches(elf: &Elf<'_>) -> bool {
    let mut segments = elf
        .program_headers
        .iter()
        .filter(|p| p.p_type == PT_DYNAMIC);
    let Some(segment) = segments.next() else {
        return elf.dynamic.is_none();
    };
    // Goblin also stops at p_filesz, while glibc walks until DT_NULL.
    segments.next().is_none()
        && elf
            .dynamic
            .as_ref()
            .and_then(|d| d.dyns.last())
            .is_some_and(|d| d.d_tag == DT_NULL)
        && segment.p_filesz <= segment.p_memsz
        && matches_load(elf, segment.p_vaddr, segment.p_offset, segment.p_filesz)
}

// Only relax glibc requirements when the version sections match the loader's tables.
fn loader_version_tables_match(elf: &Elf<'_>) -> bool {
    let Some(dynamic) = &elf.dynamic else {
        return false;
    };
    let tag = |kind| {
        let mut entries = dynamic.dyns.iter().filter(|d| d.d_tag == kind);
        let value = entries.next()?.d_val;
        entries.next().is_none().then_some(value)
    };
    for (kind, pointer) in [(SHT_GNU_VERSYM, DT_VERSYM), (SHT_GNU_VERNEED, DT_VERNEED)] {
        let mut sections = elf.section_headers.iter().filter(|s| s.sh_type == kind);
        let (Some(section), Some(addr)) = (sections.next(), tag(pointer)) else {
            return false;
        };
        if sections.next().is_some()
            || section.sh_addr != addr
            || !matches_load(elf, addr, section.sh_offset, section.sh_size)
        {
            return false;
        }
        if kind == SHT_GNU_VERSYM && section.sh_size != elf.dynsyms.len() as u64 * 2 {
            return false;
        }
        if kind == SHT_GNU_VERNEED && tag(DT_VERNEEDNUM) != Some(section.sh_info.into()) {
            return false;
        }
    }
    true
}

/// The glibc release a version name implies: `GLIBC_2.17` is 2.17, and
/// `GLIBC_ABI_DT_RELR` (linked with `-z pack-relative-relocs`) is 2.36.
/// `GLIBC_PRIVATE` and other names imply no release.
fn glibc_version(name: &str) -> Option<GlibcVersion> {
    if name == "GLIBC_ABI_DT_RELR" {
        return Some(GlibcVersion::new(2, 36, 0));
    }
    name.strip_prefix("GLIBC_")?.parse().ok()
}

/// The FreeBSD release that introduced a symbol version: `FBSD_1.x`
/// first appeared in FreeBSD x+7.
fn freebsd_release(name: &str) -> Option<u8> {
    name.strip_prefix("FBSD_1.")?
        .parse::<u8>()
        .ok()?
        .checked_add(7)
}

/// Rust's `target_arch` for an ELF `e_machine`.
fn elf_arch(machine: u16, is_64: bool) -> &'static str {
    match machine {
        header::EM_X86_64 => "x86_64",
        header::EM_386 => "x86",
        header::EM_AARCH64 => "aarch64",
        header::EM_MIPS if is_64 => "mips64",
        header::EM_MIPS => "mips",
        header::EM_ARM => "arm",
        header::EM_PPC => "powerpc",
        header::EM_PPC64 => "powerpc64",
        header::EM_S390 => "s390x",
        header::EM_RISCV if is_64 => "riscv64",
        header::EM_RISCV => "riscv32",
        header::EM_LOONGARCH => "loongarch64",
        other => header::machine_to_str(other),
    }
}

/// Rust's `target_arch` for the architecture part of a glibc target triple.
fn target_arch(arch: &str) -> &str {
    match arch {
        "i586" | "i686" => "x86",
        "armv5te" | "armv7" | "thumbv7neon" => "arm",
        "powerpc64le" => "powerpc64",
        "aarch64_be" => "aarch64",
        "mipsel" | "mipsisa32r6" | "mipsisa32r6el" => "mips",
        "mips64el" | "mipsisa64r6" | "mipsisa64r6el" => "mips64",
        "riscv32gc" => "riscv32",
        "riscv64gc" | "riscv64a23" => "riscv64",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glibc_version_names() {
        assert_eq!(
            glibc_version("GLIBC_2.2.5"),
            Some(GlibcVersion::new(2, 2, 5))
        );
        assert_eq!(
            glibc_version("GLIBC_2.34"),
            Some(GlibcVersion::new(2, 34, 0))
        );
        assert_eq!(
            glibc_version("GLIBC_ABI_DT_RELR"),
            Some(GlibcVersion::new(2, 36, 0))
        );
        assert_eq!(glibc_version("GLIBC_PRIVATE"), None);
        assert_eq!(glibc_version("GCC_3.0"), None);
    }

    #[test]
    fn freebsd_version_names() {
        assert_eq!(freebsd_release("FBSD_1.0"), Some(7));
        assert_eq!(freebsd_release("FBSD_1.8"), Some(15));
        assert_eq!(freebsd_release("FBSD_PRIVATE_1.0"), None);
        assert_eq!(freebsd_release("GLIBC_2.17"), None);
    }
}
