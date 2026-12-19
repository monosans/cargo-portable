//! The target model: a Rust target triple, an optional version suffix,
//! and the per-architecture facts the sysroot generator needs.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, bail};

/// A glibc version such as `2.17` or `2.2.5`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct GlibcVersion {
    pub major: u8,
    pub minor: u8,
    pub patch: u8,
}

impl GlibcVersion {
    pub const fn new(major: u8, minor: u8, patch: u8) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for GlibcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.patch == 0 {
            write!(f, "{}.{}", self.major, self.minor)
        } else {
            write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
        }
    }
}

impl FromStr for GlibcVersion {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let parts = s
            .split('.')
            .map(|p| p.parse::<u8>())
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("invalid glibc version `{s}`"))?;
        match parts[..] {
            [major, minor] => Ok(Self::new(major, minor, 0)),
            [major, minor, patch] => Ok(Self::new(major, minor, patch)),
            _ => bail!("invalid glibc version `{s}`, expected something like 2.17"),
        }
    }
}

/// Which C library (and object format) a target uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Libc {
    Glibc(GlibcVersion),
    /// Bionic at an explicit minimum Android API level.
    Android(u32),
    Musl,
    Darwin,
    Mingw,
    /// `*-pc-windows-msvc`: Microsoft's Visual C++ runtime and Windows SDK,
    /// fetched from Microsoft or supplied by the user (see
    /// [`crate::msvc_sdk`]).
    Msvc,
    /// `wasm32-wasip*`: wasi-libc from rustup's self-contained files.
    Wasi,
    /// A BSD at a release (`major`, `minor`): the oldest one its binaries
    /// run on.
    Bsd(Bsd, u8, u8),
    /// illumos, or Solaris 11.4, which links against illumos' libraries.
    Solarish(Solarish),
}

/// The operating systems descended from OpenSolaris.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Solarish {
    Illumos,
    Solaris,
}

/// The BSDs zig ships libc data for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bsd {
    FreeBsd,
    NetBsd,
    OpenBsd,
}

impl Bsd {
    fn from_triple(triple: &str) -> Option<Self> {
        if triple.ends_with("-unknown-freebsd") {
            Some(Self::FreeBsd)
        } else if triple.ends_with("-unknown-netbsd") {
            Some(Self::NetBsd)
        } else if triple.ends_with("-unknown-openbsd") {
            Some(Self::OpenBsd)
        } else {
            None
        }
    }

    /// The release a target without a version suffix builds for: the
    /// oldest one zig's lists and the Rust standard library both support.
    fn default_version(self) -> (u8, u8) {
        match self {
            Self::FreeBsd => (14, 0),
            Self::NetBsd => (10, 1),
            Self::OpenBsd => (7, 8),
        }
    }
}

/// Facts about a glibc architecture. The `_start` code is a port of glibc's
/// `sysdeps/<arch>/start.S`; `INIT_LOAD`/`INIT_LIT` are replaced depending on
/// whether `__libc_start_main` still takes an init callback (glibc < 2.34).
pub(crate) struct GnuArch {
    /// Rust target triples that map to this entry.
    pub rust: &'static [&'static str],
    /// Target name in zig's `abilists`.
    pub abilists: &'static str,
    pub ldso: &'static str,
    pub ptr64: bool,
    pub stat_ver: i32,
    pub mknod_ver: i32,
    pub start: &'static str,
    /// `(init present, init absent)` replacements for `INIT_LOAD` and `INIT_LIT`.
    pub init_load: (&'static str, &'static str),
    pub init_lit: (&'static str, &'static str),
    pub gcc_s: &'static [(&'static str, &'static str)],
    /// Extra assembly for `libc_nonshared.a` (helpers libgcc.a would provide).
    pub nonshared_asm: &'static [(&'static str, &'static str)],
    /// The oldest glibc Rust's standard library supports on this arch.
    pub min_glibc: GlibcVersion,
}

const X86_64_START: &str = r#"
.att_syntax prefix
.text
.globl _start
.type _start,%function
_start:
    xor %ebp, %ebp
    mov %rdx, %r9
    pop %rsi
    mov %rsp, %rdx
    and $-16, %rsp
    push %rax
    push %rsp
    xor %r8d, %r8d
    INIT_LOAD
    mov main@GOTPCREL(%rip), %rdi
    call *__libc_start_main@GOTPCREL(%rip)
    hlt
"#;

const AARCH64_START: &str = r#"
.text
.globl _start
.type _start,%function
_start:
    mov x29, #0
    mov x30, #0
    mov x5, x0
    ldr x1, [sp]
    add x2, sp, #8
    mov x6, sp
    adrp x0, :got:main
    ldr x0, [x0, :got_lo12:main]
    INIT_LOAD
    mov x4, #0
    bl __libc_start_main
    bl abort
"#;

// PC-relative literals only: absolute ones fail PIE links with R_ARM_ABS32.
const ARM_START: &str = r#"
.text
.syntax unified
.arm
.globl _start
.type _start,%function
_start:
    mov fp, #0
    mov lr, #0
    pop {a2}
    mov a3, sp
    push {a3}
    push {a1}
    INIT_LOAD
    ldr a1, .Lmain
.Lp2: add a1, pc, a1
    bl __libc_start_main
    bl abort
INIT_LIT
.Lmain: .word main - (.Lp2 + 8)
"#;

// i386: the PIC (Scrt1.o) variant, which finds the GOT through %ebx.
const I686_START: &str = r#"
.att_syntax prefix
.text
.globl _start
.type _start,%function
_start:
    xorl %ebp, %ebp
    popl %esi
    movl %esp, %ecx
    andl $0xfffffff0, %esp
    pushl %eax
    pushl %esp
    pushl %edx
    call .Lget_pc
    addl $_GLOBAL_OFFSET_TABLE_, %ebx
    pushl $0
    INIT_LOAD
    pushl %ecx
    pushl %esi
    pushl main@GOT(%ebx)
    call __libc_start_main@PLT
    hlt
.Lget_pc:
    movl (%esp), %ebx
    ret
.section .rodata
.globl _fp_hw
.type _fp_hw,%object
.size _fp_hw, 4
_fp_hw: .long 3
"#;

// powerpc64le (ELFv2): __libc_start_main gets a pointer to
// { sda_base, main, init, fini } instead of main itself. The global entry
// point derives the TOC pointer from r12, which ld.so sets to _start.
const PPC64LE_START: &str = r#"
.section .data.rel.ro.local,"aw"
.balign 8
.Lstart_addresses:
    .quad 0
    .quad main
    INIT_LIT
    .quad 0
.text
.globl _start
.type _start,%function
_start:
0:  addis 2, 12, .TOC.-0b@ha
    addi 2, 2, .TOC.-0b@l
    .localentry _start, .-_start
    mr 9, 1
    clrrdi 1, 1, 4
    li 0, 0
    stdu 1, -128(1)
    mtlr 0
    std 0, 0(1)
    addis 8, 2, .Lstart_addresses@toc@ha
    addi 8, 8, .Lstart_addresses@toc@l
    b __libc_start_main
    nop
"#;

// powerpc: __libc_start_main takes the same structure as on powerpc64le.
// rust-lld's PLT stubs in position-independent code load through r30, so
// point it at the GOT as glibc does. r13 gets the unused small data base.
const PPC_START: &str = r#"
.section .data.rel.ro.local,"aw"
.balign 4
.Lstart_addresses:
    .long 0
    .long main
    INIT_LIT
    .long 0
.text
.globl _start
.type _start,%function
_start:
    mr 9, 1
    clrrwi 1, 1, 4
    bcl 20, 31, .Lgot
.Lgot:
    mflr 13
    li 0, 0
    stwu 1, -16(1)
    mtlr 0
    stw 0, 0(1)
    addis 30, 13, _GLOBAL_OFFSET_TABLE_-.Lgot@ha
    addis 8, 13, .Lstart_addresses-.Lgot@ha
    addi 30, 30, _GLOBAL_OFFSET_TABLE_-.Lgot@l
    lwzu 13, .Lstart_addresses-.Lgot@l(8)
    b __libc_start_main@plt
"#;

const S390X_START: &str = r#"
.text
.globl _start
.type _start,%function
_start:
    la %r4, 8(%r15)
    lg %r3, 0(%r15)
    lghi %r0, -16
    ngr %r15, %r0
    aghi %r15, -176
    xc 0(8,%r15), 0(%r15)
    stmg %r14, %r15, 160(%r15)
    la %r7, 160(%r15)
    lghi %r6, 0
    INIT_LOAD
    larl %r2, main@GOTENT
    lg %r2, 0(%r2)
    brasl %r14, __libc_start_main@plt
    .word 0
"#;

// lld does not relax against gp unless asked, but set it as glibc does.
const RISCV64_START: &str = r#"
.text
.globl _start
.type _start,%function
_start:
.option push
.option norelax
    lla gp, __global_pointer$
.option pop
    mv a5, a0
.Lmain:
    auipc a0, %got_pcrel_hi(main)
    ld a0, %pcrel_lo(.Lmain)(a0)
    ld a1, 0(sp)
    addi a2, sp, 8
    andi sp, sp, -16
    INIT_LOAD
    li a4, 0
    mv a6, sp
    call __libc_start_main@plt
    ebreak
"#;

const LOONGARCH64_START: &str = r#"
.text
.globl _start
.type _start,%function
_start:
    or $a5, $a0, $zero
    la.got $a0, main
    ld.d $a1, $sp, 0
    addi.d $a2, $sp, 8
    bstrins.d $sp, $zero, 3, 0
    move $a3, $zero
    move $a4, $zero
    or $a6, $sp, $zero
    bl __libc_start_main
    bl abort
"#;

// libgcc_s unwinder ABI, checked against real libgcc_s.so.1 files (CentOS 7
// x86_64 gcc 4.8.5; Debian arm64, i386, powerpc, ppc64el, s390x, riscv64,
// loong64).
pub(crate) const GCC_S: &[(&str, &str)] = &[
    ("_Unwind_Backtrace", "GCC_3.3"),
    ("_Unwind_DeleteException", "GCC_3.0"),
    ("_Unwind_FindEnclosingFunction", "GCC_3.3"),
    ("_Unwind_Find_FDE", "GCC_3.0"),
    ("_Unwind_ForcedUnwind", "GCC_3.0"),
    ("_Unwind_GetCFA", "GCC_3.3"),
    ("_Unwind_GetDataRelBase", "GCC_3.0"),
    ("_Unwind_GetGR", "GCC_3.0"),
    ("_Unwind_GetIP", "GCC_3.0"),
    ("_Unwind_GetIPInfo", "GCC_4.2.0"),
    ("_Unwind_GetLanguageSpecificData", "GCC_3.0"),
    ("_Unwind_GetRegionStart", "GCC_3.0"),
    ("_Unwind_GetTextRelBase", "GCC_3.0"),
    ("_Unwind_RaiseException", "GCC_3.0"),
    ("_Unwind_Resume", "GCC_3.0"),
    ("_Unwind_Resume_or_Rethrow", "GCC_3.3"),
    ("_Unwind_SetGR", "GCC_3.0"),
    ("_Unwind_SetIP", "GCC_3.0"),
    ("__gcc_personality_v0", "GCC_3.3.1"),
];

// ARM EHABI: most symbols are GCC_3.0, the EHABI-specific ones GCC_3.5.
const GCC_S_ARM: &[(&str, &str)] = &[
    ("_Unwind_Backtrace", "GCC_4.3.0"),
    ("_Unwind_Complete", "GCC_3.5"),
    ("_Unwind_DeleteException", "GCC_3.0"),
    ("_Unwind_ForcedUnwind", "GCC_3.0"),
    ("_Unwind_GetCFA", "GCC_3.3"),
    ("_Unwind_GetDataRelBase", "GCC_3.0"),
    ("_Unwind_GetLanguageSpecificData", "GCC_3.0"),
    ("_Unwind_GetRegionStart", "GCC_3.0"),
    ("_Unwind_GetTextRelBase", "GCC_3.0"),
    ("_Unwind_RaiseException", "GCC_3.0"),
    ("_Unwind_Resume", "GCC_3.0"),
    ("_Unwind_Resume_or_Rethrow", "GCC_3.3"),
    ("_Unwind_VRS_Get", "GCC_3.5"),
    ("_Unwind_VRS_Pop", "GCC_3.5"),
    ("_Unwind_VRS_Set", "GCC_3.5"),
    ("__aeabi_unwind_cpp_pr0", "GCC_3.5"),
    ("__aeabi_unwind_cpp_pr1", "GCC_3.5"),
    ("__aeabi_unwind_cpp_pr2", "GCC_3.5"),
    ("__gnu_unwind_frame", "GCC_3.5"),
    ("__gcc_personality_v0", "GCC_3.3.1"),
];

// __aeabi_read_tp normally comes from libgcc.a; compiler_builtins lacks it.
// `.arm` because Thumb targets otherwise assemble Thumb code under a symbol
// marked as ARM, which callers enter in the wrong state.
const ARM_NONSHARED: &[(&str, &str)] = &[(
    "__aeabi_read_tp",
    ".arm\n.text\n.globl __aeabi_read_tp\n.hidden __aeabi_read_tp\n.type __aeabi_read_tp,%function\n__aeabi_read_tp:\n    mrc p15, 0, r0, c13, c0, 3\n    bx lr\n",
)];

// ARMv5 has no TPIDRURO; ask the kernel helper at 0xffff0fe0, as glibc does.
const ARMV5_NONSHARED: &[(&str, &str)] = &[(
    "__aeabi_read_tp",
    ".text\n.globl __aeabi_read_tp\n.hidden __aeabi_read_tp\n.type __aeabi_read_tp,%function\n__aeabi_read_tp:\n    mvn r0, #0xf000\n    sub pc, r0, #31\n",
)];

const ARM_INIT_LOAD: (&str, &str) = (
    "ldr ip, .Linit\n.Lp1: add ip, pc, ip\n    mov a4, #0\n    push {a4}\n    mov a4, ip",
    "mov a4, #0\n    push {a4}",
);
const ARM_INIT_LIT: (&str, &str) = (".Linit: .word __libc_csu_init - (.Lp1 + 8)", "");

// Both RISC-V profiles use LP64D, but Rust sets different glibc floors.
const RISCV64GC: GnuArch = GnuArch {
    rust: &["riscv64gc-unknown-linux-gnu"],
    abilists: "riscv64-linux-gnu",
    ldso: "/lib/ld-linux-riscv64-lp64d.so.1",
    ptr64: true,
    stat_ver: 0,
    mknod_ver: 0,
    start: RISCV64_START,
    init_load: ("lla a3, __libc_csu_init", "li a3, 0"),
    init_lit: ("", ""),
    gcc_s: GCC_S,
    nonshared_asm: &[],
    min_glibc: GlibcVersion::new(2, 29, 0),
};

// At process entry $25 is unspecified. Recover the GOT from a local
// branch-and-link, preserving the loader's finalizer in $2.
const MIPS: GnuArch = GnuArch {
    rust: &["mips-unknown-linux-gnu"],
    abilists: "mips-linux-gnueabihf",
    ldso: "/lib/ld.so.1",
    ptr64: false,
    stat_ver: 3,
    mknod_ver: 1,
    start: r#"
.text
.set noreorder
.globl __start
.globl _start
__start:
_start:
    bal 1f
    nop
1:  .cpload $31
    lw $4, %got(main)($gp)
    lw $5, 0($sp)
    addiu $6, $sp, 4
    INIT_LOAD
    addiu $sp, $sp, -32
    sw $zero, 16($sp)
    sw $2, 20($sp)
    sw $sp, 24($sp)
    lw $25, %call16(__libc_start_main)($gp)
    jalr $25
    nop
    break
"#,
    init_load: ("lw $7, %got(__libc_csu_init)($gp)", "move $7, $zero"),
    init_lit: ("", ""),
    gcc_s: GCC_S,
    nonshared_asm: &[],
    min_glibc: GlibcVersion::new(2, 17, 0),
};
const MIPS64: GnuArch = GnuArch {
    rust: &["mips64-unknown-linux-gnuabi64"],
    abilists: "mips64-linux-gnuabi64",
    ldso: "/lib64/ld.so.1",
    ptr64: true,
    start: r#"
.text
.set noreorder
.globl __start
.globl _start
__start:
_start:
    bal 1f
    nop
1:  lui $gp, %hi(%neg(%gp_rel(1b)))
    daddu $gp, $gp, $31
    daddiu $gp, $gp, %lo(%neg(%gp_rel(1b)))
    ld $4, %got_disp(main)($gp)
    ld $5, 0($sp)
    daddiu $6, $sp, 8
    INIT_LOAD
    move $8, $zero
    move $9, $2
    move $10, $sp
    ld $25, %call16(__libc_start_main)($gp)
    jalr $25
    nop
    break
"#,
    init_load: ("ld $7, %got_disp(__libc_csu_init)($gp)", "move $7, $zero"),
    ..MIPS
};
const MIPS_R6: GnuArch = GnuArch {
    rust: &["mipsisa32r6-unknown-linux-gnu"],
    ldso: "/lib/ld-linux-mipsn8.so.1",
    min_glibc: GlibcVersion::new(2, 23, 0),
    ..MIPS
};
const MIPS64_R6: GnuArch = GnuArch {
    rust: &["mipsisa64r6-unknown-linux-gnuabi64"],
    ldso: "/lib64/ld-linux-mipsn8.so.1",
    min_glibc: GlibcVersion::new(2, 23, 0),
    ..MIPS64
};
const X86_64: GnuArch = GnuArch {
    rust: &["x86_64-unknown-linux-gnu"],
    abilists: "x86_64-linux-gnu",
    ldso: "/lib64/ld-linux-x86-64.so.2",
    ptr64: true,
    stat_ver: 1,
    mknod_ver: 0,
    start: X86_64_START,
    init_load: ("lea __libc_csu_init(%rip), %rcx", "xor %ecx, %ecx"),
    init_lit: ("", ""),
    gcc_s: GCC_S,
    nonshared_asm: &[],
    min_glibc: GlibcVersion::new(2, 17, 0),
};
const AARCH64: GnuArch = GnuArch {
    rust: &["aarch64-unknown-linux-gnu"],
    abilists: "aarch64-linux-gnu",
    ldso: "/lib/ld-linux-aarch64.so.1",
    ptr64: true,
    stat_ver: 0,
    mknod_ver: 0,
    start: AARCH64_START,
    init_load: (
        "adrp x3, __libc_csu_init\n    add x3, x3, :lo12:__libc_csu_init",
        "mov x3, #0",
    ),
    init_lit: ("", ""),
    gcc_s: GCC_S,
    nonshared_asm: &[],
    min_glibc: GlibcVersion::new(2, 17, 0),
};

pub(crate) const GNU_ARCHES: &[GnuArch] = &[
    X86_64,
    GnuArch {
        rust: &["x86_64-unknown-linux-gnux32"],
        abilists: "x86_64-linux-gnux32",
        ldso: "/libx32/ld-linux-x32.so.2",
        ptr64: false,
        start: r#"
.att_syntax prefix
.text
.globl _start
_start:
    xor %ebp, %ebp
    mov %edx, %r9d
    mov (%rsp), %esi
    lea 4(%rsp), %edx
    and $-16, %rsp
    push %rax
    push %rsp
    xor %r8d, %r8d
    INIT_LOAD
    mov main@GOTPCREL(%rip), %edi
    call *__libc_start_main@GOTPCREL(%rip)
    hlt
"#,
        ..X86_64
    },
    AARCH64,
    GnuArch {
        rust: &["aarch64_be-unknown-linux-gnu"],
        abilists: "aarch64_be-linux-gnu",
        ldso: "/lib/ld-linux-aarch64_be.so.1",
        ..AARCH64
    },
    MIPS,
    GnuArch {
        rust: &["mipsel-unknown-linux-gnu"],
        abilists: "mipsel-linux-gnueabihf",
        ..MIPS
    },
    MIPS64,
    GnuArch {
        rust: &["mips64el-unknown-linux-gnuabi64"],
        abilists: "mips64el-linux-gnuabi64",
        ..MIPS64
    },
    MIPS_R6,
    GnuArch {
        rust: &["mipsisa32r6el-unknown-linux-gnu"],
        abilists: "mipsel-linux-gnueabihf",
        ..MIPS_R6
    },
    MIPS64_R6,
    GnuArch {
        rust: &["mipsisa64r6el-unknown-linux-gnuabi64"],
        abilists: "mips64el-linux-gnuabi64",
        ..MIPS64_R6
    },
    GnuArch {
        rust: &["riscv32gc-unknown-linux-gnu"],
        abilists: "riscv32-linux-gnu",
        ldso: "/lib/ld-linux-riscv32-ilp32d.so.1",
        ptr64: false,
        min_glibc: GlibcVersion::new(2, 33, 0),
        start: r#"
.text
.globl _start
_start:
.option push
.option norelax
    lla gp, __global_pointer$
.option pop
    mv a5, a0
    lga a0, main
    lw a1, 0(sp)
    addi a2, sp, 4
    andi sp, sp, -16
    INIT_LOAD
    li a4, 0
    mv a6, sp
    call __libc_start_main@plt
    ebreak
"#,
        ..RISCV64GC
    },
    GnuArch {
        rust: &[
            "armv7-unknown-linux-gnueabihf",
            "arm-unknown-linux-gnueabihf",
            "thumbv7neon-unknown-linux-gnueabihf",
        ],
        abilists: "arm-linux-gnueabihf",
        ldso: "/lib/ld-linux-armhf.so.3",
        ptr64: false,
        stat_ver: 3,
        mknod_ver: 1,
        start: ARM_START,
        init_load: ARM_INIT_LOAD,
        init_lit: ARM_INIT_LIT,
        gcc_s: GCC_S_ARM,
        nonshared_asm: ARM_NONSHARED,
        min_glibc: GlibcVersion::new(2, 17, 0),
    },
    GnuArch {
        rust: &["armv7-unknown-linux-gnueabi", "arm-unknown-linux-gnueabi"],
        abilists: "arm-linux-gnueabi",
        ldso: "/lib/ld-linux.so.3",
        ptr64: false,
        stat_ver: 3,
        mknod_ver: 1,
        start: ARM_START,
        init_load: ARM_INIT_LOAD,
        init_lit: ARM_INIT_LIT,
        gcc_s: GCC_S_ARM,
        nonshared_asm: ARM_NONSHARED,
        min_glibc: GlibcVersion::new(2, 17, 0),
    },
    GnuArch {
        rust: &["armv5te-unknown-linux-gnueabi"],
        abilists: "arm-linux-gnueabi",
        ldso: "/lib/ld-linux.so.3",
        ptr64: false,
        stat_ver: 3,
        mknod_ver: 1,
        start: ARM_START,
        init_load: ARM_INIT_LOAD,
        init_lit: ARM_INIT_LIT,
        gcc_s: GCC_S_ARM,
        nonshared_asm: ARMV5_NONSHARED,
        min_glibc: GlibcVersion::new(2, 17, 0),
    },
    GnuArch {
        rust: &["i686-unknown-linux-gnu", "i586-unknown-linux-gnu"],
        abilists: "x86-linux-gnu",
        ldso: "/lib/ld-linux.so.2",
        ptr64: false,
        stat_ver: 3,
        mknod_ver: 1,
        start: I686_START,
        init_load: (
            "leal __libc_csu_init@GOTOFF(%ebx), %eax\n    pushl %eax",
            "pushl $0",
        ),
        init_lit: ("", ""),
        gcc_s: GCC_S,
        nonshared_asm: &[],
        min_glibc: GlibcVersion::new(2, 17, 0),
    },
    GnuArch {
        rust: &["powerpc-unknown-linux-gnu"],
        abilists: "powerpc-linux-gnueabihf",
        ldso: "/lib/ld.so.1",
        ptr64: false,
        stat_ver: 3,
        mknod_ver: 1,
        start: PPC_START,
        init_load: ("", ""),
        init_lit: (".long __libc_csu_init", ".long 0"),
        gcc_s: GCC_S,
        nonshared_asm: &[],
        min_glibc: GlibcVersion::new(2, 17, 0),
    },
    GnuArch {
        rust: &["powerpc64le-unknown-linux-gnu"],
        abilists: "powerpc64le-linux-gnu",
        ldso: "/lib64/ld64.so.2",
        ptr64: true,
        stat_ver: 1,
        mknod_ver: 1,
        start: PPC64LE_START,
        init_load: ("", ""),
        init_lit: (".quad __libc_csu_init", ".quad 0"),
        gcc_s: GCC_S,
        nonshared_asm: &[],
        min_glibc: GlibcVersion::new(2, 17, 0),
    },
    GnuArch {
        rust: &["s390x-unknown-linux-gnu"],
        abilists: "s390x-linux-gnu",
        ldso: "/lib/ld64.so.1",
        ptr64: true,
        stat_ver: 1,
        mknod_ver: 0,
        start: S390X_START,
        init_load: ("larl %r5, __libc_csu_init", "lghi %r5, 0"),
        init_lit: ("", ""),
        gcc_s: GCC_S,
        nonshared_asm: &[],
        min_glibc: GlibcVersion::new(2, 17, 0),
    },
    RISCV64GC,
    GnuArch {
        rust: &["riscv64a23-unknown-linux-gnu"],
        min_glibc: GlibcVersion::new(2, 39, 0),
        ..RISCV64GC
    },
    GnuArch {
        rust: &["loongarch64-unknown-linux-gnu"],
        abilists: "loongarch64-linux-gnu",
        ldso: "/lib64/ld-linux-loongarch-lp64d.so.1",
        ptr64: true,
        stat_ver: 0,
        mknod_ver: 0,
        start: LOONGARCH64_START,
        init_load: ("", ""),
        init_lit: ("", ""),
        gcc_s: GCC_S,
        nonshared_asm: &[],
        min_glibc: GlibcVersion::new(2, 36, 0),
    },
];

/// A macOS deployment version, with the same field widths as Mach-O.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MacosVersion(pub u16, pub u8, pub u8);

impl MacosVersion {
    fn floor(arch: &str) -> Self {
        match arch {
            "aarch64" | "universal2" => Self(11, 0, 0),
            _ => Self(10, 12, 0),
        }
    }
}

impl fmt::Display for MacosVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.0, self.1)?;
        if self.2 != 0 {
            write!(f, ".{}", self.2)?;
        }
        Ok(())
    }
}

impl FromStr for MacosVersion {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let bad = || format!("invalid macOS version `{s}`, expected major.minor[.patch]");
        let mut parts = s.split('.');
        let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
            bail!(bad());
        };
        let patch = parts.next().unwrap_or("0");
        if parts.next().is_some() || !s.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
            bail!(bad());
        }
        Ok(Self(
            major.parse().with_context(bad)?,
            minor.parse().with_context(bad)?,
            patch.parse().with_context(bad)?,
        ))
    }
}

/// A target as given to `--target`: a Rust triple with an optional version.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Target {
    /// The Rust target triple, without the version suffix.
    pub triple: String,
    pub libc: Libc,
    /// Explicit deployment pin only. Unsuffixed builds inherit the environment.
    pub macos_version: Option<MacosVersion>,
}

impl Target {
    /// Concrete mappings, independent of the installed Rust toolchain. The
    /// parser also accepts experimental triples by family suffix.
    pub fn supported_triples() -> impl Iterator<Item = &'static str> {
        GNU_ARCHES
            .iter()
            .flat_map(|a| a.rust.iter().copied())
            .chain(crate::android::TRIPLES)
            .chain([
                "x86_64-unknown-linux-musl",
                "aarch64-unknown-linux-musl",
                "aarch64_be-unknown-linux-musl",
                "arm-unknown-linux-musleabi",
                "armv5te-unknown-linux-musleabi",
                "armv7-unknown-linux-musleabi",
                "i586-unknown-linux-musl",
                "mips-unknown-linux-musl",
                "mipsel-unknown-linux-musl",
                "mips64-openwrt-linux-musl",
                "mips64-unknown-linux-muslabi64",
                "mips64el-unknown-linux-muslabi64",
                "riscv32gc-unknown-linux-musl",
                "s390x-unknown-linux-musl",
                "i686-unknown-linux-musl",
                "powerpc64le-unknown-linux-musl",
                "powerpc64-unknown-linux-musl",
                "riscv64gc-unknown-linux-musl",
                "loongarch64-unknown-linux-musl",
                "arm-unknown-linux-musleabihf",
                "armv7-unknown-linux-musleabihf",
                "aarch64-apple-darwin",
                "x86_64-apple-darwin",
                "x86_64-pc-windows-gnu",
                "i686-pc-windows-gnu",
                "x86_64-pc-windows-gnullvm",
                "aarch64-pc-windows-gnullvm",
                "x86_64-pc-windows-msvc",
                "aarch64-pc-windows-msvc",
                "i686-pc-windows-msvc",
                "x86_64-unknown-freebsd",
                "aarch64-unknown-freebsd",
                "i686-unknown-freebsd",
                "x86_64-unknown-netbsd",
                "x86_64-unknown-illumos",
                "x86_64-pc-solaris",
                "wasm32-wasip1",
                "wasm32-wasip2",
                "wasm32-wasip1-threads",
            ])
    }

    /// Parse `<triple>[.<version>]`. Without a suffix, glibc targets use
    /// the oldest version Rust supports on that architecture.
    pub fn parse(spec: &str) -> Result<Self> {
        let (triple, version) = match spec.split_once('.') {
            Some((t, v)) => (t, Some(v)),
            None => (spec, None),
        };
        let mut macos_version = None;
        let libc = if let Some(os) = Bsd::from_triple(triple) {
            let (major, minor) = match version {
                Some(v) => {
                    let (a, b) = v.split_once('.').unwrap_or((v, "0"));
                    let bad = || format!("invalid OS version in `{spec}`");
                    (a.parse().with_context(bad)?, b.parse().with_context(bad)?)
                }
                None => os.default_version(),
            };
            if os == Bsd::OpenBsd {
                bail!(
                    "`{spec}` is not supported yet: rustup ships no standard library for it, and its unwinder links libc++abi"
                );
            }
            Libc::Bsd(os, major, minor)
        } else if triple.contains("-linux-gnu") {
            let arch = gnu_arch(triple)?;
            let v = match version {
                Some(v) => v.parse()?,
                None => arch.min_glibc,
            };
            Libc::Glibc(v)
        } else if triple.ends_with("-apple-darwin") {
            macos_version = version.map(str::parse).transpose()?;
            let floor = MacosVersion::floor(triple.split('-').next().unwrap());
            if macos_version.is_some_and(|v| v < floor) {
                bail!("`{spec}`: {triple} requires macOS {floor} or newer");
            }
            Libc::Darwin
        } else if crate::android::TRIPLES.contains(&triple) {
            let api = version
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse().ok())
                .filter(|&api| api >= 21)
                .with_context(|| format!("`{spec}` requires an explicit Android minSdk of at least 21, e.g. `{triple}.21`"))?;
            Libc::Android(api)
        } else if version.is_some() {
            bail!(
                "`{spec}`: only *-linux-gnu, *-apple-darwin, Android and BSD targets take a version suffix"
            );
        } else if triple.contains("-linux-musl") {
            Libc::Musl
        } else if triple.ends_with("-pc-windows-gnu") || triple.ends_with("-pc-windows-gnullvm") {
            if triple == "aarch64-pc-windows-gnu" {
                bail!(
                    "`{triple}` is not a Rust target; use `aarch64-pc-windows-gnullvm` or `aarch64-pc-windows-msvc`"
                );
            }
            Libc::Mingw
        } else if triple.ends_with("-pc-windows-msvc") {
            Libc::Msvc
        } else if triple.starts_with("wasm32-wasip") {
            Libc::Wasi
        } else if triple == "x86_64-unknown-illumos" {
            Libc::Solarish(Solarish::Illumos)
        } else if triple == "x86_64-pc-solaris" {
            Libc::Solarish(Solarish::Solaris)
        } else if triple == "sparcv9-sun-solaris" {
            bail!(
                "`{spec}` is not supported: illumos, whose libraries Solaris targets link against, has no SPARC sysroot"
            );
        } else {
            bail!(
                "unsupported target `{spec}`: cargo-portable handles *-linux-gnu[.version], *-linux-musl*, Android.minSdk, *-apple-darwin, *-pc-windows-{{gnu,gnullvm,msvc}}, wasm32-wasip*, *-unknown-{{freebsd,netbsd}}[.version], x86_64-unknown-illumos and x86_64-pc-solaris"
            );
        };
        Ok(Self {
            triple: triple.to_string(),
            libc,
            macos_version,
        })
    }

    pub fn arch(&self) -> &str {
        self.triple.split('-').next().unwrap()
    }

    pub fn glibc(&self) -> Option<GlibcVersion> {
        match self.libc {
            Libc::Glibc(v) => Some(v),
            _ => None,
        }
    }

    pub(crate) fn gnu_arch(&self) -> Result<&'static GnuArch> {
        gnu_arch(&self.triple)
    }

    /// The triple clang should compile for.
    pub fn clang_triple(&self) -> String {
        match self.libc {
            Libc::Android(api) => format!("{}{api}", self.triple.replacen("armv7-", "armv7a-", 1)),
            Libc::Darwin => {
                let arch = if self.arch() == "aarch64" {
                    "arm64"
                } else {
                    self.arch()
                };
                format!("{arch}-apple-macosx{}", self.macos_deployment_target())
            }
            Libc::Mingw => format!("{}-w64-windows-gnu", self.arch()),
            // The OS release sets __FreeBSD__ and the like.
            Libc::Bsd(_, major, minor) => format!(
                "{}{major}.{minor}",
                self.triple.replacen("riscv64gc-", "riscv64-", 1)
            ),
            // LLVM knows illumos as Solaris; Solaris 11 is SunOS 5.11.
            Libc::Solarish(_) => format!("{}-pc-solaris2.11", self.arch()),
            // Clang selects the RISC-V profile with -march.
            _ if self.arch() == "riscv32gc" => self.triple.replacen("riscv32gc-", "riscv32-", 1),
            _ if self.arch().starts_with("mipsisa") => {
                self.triple.replace("isa32r6", "").replace("isa64r6", "64")
            }
            _ if matches!(self.arch(), "riscv64gc" | "riscv64a23") => {
                self.triple.replacen(self.arch(), "riscv64", 1)
            }
            _ => self.triple.clone(),
        }
    }

    /// The explicit pin, `MACOSX_DEPLOYMENT_TARGET`, or rustc's arch default.
    pub fn macos_deployment_target(&self) -> String {
        if let Some(v) = self.macos_version {
            return v.to_string();
        }
        std::env::var("MACOSX_DEPLOYMENT_TARGET")
            .unwrap_or_else(|_| MacosVersion::floor(self.arch()).to_string())
    }

    /// The spec string without defaults filled in, used for directory names.
    pub fn spec(&self) -> String {
        if let Some(v) = self.macos_version {
            return format!("{}.{v}", self.triple);
        }
        match self.libc {
            Libc::Android(api) => format!("{}.{api}", self.triple),
            Libc::Glibc(v) => format!("{}.{v}", self.triple),
            Libc::Bsd(_, major, 0) => format!("{}.{major}", self.triple),
            Libc::Bsd(_, major, minor) => format!("{}.{major}.{minor}", self.triple),
            _ => self.triple.clone(),
        }
    }

    /// The BSD the target runs on.
    pub fn bsd(&self) -> Option<Bsd> {
        match self.libc {
            Libc::Bsd(os, ..) => Some(os),
            _ => None,
        }
    }

    /// The oldest release of the target's BSD its binaries run on.
    pub fn bsd_version(&self) -> Option<(u8, u8)> {
        match self.libc {
            Libc::Bsd(_, major, minor) => Some((major, minor)),
            _ => None,
        }
    }

    /// Whether the target is a `*-windows-gnullvm` one, which links the UCRT
    /// and libunwind as llvm-mingw does, rather than msvcrt and libgcc.
    pub fn is_gnullvm(&self) -> bool {
        self.triple.ends_with("-windows-gnullvm")
    }

    /// Whether the target is `wasm32-wasip1-threads`, which enables WASI
    /// threads, WebAssembly atomics, and shared memory.
    pub fn is_wasi_threads(&self) -> bool {
        self.triple == "wasm32-wasip1-threads"
    }

    /// The part of the header pack with the target's C headers. MSVC
    /// targets have none: their headers come with the MSVC SDK.
    pub fn pack_part(&self) -> &'static str {
        match self.libc {
            Libc::Android(_) => "android",
            Libc::Msvc => "msvc",
            Libc::Glibc(_) | Libc::Musl => "linux",
            Libc::Darwin => "darwin",
            Libc::Mingw => "windows",
            Libc::Wasi => "wasi",
            Libc::Bsd(Bsd::FreeBsd, ..) => "freebsd",
            Libc::Bsd(Bsd::NetBsd, ..) => "netbsd",
            Libc::Bsd(Bsd::OpenBsd, ..) => "openbsd",
            Libc::Solarish(_) => "illumos",
        }
    }

    /// Whether the target is an ELF platform linked with `rust-lld -flavor gnu`.
    pub fn is_elf(&self) -> bool {
        matches!(
            self.libc,
            Libc::Glibc(_) | Libc::Musl | Libc::Bsd(..) | Libc::Solarish(_)
        )
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.spec())
    }
}

fn gnu_arch(triple: &str) -> Result<&'static GnuArch> {
    GNU_ARCHES
        .iter()
        .find(|a| a.rust.contains(&triple))
        .with_context(|| {
            let known: Vec<_> = GNU_ARCHES
                .iter()
                .flat_map(|a| a.rust.iter().copied())
                .collect();
            format!(
                "glibc target `{triple}` is not supported yet (supported: {})",
                known.join(", ")
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_requires_an_api_and_preserves_it_in_wrappers() {
        for triple in crate::android::TRIPLES {
            for suffix in ["", ".", ".20", ".21.0", ".+21", ".Q"] {
                assert!(Target::parse(&format!("{triple}{suffix}")).is_err());
            }
            let t = Target::parse(&format!("{triple}.29")).unwrap();
            assert_eq!(t.triple, triple);
            assert_eq!(t.libc, Libc::Android(29));
            assert_eq!(Target::parse(&t.spec()).unwrap(), t);
        }
        assert!(Target::parse("riscv64-linux-android.35").is_err());
    }

    #[test]
    fn macos_deployment_suffix() {
        let t = Target::parse("aarch64-apple-darwin.13.0.1").unwrap();
        assert_eq!(t.triple, "aarch64-apple-darwin");
        assert_eq!(t.clang_triple(), "arm64-apple-macosx13.0.1");
        assert_eq!(Target::parse(&t.spec()).unwrap(), t);
        assert!(Target::parse("x86_64-apple-darwin.10.12").is_ok());
        for bad in ["", "13", "13.", "13.a", "13.256", "13.1.2.3", "10.15"] {
            assert!(Target::parse(&format!("aarch64-apple-darwin.{bad}")).is_err());
        }
    }

    #[test]
    fn parses_specs() {
        let t = Target::parse("aarch64-unknown-linux-gnu.2.17").unwrap();
        assert_eq!(t.triple, "aarch64-unknown-linux-gnu");
        assert_eq!(t.glibc(), Some(GlibcVersion::new(2, 17, 0)));
        let t = Target::parse("x86_64-unknown-linux-gnu.2.2.5").unwrap();
        assert_eq!(t.glibc(), Some(GlibcVersion::new(2, 2, 5)));
        assert_eq!(t.spec(), "x86_64-unknown-linux-gnu.2.2.5");
        let t = Target::parse("armv7-unknown-linux-gnueabihf").unwrap();
        assert_eq!(t.glibc(), Some(GlibcVersion::new(2, 17, 0)));
        assert_eq!(
            Target::parse("aarch64-apple-darwin").unwrap().libc,
            Libc::Darwin
        );
        assert!(Target::parse("aarch64-apple-darwin.2.17").is_err());
        assert!(Target::parse("x86_64-unknown-linux-gnu.2").is_err());
        let msvc = Target::parse("aarch64-pc-windows-msvc").unwrap();
        assert_eq!(msvc.libc, Libc::Msvc);
        assert_eq!(msvc.clang_triple(), "aarch64-pc-windows-msvc");
        assert!(Target::parse("x86_64-pc-windows-msvc.10").is_err());
        let err = Target::parse("aarch64-pc-windows-gnu")
            .unwrap_err()
            .to_string();
        assert!(err.contains("aarch64-pc-windows-gnullvm"));
        assert!(err.contains("aarch64-pc-windows-msvc"));
        let t = Target::parse("x86_64-unknown-freebsd").unwrap();
        assert_eq!(t.bsd_version(), Some((14, 0)));
        assert_eq!(t.clang_triple(), "x86_64-unknown-freebsd14.0");
        let t = Target::parse("x86_64-unknown-netbsd.11").unwrap();
        assert_eq!(
            (t.bsd(), t.spec().as_str()),
            (Some(Bsd::NetBsd), "x86_64-unknown-netbsd.11")
        );

        let illumos = Target::parse("x86_64-unknown-illumos").unwrap();
        assert_eq!(illumos.libc, Libc::Solarish(Solarish::Illumos));
        assert_eq!(illumos.clang_triple(), "x86_64-pc-solaris2.11");
        assert_eq!(illumos.pack_part(), "illumos");
        assert!(illumos.is_elf());
        let solaris = Target::parse("x86_64-pc-solaris").unwrap();
        assert_eq!(solaris.libc, Libc::Solarish(Solarish::Solaris));
        assert_eq!(solaris.clang_triple(), "x86_64-pc-solaris2.11");
        assert!(Target::parse("x86_64-pc-solaris.11").is_err());
        assert!(Target::parse("sparcv9-sun-solaris").is_err());

        let wasip1 = Target::parse("wasm32-wasip1").unwrap();
        assert_eq!(wasip1.libc, Libc::Wasi);
        assert!(!wasip1.is_wasi_threads());
        assert_eq!(wasip1.clang_triple(), "wasm32-wasip1");
        assert_eq!(wasip1.pack_part(), "wasi");
        assert!(!wasip1.is_elf());

        let wasip2 = Target::parse("wasm32-wasip2").unwrap();
        assert_eq!(wasip2.libc, Libc::Wasi);
        assert!(!wasip2.is_wasi_threads());
        assert_eq!(wasip2.clang_triple(), "wasm32-wasip2");

        let threads = Target::parse("wasm32-wasip1-threads").unwrap();
        assert_eq!(threads.libc, Libc::Wasi);
        assert!(threads.is_wasi_threads());
        assert_eq!(threads.triple, "wasm32-wasip1-threads");
        assert_eq!(threads.spec(), "wasm32-wasip1-threads");
        assert_eq!(threads.clang_triple(), "wasm32-wasip1-threads");
        assert_eq!(threads.pack_part(), "wasi");
        assert!(!threads.is_elf());
        assert!(Target::parse("wasm32-wasip1-threads.1").is_err());
    }
}
