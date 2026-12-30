//! CSV export of a result (RFC 4180). NULL is written as an empty field, like most database tools do.
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

/// Writes the export through a temporary file beside it, so a failure keeps the file that was there. Not
/// `files::write_atomic`, which makes the folder private: this folder is the person's.
pub fn save_rows<'a, R>(path: &Path, columns: &[String], rows: impl IntoIterator<Item = R>) -> io::Result<()>
where
    R: IntoIterator<Item = Option<&'a str>>,
{
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    // A link stays a link: its target is what gets replaced.
    let path = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            path.to_path_buf()
        }
        Err(e) => return Err(e),
    };
    let (tmp, file) = loop {
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".fastdb-{}-{serial}.tmp", std::process::id()));
        if tmp == path {
            continue;
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = (|| {
        write_rows(&mut io::BufWriter::new(&file), columns, rows)?;
        if let Ok(old) = fs::metadata(&path) {
            file.set_permissions(old.permissions())?;
        }
        file.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    written.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

fn field(out: &mut impl Write, v: &str) -> io::Result<()> {
    if v.contains([',', '"', '\n', '\r']) {
        write!(out, "\"{}\"", v.replace('"', "\"\""))
    } else {
        out.write_all(v.as_bytes())
    }
}

fn write_rows<'a, R>(out: &mut impl Write, columns: &[String], rows: impl IntoIterator<Item = R>) -> io::Result<()>
where
    R: IntoIterator<Item = Option<&'a str>>,
{
    let mut line = |cells: &mut dyn Iterator<Item = &str>| -> io::Result<()> {
        for (i, v) in cells.enumerate() {
            if i > 0 {
                out.write_all(b",")?;
            }
            field(out, v)?;
        }
        out.write_all(b"\r\n")
    };
    line(&mut columns.iter().map(String::as_str))?;
    for r in rows {
        line(&mut r.into_iter().map(|c| c.unwrap_or("")))?;
    }
    // A buffered writer dropped without this swallows "disk full".
    out.flush()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_error_at_the_last_flush_is_reported() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(
            super::write_rows(
                &mut std::io::BufWriter::new(Full),
                &["c".into()],
                std::iter::empty::<[Option<&str>; 0]>()
            )
            .is_err()
        );
    }

    #[test]
    fn save_replaces_the_file_and_a_failure_keeps_the_old_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fastdb-csv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("r.csv");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let blocked = dir.join("directory");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("keep"), "old").unwrap();
        assert!(super::save_rows(&blocked, &["c".into()], std::iter::empty::<[Option<&str>; 0]>()).is_err());
        assert_eq!(std::fs::read_to_string(blocked.join("keep")).unwrap(), "old");
        std::fs::remove_dir_all(blocked).unwrap();
        super::save_rows(&file, &["c".into()], std::iter::empty::<[Option<&str>; 0]>()).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "c\r\n");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no .tmp left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn csv_export_keeps_links_and_refuses_a_missing_target() {
        let dir = std::env::temp_dir().join(format!("fastdb-csv-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("report.csv");
        let target = dir.join("target.csv");
        std::os::unix::fs::symlink("target.csv", &link).unwrap();
        let save = || super::save_rows(&link, &["id".into()], [[Some("1")]]);
        assert_eq!(save().unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("target.csv"));
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::write(&target, "old").unwrap();
        save().unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), std::path::Path::new("target.csv"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "id\r\n1\r\n");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overlapping_exports_publish_whole_files() {
        let dir = std::env::temp_dir().join(format!("fastdb-csv-overlap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("result.csv");
        let (writing, started) = std::sync::mpsc::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let path = &path;
            let first = scope.spawn(move || {
                let rows = std::iter::once_with(|| {
                    writing.send(()).unwrap();
                    wait.recv().unwrap();
                    [Some("first")]
                });
                super::save_rows(path, &["c".into()], rows)
            });
            started.recv().unwrap();
            let second = super::save_rows(path, &["c".into()], [[Some("second")]]);
            let after_second = std::fs::read_to_string(path);
            resume.send(()).unwrap();
            first.join().unwrap().unwrap();
            second.unwrap();
            assert_eq!(after_second.unwrap(), "c\r\nsecond\r\n");
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "c\r\nfirst\r\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quotes_only_when_needed() {
        let mut buf = Vec::new();
        let rows = [[Some("a,b"), None, Some("say \"hi\"\nnow"), Some("x")]];
        super::write_rows(&mut buf, &["c1".into(), "c2".into(), "c3".into(), "c4".into()], rows).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "c1,c2,c3,c4\r\n\"a,b\",,\"say \"\"hi\"\"\nnow\",x\r\n"
        );
    }
}
