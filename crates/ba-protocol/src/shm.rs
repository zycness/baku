//! Bulk mesh buffers in the runtime folder's scratch dir (`platform::scratch_dir`).
//!
//! Blender's C ABI uploads meshes from flat f32 XYZ vertices plus flat i32 face
//! indices paired with per-face vertex counts (the same shape as
//! ba_mesh_upload). Moving large arrays through JSON would require millions of
//! numbers, so clients write this compact binary format instead and send only
//! the path. Files live in the scratch dir, are created with mode 0600 and are never
//! parsed as JSON.
//!
//! Binary layout (all integers little-endian):
//!
//!   offset  size  field
//!   0       8     magic "BAMESH01"
//!   8       4     format version (1)
//!   12      8     vertex count
//!   20      8     face count
//!   28      8     face-vertex index count
//!   36      8     FNV-1a checksum of bytes 0..36 followed by the payload
//!   44      ...   vertex_count * 3 f32, then face_vert_count i32, then
//!                 face_count i32 face sizes
//!
//! The checksum and explicit counts let readers reject truncated, corrupted or
//! mismatched buffers before touching Blender.

use crate::platform::{OwnerOnly, replace_file};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAGIC: &[u8; 8] = b"BAMESH01";
const FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 44;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Flat mesh buffers ready for ba_mesh_upload.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MeshBuffers {
    /// Flat XYZ triples: [x0, y0, z0, x1, y1, z1, ...].
    pub verts: Vec<f32>,
    /// Concatenated vertex indices for every face.
    pub face_verts: Vec<i32>,
    /// Number of vertices in each face (3 for triangles, 4 for quads, ...).
    ///
    /// Blender faces need at least 3 loops, so every size must be 3 or more;
    /// validate() rejects anything smaller.
    pub face_sizes: Vec<i32>,
}

impl MeshBuffers {
    pub fn new(verts: Vec<f32>, face_verts: Vec<i32>, face_sizes: Vec<i32>) -> Self {
        Self {
            verts,
            face_verts,
            face_sizes,
        }
    }

    /// Build a triangle mesh from flat XYZ vertices and flat 0-based indices.
    ///
    /// The index length must be a multiple of three; call validate() to check.
    pub fn from_triangles(verts: impl Into<Vec<f32>>, indices: impl Into<Vec<i32>>) -> Self {
        let face_verts = indices.into();
        let face_sizes = vec![3; face_verts.len() / 3];
        Self {
            verts: verts.into(),
            face_verts,
            face_sizes,
        }
    }

    pub fn vertex_count(&self) -> usize {
        self.verts.len() / 3
    }

    pub fn face_count(&self) -> usize {
        self.face_sizes.len()
    }

    /// Check counts and every index before a write or after a read.
    pub fn validate(&self) -> Result<(), ShmError> {
        if !self.verts.len().is_multiple_of(3) {
            return Err(ShmError::Invalid(format!(
                "vertex array has {} floats, which is not a multiple of 3",
                self.verts.len()
            )));
        }
        if self.face_sizes.is_empty() && !self.face_verts.is_empty() {
            return Err(ShmError::Invalid(
                "face indices were supplied without any face sizes".to_string(),
            ));
        }

        let vertex_count = self.vertex_count();
        let mut indexed = 0usize;
        for (face, &size) in self.face_sizes.iter().enumerate() {
            if size < 3 {
                return Err(ShmError::Invalid(format!(
                    "face {face} has {size} vertices; a face needs at least 3"
                )));
            }
            indexed = indexed.checked_add(size as usize).ok_or_else(|| {
                ShmError::Invalid("face vertex count overflows usize".to_string())
            })?;
        }
        if indexed != self.face_verts.len() {
            return Err(ShmError::Invalid(format!(
                "face sizes describe {indexed} indices but {} were supplied",
                self.face_verts.len()
            )));
        }
        for (position, &index) in self.face_verts.iter().enumerate() {
            if index < 0 || index as usize >= vertex_count {
                return Err(ShmError::Invalid(format!(
                    "face index {position} is {index}, outside 0..{vertex_count}"
                )));
            }
        }
        Ok(())
    }

    /// Exact encoded size in bytes.
    pub fn encoded_len(&self) -> Result<u64, ShmError> {
        let verts = (self.verts.len() as u64)
            .checked_mul(4)
            .ok_or_else(|| ShmError::Invalid("vertex byte count overflows u64".to_string()))?;
        let indices = (self.face_verts.len() as u64)
            .checked_mul(4)
            .ok_or_else(|| ShmError::Invalid("index byte count overflows u64".to_string()))?;
        let sizes = (self.face_sizes.len() as u64)
            .checked_mul(4)
            .ok_or_else(|| ShmError::Invalid("face size byte count overflows u64".to_string()))?;
        (HEADER_LEN as u64)
            .checked_add(verts)
            .and_then(|n| n.checked_add(indices))
            .and_then(|n| n.checked_add(sizes))
            .ok_or_else(|| ShmError::Invalid("mesh buffer is too large to encode".to_string()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ShmError {
    #[error("could not {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid mesh buffer: {0}")]
    Invalid(String),
    #[error("not a Baku mesh buffer (bad magic)")]
    BadMagic,
    #[error("unsupported mesh buffer version {0}")]
    UnsupportedVersion(u32),
    #[error("truncated mesh buffer: expected {expected} bytes, found {actual}")]
    Truncated { expected: u64, actual: u64 },
    #[error("mesh buffer has trailing data: expected {expected} bytes, found {actual}")]
    Trailing { expected: u64, actual: u64 },
    #[error("mesh buffer checksum mismatch: header says {expected:#x}, payload is {actual:#x}")]
    Checksum { expected: u64, actual: u64 },
}

/// The scratch dir mesh buffers are written to (see [`crate::platform::scratch_dir`]).
pub fn scratch_dir() -> PathBuf {
    crate::platform::scratch_dir()
}

/// Deterministic path for a named mesh buffer in the current process.
pub fn mesh_shm_path(name: &str) -> PathBuf {
    scratch_dir().join(format!(
        "mesh-{}-{}.bin",
        sanitize_name(name),
        std::process::id()
    ))
}

/// Write named mesh buffers and return the path the client should send.
pub fn write_mesh_shm(name: &str, mesh: &MeshBuffers) -> Result<PathBuf, ShmError> {
    let path = mesh_shm_path(name);
    write_mesh_shm_to(&path, mesh)?;
    Ok(path)
}

/// Write mesh buffers to an explicit path.
pub fn write_mesh_shm_to(path: impl AsRef<Path>, mesh: &MeshBuffers) -> Result<(), ShmError> {
    let path = path.as_ref();
    mesh.validate()?;
    let expected = mesh.encoded_len()?;
    let expected_usize = usize::try_from(expected)
        .map_err(|_| ShmError::Invalid("mesh buffer does not fit this platform".to_string()))?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        ensure_private_dir(parent)?;
    }

    let vertex_count = mesh.vertex_count() as u64;
    let face_count = mesh.face_count() as u64;
    let face_vert_count = mesh.face_verts.len() as u64;

    let mut payload = Vec::with_capacity(expected_usize);
    for value in &mesh.verts {
        payload.extend_from_slice(&value.to_le_bytes());
    }
    for value in &mesh.face_verts {
        payload.extend_from_slice(&value.to_le_bytes());
    }
    for value in &mesh.face_sizes {
        payload.extend_from_slice(&value.to_le_bytes());
    }

    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[12..20].copy_from_slice(&vertex_count.to_le_bytes());
    header[20..28].copy_from_slice(&face_count.to_le_bytes());
    header[28..36].copy_from_slice(&face_vert_count.to_le_bytes());
    let checksum = checksum(&header[..36], &payload);
    header[36..44].copy_from_slice(&checksum.to_le_bytes());

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mesh.bin".to_string());

    let mut last_error = None;
    for _ in 0..16 {
        let nonce = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
        let opened = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .owner_only()
            .open(&tmp);
        match opened {
            Ok(mut file) => {
                let result = (|| -> std::io::Result<()> {
                    file.write_all(&header)?;
                    file.write_all(&payload)?;
                    file.flush()?;
                    Ok(())
                })();
                drop(file);
                if let Err(source) = result {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(io_error("write", path, source));
                }
                if let Err(source) = replace_file(&tmp, path) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(io_error("replace", path, source));
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(e);
                continue;
            }
            Err(source) => return Err(io_error("create", &tmp, source)),
        }
    }
    Err(io_error(
        "create a temporary file for",
        path,
        last_error.unwrap_or_else(|| std::io::Error::other("temporary file collision")),
    ))
}

/// Read and validate mesh buffers from a path.
pub fn read_mesh_shm(path: impl AsRef<Path>) -> Result<MeshBuffers, ShmError> {
    let path = path.as_ref();
    let data = std::fs::read(path).map_err(|source| io_error("read", path, source))?;
    decode_mesh_shm(&data, path)
}

/// Remove a mesh buffer file.
pub fn remove_mesh_shm(path: impl AsRef<Path>) -> Result<(), ShmError> {
    let path = path.as_ref();
    std::fs::remove_file(path).map_err(|source| io_error("remove", path, source))
}

fn decode_mesh_shm(data: &[u8], path: &Path) -> Result<MeshBuffers, ShmError> {
    if data.len() < HEADER_LEN {
        return Err(ShmError::Truncated {
            expected: HEADER_LEN as u64,
            actual: data.len() as u64,
        });
    }
    if &data[0..8] != MAGIC {
        return Err(ShmError::BadMagic);
    }
    let version = u32::from_le_bytes(data[8..12].try_into().expect("4-byte slice"));
    if version != FORMAT_VERSION {
        return Err(ShmError::UnsupportedVersion(version));
    }
    let vertex_count = u64::from_le_bytes(data[12..20].try_into().expect("8-byte slice"));
    let face_count = u64::from_le_bytes(data[20..28].try_into().expect("8-byte slice"));
    let face_vert_count = u64::from_le_bytes(data[28..36].try_into().expect("8-byte slice"));
    let declared_checksum = u64::from_le_bytes(data[36..44].try_into().expect("8-byte slice"));

    let payload_bytes = vertex_count
        .checked_mul(3 * 4)
        .and_then(|n| n.checked_add(face_vert_count.checked_mul(4)?))
        .and_then(|n| n.checked_add(face_count.checked_mul(4)?))
        .ok_or_else(|| ShmError::Invalid("encoded mesh size overflows u64".to_string()))?;
    let expected = (HEADER_LEN as u64)
        .checked_add(payload_bytes)
        .ok_or_else(|| ShmError::Invalid("encoded mesh size overflows u64".to_string()))?;
    let actual = data.len() as u64;
    if actual < expected {
        return Err(ShmError::Truncated { expected, actual });
    }
    if actual > expected {
        return Err(ShmError::Trailing { expected, actual });
    }

    let payload = &data[HEADER_LEN..];
    let actual_checksum = checksum(&data[..36], payload);
    if actual_checksum != declared_checksum {
        return Err(ShmError::Checksum {
            expected: declared_checksum,
            actual: actual_checksum,
        });
    }

    let vert_count = usize::try_from(vertex_count)
        .map_err(|_| ShmError::Invalid("vertex count does not fit this platform".to_string()))?;
    let face_count = usize::try_from(face_count)
        .map_err(|_| ShmError::Invalid("face count does not fit this platform".to_string()))?;
    let face_vert_count = usize::try_from(face_vert_count).map_err(|_| {
        ShmError::Invalid("face vertex count does not fit this platform".to_string())
    })?;

    let mut cursor = 0usize;
    let mut verts = Vec::with_capacity(vert_count * 3);
    for _ in 0..vert_count * 3 {
        verts.push(f32::from_le_bytes(
            payload[cursor..cursor + 4]
                .try_into()
                .expect("validated f32 slice"),
        ));
        cursor += 4;
    }
    let mut face_verts = Vec::with_capacity(face_vert_count);
    for _ in 0..face_vert_count {
        face_verts.push(i32::from_le_bytes(
            payload[cursor..cursor + 4]
                .try_into()
                .expect("validated i32 slice"),
        ));
        cursor += 4;
    }
    let mut face_sizes = Vec::with_capacity(face_count);
    for _ in 0..face_count {
        face_sizes.push(i32::from_le_bytes(
            payload[cursor..cursor + 4]
                .try_into()
                .expect("validated i32 slice"),
        ));
        cursor += 4;
    }

    let mesh = MeshBuffers {
        verts,
        face_verts,
        face_sizes,
    };
    mesh.validate()
        .map_err(|e| ShmError::Invalid(format!("{} (from {})", e, path.display())))?;
    Ok(mesh)
}

fn checksum(header_prefix: &[u8], payload: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for &byte in header_prefix.iter().chain(payload.iter()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn ensure_private_dir(parent: &Path) -> Result<(), ShmError> {
    let existed = parent.exists();
    match std::fs::create_dir_all(parent) {
        Ok(()) => {}
        Err(source) => return Err(io_error("create directory", parent, source)),
    }
    // Only tighten a directory this call created; never chmod a caller's
    // existing directory (for example a project folder).
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}

fn sanitize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(48));
    for ch in name.chars() {
        if out.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "mesh".to_string()
    } else {
        out
    }
}

fn io_error(action: &'static str, path: &Path, source: std::io::Error) -> ShmError {
    ShmError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}
