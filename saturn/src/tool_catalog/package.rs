use super::schema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Read;

pub(super) const MAX_ENTRIES: usize = 256;
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_MANIFEST: usize = 16 * 1024;
// One short tar header and at most 511 padding bytes per file, plus end markers.
pub(super) const MAX_ARCHIVE: usize = MAX_BYTES + (MAX_ENTRIES + 1) * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub name: String,
    pub description: String,
    pub entrypoint: String,
    pub input_schema: Value,
    pub output_schema: Value,
    #[serde(default)]
    pub requirements: Requirements,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requirements {
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct PackageFile {
    pub path: String,
    pub bytes: Vec<u8>,
    pub executable: bool,
}
#[derive(Debug, Clone)]
pub struct Package {
    pub manifest: Manifest,
    pub files: Vec<PackageFile>,
    pub revision: String,
}

// Canonical relative paths also fit directly in the tar name field.
pub(super) fn check_path(path: &str) -> Result<(), String> {
    if path.len() > 100
        || path.split('/').count() > 16
        || path.split('/').any(|c| {
            c.is_empty()
                || c == "."
                || c == ".."
                || c.contains('\\')
                || c.chars().any(char::is_control)
        })
    {
        return Err(
            "package paths must be clean relative UTF-8 paths (100 bytes, 16 components max)"
                .into(),
        );
    }
    Ok(())
}

fn manifest(files: &[PackageFile]) -> Result<Manifest, String> {
    let f = files
        .iter()
        .find(|f| f.path == "tool.json")
        .ok_or("missing tool.json")?;
    if f.bytes.len() > MAX_MANIFEST {
        return Err("tool.json exceeds 16 KiB".into());
    }
    let m: Manifest =
        serde_json::from_slice(&f.bytes).map_err(|e| format!("invalid tool.json: {e}"))?;
    if m.version != 1 {
        return Err("unsupported tool.json version (expected 1)".into());
    }
    let n = m.name.as_bytes();
    if !(1..=64).contains(&n.len())
        || !n[0].is_ascii_lowercase()
        || !n
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err("name must match [a-z][a-z0-9_-]{0,63}".into());
    }
    if m.description.trim().is_empty()
        || m.description.len() > 512
        || m.description.chars().any(char::is_control)
    {
        return Err("description must be a single line of 1..512 bytes".into());
    }
    check_path(&m.entrypoint)?;
    if !files.iter().any(|f| f.path == m.entrypoint && f.executable) {
        return Err("entrypoint must be an executable file in the package".into());
    }
    for (schema, is_output) in [(&m.input_schema, false), (&m.output_schema, true)] {
        if schema.to_string().len() > 4096 {
            return Err("each schema must fit in 4 KiB".into());
        }
        schema::check(schema, 0, is_output)?;
    }
    let valid_word = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'+' | b'_' | b'-'))
    };
    if m.requirements
        .platform
        .as_deref()
        .is_some_and(|s| !valid_word(s))
        || m.requirements.dependencies.len() > 16
        || !m.requirements.dependencies.iter().all(|s| valid_word(s))
    {
        return Err(
            "requirements must name a platform and at most 16 PATH command basenames".into(),
        );
    }
    Ok(m)
}

#[cfg(target_os = "linux")]
pub(super) fn archive(mut files: Vec<PackageFile>) -> Result<(Manifest, Vec<u8>, String), String> {
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let manifest = manifest(&files)?;
    let mut tar = tar::Builder::new(Vec::new());
    for file in files {
        let mut h = tar::Header::new_ustar();
        h.set_mode(if file.executable { 0o555 } else { 0o444 });
        h.set_size(file.bytes.len() as u64);
        tar.append_data(&mut h, file.path, &file.bytes[..])
            .map_err(|e| e.to_string())?;
    }
    let bytes = tar.into_inner().map_err(|e| e.to_string())?;
    let revision = hex::encode(Sha256::digest(&bytes));
    Ok((manifest, bytes, revision))
}

pub(super) fn decode(bytes: &[u8], revision: String, name: &str) -> Result<Package, String> {
    if bytes.len() > MAX_ARCHIVE || hex::encode(Sha256::digest(bytes)) != revision {
        return Err("invalid package digest".into());
    }
    // Never extract an archive: inspect bounded ordinary files, even after restore.
    let mut tar = tar::Archive::new(bytes);
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in tar.entries().map_err(|e| e.to_string())?.raw(true) {
        let mut entry = entry.map_err(|e| e.to_string())?;
        if files.len() == MAX_ENTRIES
            || !entry.header().entry_type().is_file()
            || entry.size() > MAX_BYTES as u64 - total
        {
            return Err("invalid package member".into());
        }
        total += entry.size();
        let path = std::str::from_utf8(&entry.path_bytes())
            .map_err(|_| "invalid package path")?
            .to_owned();
        check_path(&path)?;
        if files.last().is_some_and(|f: &PackageFile| f.path >= path) {
            return Err("invalid package path order".into());
        }
        let executable = entry.header().mode().map_err(|e| e.to_string())? & 0o111 != 0;
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        files.push(PackageFile {
            path,
            bytes,
            executable,
        });
    }
    let manifest = manifest(&files)?;
    if manifest.name != name {
        return Err("package identity mismatch".into());
    }
    Ok(Package {
        manifest,
        files,
        revision,
    })
}
