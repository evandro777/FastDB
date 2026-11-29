//! CSV export of a result (RFC 4180). NULL is written as an empty field, like most database tools do.
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use crate::db::Cell;

/// Writes the export through a temporary file beside it, so a failure keeps the file that was there. Not
/// `files::write_atomic`, which makes the folder private: this folder is the person's.
pub fn save(path: &Path, columns: &[String], rows: &[Vec<Cell>]) -> io::Result<()> {
    // A link stays a link: its target is what gets replaced.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = path.with_file_name(name);
    let written = fs::File::create(&tmp).and_then(|file| {
        write(&mut io::BufWriter::new(&file), columns, rows)?;
        if let Ok(old) = fs::metadata(&path) {
            file.set_permissions(old.permissions())?;
        }
        file.sync_all()?;
        fs::rename(&tmp, &path)
    });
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

pub fn write(out: &mut impl Write, columns: &[String], rows: &[Vec<Cell>]) -> io::Result<()> {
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
        line(&mut r.iter().map(|c| c.as_deref().unwrap_or("")))?;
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
        assert!(super::write(&mut std::io::BufWriter::new(Full), &["c".into()], &[]).is_err());
    }

    #[test]
    fn save_replaces_the_file_and_a_failure_keeps_the_old_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fastdb-csv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("r.csv");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        // The temporary file cannot be made: the export fails before the old file is touched.
        let tmp = dir.join(format!(".r.csv.{}.tmp", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        assert!(super::save(&file, &["c".into()], &[]).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        std::fs::remove_dir(&tmp).unwrap();
        super::save(&file, &["c".into()], &[]).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "c\r\n");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no .tmp left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn quotes_only_when_needed() {
        let mut buf = Vec::new();
        let rows = vec![vec![
            Some("a,b".to_string()),
            None,
            Some("say \"hi\"\nnow".to_string()),
            Some("x".to_string()),
        ]];
        super::write(&mut buf, &["c1".into(), "c2".into(), "c3".into(), "c4".into()], &rows).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "c1,c2,c3,c4\r\n\"a,b\",,\"say \"\"hi\"\"\nnow\",x\r\n"
        );
    }
}
