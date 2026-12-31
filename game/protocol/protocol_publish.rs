use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

const PENDING: &str = ".protocol-publish";

fn invalid(path: &Path, reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{}: {reason}", path.display()))
}

pub fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // 包括目录联接点等 reparse point。
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

pub fn validate_root(src: &Path, root: Option<&Path>) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if !meta.is_dir() || is_link(&meta) {
        return Err(invalid(src, "expected a real source directory"));
    }
    let Some(root) = root else { return Ok(()) };
    if !root.is_absolute() || root.components().any(|part| part == Component::ParentDir) {
        return Err(invalid(root, "AXMOL_PROTOCOL_STAGE_DIR must be absolute without '..'"));
    }
    for part in root.ancestors() {
        let meta = fs::symlink_metadata(part).map_err(|e| invalid(part, &format!("invalid AXMOL_PROTOCOL_STAGE_DIR: {e}")))?;
        if !meta.is_dir() || is_link(&meta) {
            return Err(invalid(part, "AXMOL_PROTOCOL_STAGE_DIR requires existing non-link directories"));
        }
    }
    if fs::canonicalize(root)?.starts_with(fs::canonicalize(src)?) {
        return Err(invalid(root, "AXMOL_PROTOCOL_STAGE_DIR must be outside protocol src"));
    }
    Ok(())
}

fn check_file(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if !meta.is_file() || is_link(meta) {
        return Err(invalid(path, "expected a regular file, not a link"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(invalid(path, "hard-linked protocol file"));
        }
    }
    Ok(())
}

pub fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    check_file(path, &fs::symlink_metadata(path)?)?;
    fs::read(path)
}

fn existing(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read_regular(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn verify(path: &Path, expected: &[u8]) -> io::Result<()> {
    if read_regular(path)? != expected {
        return Err(invalid(path, "protocol publication content mismatch"));
    }
    Ok(())
}

struct Change {
    dest: PathBuf,
    new: PathBuf,
    old: PathBuf,
    bytes: Vec<u8>,
    original: Option<Vec<u8>>,
}

fn write_verified(path: &Path, mut file: File, bytes: &[u8]) -> io::Result<()> {
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    verify(path, bytes)
}

// 不以 truncate 打开：先核对打开的对象，确认是待替换的普通单链接文件。
fn open_existing(path: &Path) -> io::Result<File> {
    let before = fs::symlink_metadata(path)?;
    check_file(path, &before)?;
    let file = File::options().write(true).open(path)?;
    let opened = file.metadata()?;
    check_file(path, &opened)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
            return Err(invalid(path, "protocol output changed during open"));
        }
    }
    Ok(file)
}

impl Change {
    fn prepare(&self, external: bool) -> io::Result<()> {
        write_verified(&self.new, File::create_new(&self.new)?, &self.bytes)?;
        if let Some(original) = &self.original {
            write_verified(&self.old, File::create_new(&self.old)?, original)?;
            if !external {
                fs::set_permissions(&self.old, fs::symlink_metadata(&self.dest)?.permissions())?;
            }
        }
        Ok(())
    }

    fn restore(&self, external: bool) -> io::Result<()> {
        let Some(original) = &self.original else {
            check_file(&self.dest, &fs::symlink_metadata(&self.dest)?)?;
            return fs::remove_file(&self.dest);
        };
        verify(&self.old, original)?;
        if external {
            write_verified(&self.dest, open_existing(&self.dest)?, original)
        } else {
            check_file(&self.dest, &fs::symlink_metadata(&self.dest)?)?;
            fs::rename(&self.old, &self.dest)
        }
    }
}

// 调用方须串行独占源码输出；独占子目录只防止同一暂存根被同时使用。
// 指定暂存根时即使同卷也走跨卷路径，绝不在 src 创建暂存件。
pub fn publish(src: &Path, root: Option<&Path>, outputs: BTreeMap<String, Vec<u8>>) -> io::Result<()> {
    publish_with(src, root, outputs, write_verified)
}

fn publish_with(
    src: &Path,
    root: Option<&Path>,
    outputs: BTreeMap<String, Vec<u8>>,
    mut write_output: impl FnMut(&Path, File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    validate_root(src, root)?;
    let pending = root.unwrap_or(src).join(PENDING);
    let mut changes = Vec::new();
    for (name, bytes) in outputs {
        if Path::new(&name).file_name() != Some(std::ffi::OsStr::new(&name)) || !name.ends_with(".rs") || bytes.is_empty() {
            return Err(invalid(Path::new(&name), "invalid generated protocol output"));
        }
        let dest = src.join(&name);
        let original = existing(&dest)?;
        if original.as_ref() != Some(&bytes) {
            changes.push(Change {
                dest,
                new: pending.join(&name).with_extension("new"),
                old: pending.join(&name).with_extension("old"),
                bytes,
                original,
            });
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    // create_dir 独占，绝不删除、覆盖或复用其他进程或上次失败留下的备份。
    fs::create_dir(&pending).map_err(|e| io::Error::new(e.kind(), format!("cannot reserve {}: {e}", pending.display())))?;
    let external = root.is_some();
    let mut touched = 0;
    let result = (|| -> io::Result<()> {
        for change in &changes {
            change.prepare(external)?;
        }
        for change in &changes {
            if existing(&change.dest)? != change.original {
                return Err(invalid(&change.dest, "output changed during protocol publication"));
            }
            if external {
                let file = if change.original.is_some() {
                    open_existing(&change.dest)?
                } else {
                    File::create_new(&change.dest)?
                };
                // 新文件可能已创建，旧文件也可能只写入了一部分，均须包含在回滚范围内。
                touched += 1;
                write_output(&change.dest, file, &change.bytes)?;
            } else {
                fs::rename(&change.new, &change.dest)?;
                touched += 1;
            }
        }
        Ok(())
    })();
    if let Err(error) = &result {
        let mut failures = Vec::new();
        for change in changes[..touched].iter().rev() {
            if let Err(e) = change.restore(external) {
                failures.push(format!("{}: {e}", change.dest.display()));
            }
        }
        if !failures.is_empty() {
            return Err(io::Error::other(format!(
                "publish failed: {error}; rollback failed for {}; retained {}", failures.join(", "), pending.display()
            )));
        }
    }
    if let Err(e) = fs::remove_dir_all(&pending) {
        let status = match result {
            Ok(()) => "publication completed".to_owned(),
            Err(error) => format!("publication failed: {error}; rollback completed"),
        };
        return Err(io::Error::other(format!("{status}; cannot clean {}: {e}", pending.display())));
    }
    result
}

#[cfg(test)]
#[path = "protocol_publish_tests.rs"]
mod tests;
