use super::{
    error::{ErrorCode, RehomeError},
    session::{parse_session_metadata, SessionMetadata},
};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// Codex can compress a rollout between discovery and copying. Only trust a
/// newly published sibling. A sibling present at discovery may be stale.
pub(super) struct ExportSources<'a> {
    home: &'a Path,
    discovered: HashSet<&'a Path>,
}

impl<'a> ExportSources<'a> {
    pub fn new(home: &'a Path, paths: &'a [PathBuf]) -> Self {
        Self {
            home,
            discovered: paths.iter().map(PathBuf::as_path).collect(),
        }
    }

    pub fn read<T>(
        &self,
        path: &Path,
        owner: Uuid,
        mut read: impl FnMut(&Path) -> Result<T, RehomeError>,
    ) -> Result<T, RehomeError> {
        match read(path) {
            Err(error) if error.code == ErrorCode::PackageInvalid => {
                let Some(next) = self.replacement(path, owner)? else {
                    return Err(error);
                };
                read(&next)
            }
            result => result,
        }
    }

    pub fn replacement(&self, path: &Path, owner: Uuid) -> Result<Option<PathBuf>, RehomeError> {
        let Err(error) = fs::symlink_metadata(path) else {
            return Ok(None);
        };
        if error.kind() != io::ErrorKind::NotFound {
            return Ok(None);
        }
        let unavailable = |reason: &str| {
            RehomeError::new(
                ErrorCode::PackageInvalid,
                format!("Codex rollout unavailable for conversation {owner} ({reason}): {error}"),
            )
        };
        let sibling = if is_compressed(path) {
            path.with_extension("")
        } else {
            let mut name = path.as_os_str().to_owned();
            name.push(".zst");
            PathBuf::from(name)
        };
        if self.discovered.contains(sibling.as_path()) {
            return Err(unavailable("pre-existing sibling may be stale"));
        }
        let info =
            fs::symlink_metadata(&sibling).map_err(|_| unavailable("no readable replacement"))?;
        // Canonicalize both sides from the same home. Windows canonical paths
        // may include a verbatim drive prefix absent from the configured path.
        let expected = self
            .home
            .canonicalize()
            .map_err(|_| unavailable("missing Codex home"))?
            .join(
                sibling
                    .strip_prefix(self.home)
                    .map_err(|_| unavailable("outside Codex home"))?,
            );
        if !info.is_file()
            || info.file_type().is_symlink()
            || sibling.canonicalize().ok() != Some(expected)
        {
            return Err(unavailable("unsafe replacement path"));
        }
        if metadata(&sibling)
            .ok()
            .flatten()
            .is_none_or(|session| session.task_id != owner)
        {
            return Err(unavailable("replacement identity could not be verified"));
        }
        Ok(Some(sibling))
    }
}

/// The first delimited UUID is the session ID; later UUIDs identify segments.
/// Return its position too so conflict copies retain only the timestamp prefix.
pub(crate) fn filename_identity(stem: &str) -> Option<(usize, uuid::Uuid)> {
    let rest = stem.strip_prefix("rollout-")?;
    for (offset, _) in rest.char_indices() {
        let index = "rollout-".len() + offset;
        if offset != 0 && rest.as_bytes()[offset - 1] != b'-' {
            continue;
        }
        let end = index.checked_add(36)?;
        let Some(text) = stem.get(index..end) else {
            continue;
        };
        if end != stem.len() && !matches!(stem.as_bytes().get(end), Some(b'-' | b'.' | b'_')) {
            continue;
        }
        if let Ok(id) = uuid::Uuid::parse_str(text) {
            return Some((index, id));
        }
    }
    None
}

/// Native Codex names replacement rollouts <thread>_<rollout>. The original
/// rollout has no suffix. Older ReHome dash-delimited aliases are not native IDs.
pub(crate) fn native_segment(path: &Path) -> Option<(uuid::Uuid, uuid::Uuid)> {
    let logical = logical_path(path);
    let stem = logical.file_stem()?.to_str()?;
    let (offset, owner) = filename_identity(stem)?;
    let suffix = stem.get(offset + 36..)?.strip_prefix('_')?;
    Some((owner, uuid::Uuid::parse_str(suffix).ok()?))
}

pub(crate) fn is_compressed(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(".jsonl.zst"))
}

/// Codex 索引使用逻辑 .jsonl 路径，文件校验和并发保护使用实际的 .jsonl.zst。
pub(crate) fn logical_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    if is_compressed(path) {
        std::borrow::Cow::Owned(path.with_extension(""))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

pub(crate) fn open(path: &Path) -> io::Result<Box<dyn Read>> {
    let file = File::open(path)?;
    if !is_compressed(path) {
        return Ok(Box::new(file));
    }
    let mut decoder = zstd::stream::read::Decoder::new(file)?;
    // Bound the decoder's memory window, not the file or transcript size.
    // Codex level-3 streams fit comfortably within this 128 MiB ceiling.
    decoder.window_log_max(27)?;
    Ok(Box::new(decoder))
}

pub(crate) fn metadata(path: &Path) -> io::Result<Option<SessionMetadata>> {
    let mut reader = BufReader::new(open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        // Metadata/control records retain their existing 1 MiB parser bound.
        let length = reader
            .by_ref()
            .take(1024 * 1024 + 1)
            .read_until(b'\n', &mut line)?;
        if length == 0 {
            return Ok(None);
        }
        if length > 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "rollout metadata record exceeds the control-file limit",
            ));
        }
        if let Some(metadata) = parse_session_metadata(&line) {
            return Ok(Some(metadata));
        }
    }
}

#[cfg(test)]
mod filename_tests {
    use super::*;

    #[test]
    fn first_delimited_uuid_identifies_plain_or_segmented_rollouts() {
        let id = uuid::Uuid::from_u128(1);
        let segment = uuid::Uuid::from_u128(2);
        for stem in [
            format!("rollout-{id}"),
            format!("rollout-2026-11-07T01-02-03-{id}-{segment}"),
            format!("rollout-2026-11-07T01-02-03-{id}_{segment}"),
            format!("rollout-2026-11-07T01-02-03-{id}.segment-{segment}"),
        ] {
            let (offset, actual) = filename_identity(&stem).unwrap();
            assert_eq!(actual, id);
            assert_eq!(&stem[offset..offset + 36], id.to_string());
        }
        for stem in [
            format!("other-{id}"),
            format!("rollout-x{id}"),
            format!("rollout-{id}x"),
            "rollout-坏文件名".into(),
        ] {
            assert!(filename_identity(&stem).is_none());
        }
    }
}
