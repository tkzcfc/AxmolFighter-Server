// 独立运行：rustc --edition=2024 --test protocol_publish.rs -o "$TMPDIR/publish-tests"
use super::*;

fn fixture(name: &str) -> io::Result<(PathBuf, PathBuf, PathBuf)> {
    let base = PathBuf::from(std::env::var_os("TMPDIR").expect("set TMPDIR to an exclusive test directory"));
    assert!(base.is_absolute());
    let dir = base.join(format!("protocol-{name}-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let src = dir.join("src");
    let stage = dir.join("stage");
    fs::create_dir(&src)?;
    fs::create_dir(&stage)?;
    fs::write(src.join("a.rs"), b"old a")?;
    fs::write(src.join("c.rs"), b"old c")?;
    Ok((dir, src, stage))
}

fn batch() -> BTreeMap<String, Vec<u8>> {
    ["a", "b", "c"].map(|name| (format!("{name}.rs"), format!("new {name}").into_bytes())).into()
}

#[test]
fn publish_both_modes_and_skip_identical() -> io::Result<()> {
    let (dir, src, stage) = fixture("success")?;
    for root in [Some(stage.as_path()), None] {
        fs::write(src.join("a.rs"), b"old a")?;
        publish(&src, root, batch())?;
        for (name, expected) in batch() {
            verify(&src.join(name), &expected)?;
        }
        assert!(!src.join(PENDING).exists() && !stage.join(PENDING).exists());
        publish_with(&src, root, batch(), |_, _, _| panic!("identical file rewritten"))?;
    }
    fs::remove_dir_all(dir)
}

#[test]
fn occupied_stage_rejects_second_publisher_without_touching_files() -> io::Result<()> {
    let (dir, src, stage) = fixture("occupied")?;
    let pending = stage.join(PENDING);
    fs::create_dir(&pending)?;
    let marker = pending.join("a.new");
    fs::write(&marker, b"other publisher")?;
    let error = publish(&src, Some(&stage), batch()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    verify(&marker, b"other publisher")?;
    verify(&src.join("a.rs"), b"old a")?;
    verify(&src.join("c.rs"), b"old c")?;
    assert!(!src.join("b.rs").exists() && !src.join(PENDING).exists());
    fs::remove_dir_all(dir)
}

#[test]
fn partial_write_restores_current_and_previous_files() -> io::Result<()> {
    let (dir, src, stage) = fixture("partial")?;
    for fail_at in ["b.rs", "c.rs"] {
        let result = publish_with(&src, Some(&stage), batch(), |path, mut file, bytes| {
            assert!(!src.join(PENDING).exists());
            assert_eq!(fs::read(stage.join(PENDING).join("c.old"))?, b"old c");
            assert_eq!(fs::read(stage.join(PENDING).join("c.new"))?, b"new c");
            if path.ends_with(fail_at) {
                file.set_len(0)?;
                file.write_all(b"n")?;
                return Err(io::Error::other("injected partial write"));
            }
            write_verified(path, file, bytes)
        });
        assert!(result.unwrap_err().to_string().contains("injected partial write"));
        verify(&src.join("a.rs"), b"old a")?;
        verify(&src.join("c.rs"), b"old c")?;
        assert!(!src.join("b.rs").exists() && !stage.join(PENDING).exists());
    }
    fs::remove_dir_all(dir)
}

#[test]
fn rollback_error_preserves_exclusive_backups() -> io::Result<()> {
    let (dir, src, stage) = fixture("retained")?;
    let result = publish_with(&src, Some(&stage), batch(), |path, file, _| {
        drop(file);
        fs::remove_file(path)?;
        fs::create_dir(path)?;
        Err(io::Error::other("injected destination replacement"))
    });
    assert!(result.unwrap_err().to_string().contains("rollback failed"));
    fs::remove_dir(src.join("a.rs"))?;
    assert_eq!(publish(&src, Some(&stage), batch()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    verify(&stage.join(PENDING).join("a.old"), b"old a")?;
    fs::remove_dir_all(dir)
}

#[test]
fn reject_invalid_roots_and_outputs_before_writing() -> io::Result<()> {
    let (dir, src, stage) = fixture("invalid")?;
    for bad in [Path::new("relative"), &src, &src.join("a.rs"), &dir.join("missing")] {
        assert!(publish(&src, Some(bad), batch()).is_err());
    }
    let output = src.join("b.rs");
    fs::create_dir(&output)?;
    assert!(publish(&src, Some(&stage), batch()).is_err());
    fs::remove_dir(&output)?;
    #[cfg(unix)]
    {
        fs::hard_link(src.join("c.rs"), &output)?;
        assert!(publish(&src, Some(&stage), batch()).is_err());
        fs::remove_file(&output)?;
        std::os::unix::fs::symlink(dir.join("missing"), &output)?;
        assert!(publish(&src, Some(&stage), batch()).is_err());
        assert!(!dir.join("missing").exists());
    }
    verify(&src.join("a.rs"), b"old a")?;
    assert!(!src.join(PENDING).exists() && !stage.join(PENDING).exists());
    fs::remove_dir_all(dir)
}
