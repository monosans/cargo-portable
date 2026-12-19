//! The cache directory. Each entry is built in a temporary directory under a
//! file lock and renamed into place, so concurrent builds (cargo runs many
//! linkers and build scripts at once) never see a half-written entry.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

const RECEIPT: &str = ".cargo-portable-v1";

/// `$CARGO_PORTABLE_CACHE_DIR`, or the platform cache dir + `cargo-portable`.
pub fn root() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("CARGO_PORTABLE_CACHE_DIR") {
        ensure!(!dir.is_empty(), "CARGO_PORTABLE_CACHE_DIR is empty");
        return Ok(std::path::absolute(dir)?);
    }
    Ok(dirs::cache_dir()
        .context("cannot determine the cache directory; set CARGO_PORTABLE_CACHE_DIR")?
        .join("cargo-portable"))
}

/// Return `root/<key>`, calling `build` to create it if it does not exist.
pub fn entry(key: &str, build: impl FnOnce(&Path) -> Result<()>) -> Result<PathBuf> {
    checked_entry(&root()?, key, |_| Ok(()), build)
}

/// Recheck an incomplete entry under the publication lock before rebuilding it.
pub(crate) fn checked_entry(
    root: &Path,
    key: &str,
    check: impl Fn(&Path) -> Result<()>,
    build: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let dir = root.join(key);
    if dir.is_dir() && check(&dir).is_ok() {
        return Ok(dir);
    }
    fs::create_dir_all(dir.parent().unwrap())?;
    let lock_path = sibling(&dir, ".lock");
    let lock = File::create(&lock_path)
        .with_context(|| format!("failed to create {}", lock_path.display()))?;
    lock.lock()?;
    if dir.is_dir() {
        let Err(reason) = check(&dir) else {
            return Ok(dir);
        };
        // The cache override may be shared. Never delete an unowned directory.
        let receipt = dir.join(RECEIPT);
        ensure!(
            root.symlink_metadata()?.is_dir()
                && dir.parent().unwrap().symlink_metadata()?.is_dir()
                && dir.symlink_metadata()?.is_dir()
                && receipt.symlink_metadata().is_ok_and(|m| m.is_file())
                && fs::read_to_string(receipt)?
                    .split_once('\n')
                    .is_some_and(|(owner, _)| owner == key),
            "cannot repair unowned cache entry {}: {reason}",
            dir.display()
        );
        fs::remove_dir_all(&dir).with_context(|| format!("cannot repair {key}: {reason}"))?;
    }
    let tmp = sibling(&dir, &format!(".tmp{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let publish = || -> Result<()> {
        build(&tmp)?;
        check(&tmp)?;
        // Cached wrapper sets grow as more targets are requested.
        let digest = if key.starts_with("wrappers/") {
            "mutable".to_string()
        } else {
            fingerprint(&tmp)?
        };
        write!(File::create_new(tmp.join(RECEIPT))?, "{key}\n{digest}")?;
        fs::rename(&tmp, &dir)?;
        Ok(())
    };
    if let Err(e) = publish() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    Ok(dir)
}

/// Hash names, types and contents in directory order, never following links.
fn fingerprint(dir: &Path) -> Result<String> {
    fn visit(dir: &Path, hash: &mut Sha256, buf: &mut [u8]) -> Result<()> {
        let mut files = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        files.sort_by_key(|f| f.file_name());
        for file in files {
            if file.file_name() == RECEIPT {
                continue;
            }
            let path = file.path();
            let kind = file.file_type()?;
            hash.update(file.file_name().as_encoded_bytes());
            hash.update([0]);
            if kind.is_dir() {
                hash.update(b"d");
                visit(&path, hash, buf)?;
                hash.update([0]);
            } else if kind.is_symlink() {
                hash.update(b"l");
                hash.update(fs::read_link(path)?.as_os_str().as_encoded_bytes());
                hash.update([0]);
            } else {
                ensure!(kind.is_file(), "unexpected file {}", path.display());
                hash.update(b"f");
                let mut f = File::open(path)?;
                hash.update(f.metadata()?.len().to_le_bytes());
                loop {
                    let n = f.read(buf)?;
                    if n == 0 {
                        break;
                    }
                    hash.update(&buf[..n]);
                }
            }
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    visit(dir, &mut hash, &mut [0; 32768])?;
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// A published entry with an ownership receipt matching its relative path.
pub struct Entry {
    key: String,
    dir: PathBuf,
    digest: String,
}

impl Entry {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn verify(&self) -> Result<()> {
        if self.key.starts_with("wrappers/") {
            ensure!(self.digest == "mutable", "invalid wrapper receipt");
        } else {
            ensure!(fingerprint(&self.dir)? == self.digest, "SHA-256 mismatch");
        }
        Ok(())
    }

    pub fn remove(&self) -> Result<()> {
        let lock = File::options()
            .write(true)
            .open(sibling(&self.dir, ".lock"))?;
        lock.lock()?;
        ensure!(
            fs::read_to_string(self.dir.join(RECEIPT))? == format!("{}\n{}", self.key, self.digest),
            "cache entry changed: {}",
            self.key
        );
        fs::remove_dir_all(&self.dir)?;
        Ok(())
    }
}

/// Inspect only known namespaces. The override can point at a shared directory;
/// never infer ownership from a directory name, or descend through a symlink.
pub fn entries() -> Result<Vec<Entry>> {
    let root = root()?;
    let mut entries = Vec::new();
    if !root.try_exists()? {
        return Ok(entries);
    }
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "expected a non-symlink cache directory: {}",
        root.display()
    );
    let mut namespaces = vec![
        "clang",
        "data",
        "glibc",
        "musl",
        "freebsd",
        "netbsd",
        "openbsd",
        "illumos",
        "darwin",
        "mingw",
        "windows",
        "msvc",
        "macos-sdk",
        "msvc-sdk",
        "libcxx",
        "libcxx18",
        "libstdcxx",
        "wrappers",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    while let Some(namespace) = namespaces.pop() {
        let parent = root.join(&namespace);
        if !parent.try_exists()? || !parent.symlink_metadata()?.is_dir() {
            continue;
        }
        for item in fs::read_dir(parent)? {
            let item = item?;
            if !item.file_type()?.is_dir() {
                continue;
            }
            let key = format!("{namespace}/{}", item.file_name().to_string_lossy());
            if matches!(key.as_str(), "mingw/dxguid" | "mingw/implib")
                || namespace == "mingw/implib"
            {
                namespaces.push(key);
                continue;
            }
            let receipt = item.path().join(RECEIPT);
            if !receipt.try_exists()? || !receipt.symlink_metadata()?.is_file() {
                continue;
            }
            let text = fs::read_to_string(receipt)?;
            if let Some((owner, digest)) = text.split_once('\n')
                && owner == key
            {
                entries.push(Entry {
                    key,
                    dir: item.path(),
                    digest: digest.to_owned(),
                });
            }
        }
    }
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(entries)
}

/// Missing or unreadable probe metadata is a cache miss, not a build error.
pub fn read_metadata<T: serde::de::DeserializeOwned>(key: &str) -> Option<T> {
    let bytes = fs::read(root().ok()?.join(key).join("metadata.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Replace stale or unreadable metadata only if it still differs under the lock.
pub fn store_metadata(key: &str, value: &impl serde::Serialize) {
    let (Ok(root), Ok(bytes)) = (root(), serde_json::to_vec(value)) else {
        return;
    };
    let _ = checked_entry(
        &root,
        key,
        |dir| {
            ensure!(
                fs::read(dir.join("metadata.json"))? == bytes,
                "stale metadata"
            );
            Ok(())
        },
        |out| Ok(fs::write(out.join("metadata.json"), &bytes)?),
    );
}

/// Even a native launcher named `clang` or `g++` can switch compilers without
/// changing its own identity. Only trust system drivers, not Apple shims.
#[cfg(unix)]
pub fn compiler_id(path: &Path, driver: &str) -> Option<String> {
    let exe = path.canonicalize().ok()?;
    let dir = exe.parent()?.to_str()?;
    let system_llvm = cfg!(target_os = "linux")
        && dir
            .strip_prefix("/usr/lib/llvm-")
            .and_then(|s| s.strip_suffix("/bin"))
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
    if cfg!(target_vendor = "apple") || (dir != "/usr/bin" && !system_llvm) {
        return None;
    }
    let stem = exe.file_stem()?.to_str()?;
    let name = stem
        .rsplit_once('-')
        .filter(|(_, v)| v.parse::<u32>().is_ok())
        .map_or(stem, |(name, _)| name);
    if name != driver && !name.ends_with(&format!("-{driver}")) {
        return None;
    }
    let mut magic = [0; 4];
    File::open(&exe).ok()?.read_exact(&mut magic).ok()?;
    if &magic != b"\x7fELF" {
        return None;
    }
    resolved_file_id(path, &exe)
}

#[cfg(not(unix))]
pub fn compiler_id(_: &Path, _: &str) -> Option<String> {
    None
}

#[cfg(unix)]
pub(crate) fn file_id(path: &Path) -> Option<String> {
    resolved_file_id(path, &path.canonicalize().ok()?)
}

/// Include the link spelling as well as the destination (GCC uses argv[0]).
#[cfg(unix)]
fn resolved_file_id(path: &Path, target: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let path = std::path::absolute(path).ok()?;
    let meta = target.metadata().ok()?;
    let stamp = (
        meta.len(),
        meta.modified().ok()?,
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
    );
    Some(hash(format!("{path:?}:{target:?}:{stamp:?}").as_bytes()))
}

// Without a change stamp, a same-size replacement can preserve mtime.
#[cfg(not(unix))]
pub(crate) fn file_id(_: &Path) -> Option<String> {
    None
}

/// A short hex digest of `data`.
pub fn hash(data: &[u8]) -> String {
    hash_parts([data])
}

pub(crate) fn hash_parts<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part);
    }
    digest
        .finalize()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `dir` with `suffix` appended (keys contain dots, so no `with_extension`).
fn sibling(dir: &Path, suffix: &str) -> PathBuf {
    let mut s = dir.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}
