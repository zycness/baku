//! script.run's fs: text files under the run's root (read and write) and its module paths
//! (read only). A path is relative to the base, or absolute inside it (the paths commands
//! return are absolute); anything outside, '..' above a base and symlinks (a Windows junction
//! too) leading out are refused, as for imports, and so are the Windows forms that are no file
//! under the base at all: a device name and an NTFS alternate data stream. Text only (UTF-8),
//! each file at most config.script_max_source_bytes; writes go to a temporary file renamed over
//! the target.
//!
//! Names are names: [`Roots::list`], [`Roots::exists`] and [`Roots::stat`] see every file, a
//! .blend included; only reading and writing are text, and the read error says so and names
//! session.open.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Where a run's fs may read and write.
#[derive(Clone, Debug, Default)]
pub struct Roots {
    /// The production root: read and write.
    pub root: Option<PathBuf>,
    /// Module paths: read only.
    pub modules: Vec<PathBuf>,
    pub max_bytes: u64,
}

impl Roots {
    /// The root from script.run's root param: an existing directory, canonicalised.
    pub fn root_param(path: &str) -> Result<PathBuf, String> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err(format!(
                "root '{}' must be an absolute path",
                path.display()
            ));
        }
        let canonical =
            std::fs::canonicalize(path).map_err(|e| format!("root '{}': {e}", path.display()))?;
        if !canonical.is_dir() {
            return Err(format!("root '{}' is not a directory", path.display()));
        }
        Ok(canonical)
    }

    /// The bases named for an error message: "the root /work" or "the root and module paths".
    fn bases_text(&self, write: bool) -> String {
        match (&self.root, write || self.modules.is_empty()) {
            (Some(root), true) => format!("the root {}", root.display()),
            (Some(root), false) => format!("the root {} and the module paths", root.display()),
            (None, _) => "the module paths".to_string(),
        }
    }

    fn bases(&self, write: bool) -> Vec<&PathBuf> {
        let mut bases: Vec<&PathBuf> = self.root.iter().collect();
        if !write {
            bases.extend(self.modules.iter());
        }
        bases
    }

    /// The file a path names: under the root, else (reading) the first module path holding it.
    /// A relative path is taken under each base; an absolute path must already be inside one.
    /// Checks the result stays under that base, symlinks resolved.
    pub fn resolve(&self, op: &str, path: &str, write: bool) -> Result<PathBuf, String> {
        let bases = self.bases(write);
        if bases.is_empty() {
            return Err(if write {
                format!(
                    "fs.{op} '{path}': no root was given, so fs writes nowhere; pass script.run root (the directory fs writes under; a relative path resolves under it)"
                )
            } else {
                format!(
                    "fs.{op} '{path}': no root or module paths; pass script.run root or module_paths"
                )
            });
        }
        let raw = Path::new(path);
        // An absolute path inside a base names the same file as the relative path under it, so
        // a path a command returned can be passed straight back.
        let (bases, rel) = if raw.is_absolute() || path.starts_with('/') || path.starts_with('\\') {
            let real = resolved_prefix(raw);
            match bases.iter().find_map(|base| {
                real.strip_prefix(base)
                    .ok()
                    .map(|rel| (*base, rel.to_owned()))
            }) {
                Some((base, rel)) => (vec![base], rel),
                None => {
                    return Err(format!(
                        "fs.{op} '{path}': outside {} and refused; fs {} only under {}: a relative path resolves under it, an absolute one must be inside it (to write elsewhere, pass that directory as script.run root)",
                        self.bases_text(write),
                        if write { "writes" } else { "reads" },
                        self.bases_text(write)
                    ));
                }
            }
        } else {
            (bases, raw.to_owned())
        };
        let mut parts = PathBuf::new();
        for component in rel.components() {
            match component {
                Component::Normal(part) => {
                    refuse_windows_name(op, path, part)?;
                    parts.push(part)
                }
                Component::CurDir => {}
                Component::ParentDir if parts.pop() => {}
                _ => {
                    return Err(format!(
                        "fs.{op} '{path}' leaves {} and is refused",
                        self.bases_text(write)
                    ));
                }
            }
        }
        let mut first = None;
        for base in bases {
            let full = base.join(&parts);
            confined(op, path, base, &full, self.root.as_ref() == Some(base))?;
            if full.exists() {
                return Ok(full);
            }
            first.get_or_insert(full);
        }
        Ok(first.expect("a base"))
    }

    pub fn read(&self, path: &str) -> Result<String, String> {
        let full = self.resolve("read", path, false)?;
        let meta = std::fs::metadata(&full).map_err(|e| format!("fs.read '{path}': {e}"))?;
        if !meta.is_file() {
            return Err(format!("fs.read '{path}' is not a file"));
        }
        if meta.len() > self.max_bytes {
            return Err(format!(
                "fs.read '{path}' is {} bytes, over config.script_max_source_bytes ({})",
                meta.len(),
                self.max_bytes
            ));
        }
        let bytes = std::fs::read(&full).map_err(|e| format!("fs.read '{path}': {e}"))?;
        String::from_utf8(bytes).map_err(|_| {
            format!(
                "fs.read '{path}' is not UTF-8 text: fs reads and writes text files only. Open a                  .blend with session.open; fs.list and fs.exists work for any file."
            )
        })
    }

    /// Write text atomically (a temporary file renamed over the target), creating parent
    /// directories. Returns the file's absolute path.
    pub fn write(&self, path: &str, text: &str) -> Result<PathBuf, String> {
        if text.len() as u64 > self.max_bytes {
            return Err(format!(
                "fs.write '{path}': {} bytes, over config.script_max_source_bytes ({})",
                text.len(),
                self.max_bytes
            ));
        }
        let full = self.resolve("write", path, true)?;
        if full.is_dir() {
            return Err(format!("fs.write '{path}' is a directory"));
        }
        let dir = full
            .parent()
            .ok_or_else(|| format!("fs.write '{path}': no file name"))?;
        std::fs::create_dir_all(dir).map_err(|e| format!("fs.write '{path}': {e}"))?;
        // A directory created through a symlink would have escaped: check again.
        let root = self.root.as_ref().expect("resolve checked the root");
        confined("write", path, root, &full, true)?;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let name = full.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = dir.join(format!(
            ".{name}.{}-{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let written = std::fs::write(&tmp, text)
            .and_then(|()| ba_protocol::platform::replace_file(&tmp, &full));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("fs.write '{path}': {e}"));
        }
        Ok(full)
    }

    /// Entries of a directory, sorted, directories ending in '/'.
    pub fn list(&self, path: &str) -> Result<Vec<String>, String> {
        let full = self.resolve("list", path, false)?;
        let entries = std::fs::read_dir(&full).map_err(|e| format!("fs.list '{path}': {e}"))?;
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.path().is_dir() {
                    format!("{name}/")
                } else {
                    name
                }
            })
            .collect();
        names.sort();
        Ok(names)
    }

    pub fn exists(&self, path: &str) -> Result<bool, String> {
        Ok(self.resolve("exists", path, false)?.exists())
    }

    /// What a path is, for any file (a .blend included): its absolute path, kind ("file" or
    /// "dir"), bytes (null for a directory) and modification time in epoch seconds.
    pub fn stat(&self, path: &str) -> Result<serde_json::Value, String> {
        let full = self.resolve("stat", path, false)?;
        let meta = std::fs::metadata(&full).map_err(|e| format!("fs.stat '{path}': {e}"))?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|since| (since.as_secs_f64() * 1000.0).round() / 1000.0);
        Ok(serde_json::json!({
            "path": full.to_string_lossy(),
            "kind": if meta.is_dir() { "dir" } else { "file" },
            "bytes": if meta.is_dir() { serde_json::Value::Null } else { serde_json::json!(meta.len()) },
            "modified_at": modified,
        }))
    }
}

/// `path` with its existing leading part canonicalised, so a path through a symlinked
/// directory (/tmp -> /private/tmp) still matches a canonical base.
fn resolved_prefix(path: &Path) -> PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(current) {
            let mut out = real;
            out.extend(rest.iter().rev());
            return out;
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                current = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

/// Windows opens a device (`CON`, `NUL`, `COM1`) wherever its name appears in a path, and a
/// name with ':' writes an alternate data stream beside the file: neither is a text file under
/// the base, so both are refused.
#[cfg(windows)]
fn refuse_windows_name(op: &str, path: &str, part: &std::ffi::OsStr) -> Result<(), String> {
    let name = part.to_string_lossy();
    if name.contains(':') {
        return Err(format!(
            "fs.{op} '{path}': ':' in a file name names an NTFS alternate data stream, not a text file, and is refused"
        ));
    }
    let stem = name
        .trim_end_matches([' ', '.'])
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let numbered = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(stem.as_bytes()[3], b'1'..=b'9');
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered {
        return Err(format!(
            "fs.{op} '{path}' names the Windows device '{stem}' and is refused; fs reads and writes text files only"
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn refuse_windows_name(_op: &str, _path: &str, _part: &std::ffi::OsStr) -> Result<(), String> {
    Ok(())
}

/// full (lexically under base) must also be under base once its existing part is resolved,
/// so a symlink inside base cannot lead out.
fn confined(op: &str, path: &str, base: &Path, full: &Path, root: bool) -> Result<(), String> {
    let mut existing = full;
    while !existing.exists() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let resolved = std::fs::canonicalize(existing).map_err(|e| format!("fs.{op} '{path}': {e}"))?;
    if resolved.starts_with(base) {
        Ok(())
    } else {
        Err(format!(
            "fs.{op} '{path}' resolves through a symlink outside the {} {} and is refused",
            if root { "root" } else { "module path" },
            base.display()
        ))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_names_refuse_devices_and_streams() {
        let dir = std::env::temp_dir().join(format!("ba-fs-devices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let roots = Roots {
            root: Some(std::fs::canonicalize(&dir).unwrap()),
            modules: Vec::new(),
            max_bytes: 1024,
        };
        for name in ["NUL", "con.txt", "COM1", "aux.log"] {
            let err = roots.write(name, "x").expect_err(name);
            assert!(err.contains("device"), "{name}: {err}");
        }
        for name in ["notes.txt:stream", "x.txt:"] {
            let err = roots.write(name, "x").expect_err(name);
            assert!(err.contains("alternate data stream"), "{name}: {err}");
        }
        // A real file still reads and writes.
        roots.write("notes.txt", "text").unwrap();
        assert_eq!(roots.read("notes.txt").unwrap(), "text");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_absolute_paths_confine_with_the_filesystems_case() {
        let dir = std::env::temp_dir().join(format!("ba-fs-case-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Data")).unwrap();
        std::fs::write(dir.join("Data/x.txt"), "case").unwrap();
        let roots = Roots {
            root: Some(std::fs::canonicalize(&dir).unwrap()),
            modules: Vec::new(),
            max_bytes: 1024,
        };
        // NTFS is case-insensitive: another spelling of the same path is the same file.
        let other_case = dir.join("data").join("x.txt");
        assert_eq!(roots.read(&other_case.to_string_lossy()).unwrap(), "case");
        // Another root, or another drive, is outside, however the path is written.
        let elsewhere = dir.with_extension("outside");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("y.txt"), "no").unwrap();
        let err = roots
            .read(&elsewhere.join("y.txt").to_string_lossy())
            .expect_err("outside");
        assert!(err.contains("outside the root"), "{err}");
        let err = roots
            .write(r"D:\outside.txt", "x")
            .expect_err("another drive");
        assert!(err.contains("outside the root"), "{err}");
        // A drive-relative path is not the relative path it looks like.
        let err = roots
            .write("C:relative.txt", "x")
            .expect_err("drive-relative");
        assert!(err.contains("leaves the root"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }
}
