//! Page files in a batch directory: `page0001a.jpg` (front), `page0001b.jpg` (back), …

use std::io;
use std::path::{Path, PathBuf};

/// A page file name split into sheet number, side and extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageName {
    pub sheet: u32,
    /// `'a'` front, `'b'` back.
    pub side: char,
    pub ext: String,
}

impl PageName {
    /// Parse `page<digits><a|b>.<ext>`.
    pub fn parse(name: &str) -> Option<PageName> {
        let rest = name.strip_prefix("page")?;
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let sheet = rest[..digits].parse().ok()?;
        let mut tail = rest[digits..].chars();
        let side = tail.next().filter(|c| matches!(c, 'a' | 'b'))?;
        let ext = tail.as_str().strip_prefix('.')?;
        (!ext.is_empty() && !ext.contains('.')).then(|| PageName { sheet, side, ext: ext.to_string() })
    }

    pub fn file_name(&self) -> String {
        format!("page{:04}{}.{}", self.sheet, self.side, self.ext)
    }
}

/// Page files of `dir` in scan order (sheet, then front before back).
pub fn list(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut pages: Vec<(PageName, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .filter_map(|p| Some((PageName::parse(p.file_name()?.to_str()?)?, p)))
        .collect();
    pages.sort_by_key(|(n, _)| (n.sheet, n.side));
    Ok(pages.into_iter().map(|(_, p)| p).collect())
}

/// Renumber the sheets in `dir` to 1, 2, 3 … without gaps, e.g. after blank
/// pages were removed. Sides keep their `a`/`b`; a sheet with only its back
/// left keeps it as `b`. Returns the page files in order.
pub fn renumber(dir: &Path) -> io::Result<Vec<PathBuf>> {
    renumber_files(&list(dir)?)
}

/// Like [`renumber`], but only for `files` (page files of one scan, in scan
/// order, all in the same directory). Refuses, changing nothing, if a new
/// name belongs to some other file.
pub fn renumber_files(files: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut plan = Vec::new();
    let mut last: Option<u32> = None;
    let mut next = 0u32;
    for path in files {
        let Some(mut name) = path.file_name().and_then(|n| n.to_str()).and_then(PageName::parse) else { continue };
        if last != Some(name.sheet) {
            last = Some(name.sheet);
            next += 1;
        }
        name.sheet = next;
        plan.push((path.clone(), path.with_file_name(name.file_name())));
    }
    for (src, dst) in &plan {
        if dst != src && dst.exists() && !files.contains(dst) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} exists; not renumbering", dst.display())));
        }
    }
    // New numbers never exceed old ones and files are visited in order, so a
    // target name is always free by the time it is used.
    for (src, dst) in &plan {
        if dst != src {
            std::fs::rename(src, dst)?;
        }
    }
    Ok(plan.into_iter().map(|(_, d)| d).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(PageName::parse("page0012b.jpg"), Some(PageName { sheet: 12, side: 'b', ext: "jpg".into() }));
        assert_eq!(PageName::parse("page0001a.pnm").unwrap().file_name(), "page0001a.pnm");
        for bad in ["page0001.jpg", "pagea.jpg", "page0001c.jpg", "page0001a", "page0001a.pp.tmp", "x.jpg"] {
            assert!(PageName::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn renumber_closes_gaps() {
        let dir = std::env::temp_dir().join(format!("esci2-renumber-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["page0001a.jpg", "page0001b.jpg", "page0003b.jpg", "page0004a.jpg", "page0004b.jpg", "page0010a.pnm", "notes.txt"] {
            std::fs::write(dir.join(n), n).unwrap();
        }
        let got: Vec<String> = renumber(&dir).unwrap().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(got, ["page0001a.jpg", "page0001b.jpg", "page0002b.jpg", "page0003a.jpg", "page0003b.jpg", "page0004a.pnm"]);
        // Contents moved with their names.
        assert_eq!(std::fs::read_to_string(dir.join("page0002b.jpg")).unwrap(), "page0003b.jpg");
        assert_eq!(std::fs::read_to_string(dir.join("page0004a.pnm")).unwrap(), "page0010a.pnm");
        assert!(dir.join("notes.txt").exists());
        // A foreign file in the way: nothing is renamed.
        std::fs::write(dir.join("page0001a.pnm"), "other").unwrap();
        let mine = vec![dir.join("page0003a.pnm")];
        std::fs::write(&mine[0], "x").unwrap();
        assert!(renumber_files(&mine).is_err());
        assert!(mine[0].exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
