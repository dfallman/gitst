//! `.gitst-fixtures`: possible secrets marked as test fixtures, by the
//! SHA-256 of their value or, for filename findings, by path. A committed
//! file at the work tree root, so marks travel with the repository.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

use crate::model::Leak;

pub const FILE: &str = ".gitst-fixtures";
pub const HEADER: &str = "# Test fixtures: possible secrets gitst never reports. One per line.";
/// Larger files are not read, and count as empty.
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fixtures {
    hashes: HashSet<String>,
    paths: HashSet<String>,
}

impl Fixtures {
    /// `sha256:<64 hex>` and `path:<path>` entries; `#` starts a comment.
    /// Any other line is ignored: it can only leave a finding shown.
    pub fn parse(text: &str) -> Fixtures {
        let mut f = Fixtures::default();
        for raw in text.lines() {
            let entry = raw.split('#').next().unwrap_or("").trim();
            if let Some(h) = entry.strip_prefix("sha256:") {
                let h = h.trim().to_ascii_lowercase();
                if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                    f.hashes.insert(h);
                }
            } else if let Some(p) = entry.strip_prefix("path:") {
                let p = p.trim();
                if !p.is_empty() {
                    f.paths.insert(p.to_string());
                }
            }
        }
        f
    }

    /// The work tree's `.gitst-fixtures`. Missing, unreadable, larger than
    /// 1 MiB, or not a regular file (a symlink, say): empty.
    pub fn read(root: &Path) -> Fixtures {
        let path = root.join(FILE);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return Fixtures::default();
        };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Fixtures::default();
        }
        let mut text = String::new();
        let read = std::fs::File::open(&path)
            .and_then(|f| f.take(MAX_BYTES + 1).read_to_string(&mut text));
        match read {
            Ok(n) if n as u64 <= MAX_BYTES => Fixtures::parse(&text),
            _ => Fixtures::default(),
        }
    }

    /// Content findings by value, filename findings by path.
    pub fn hides(&self, leak: &Leak) -> bool {
        match &leak.fingerprint {
            Some(fp) => self.hashes.contains(fp),
            None => self.paths.contains(&leak.path),
        }
    }
}

/// The entry that marks `leak`.
pub fn entry(leak: &Leak) -> String {
    match &leak.fingerprint {
        Some(fp) => format!("sha256:{fp}"),
        None => format!("path:{}", leak.path),
    }
}

/// The entry and a comment naming the rule, the masked snippet and the
/// path, for a person reading the file. Never the raw value.
pub fn line(leak: &Leak) -> String {
    let mut out = format!("{}  # {}", entry(leak), leak.rule);
    if leak.fingerprint.is_some() {
        if let Some(s) = &leak.snippet {
            out.push(' ');
            out.push_str(s);
        }
        out.push(' ');
        out.push_str(&leak.path);
    }
    out
}

/// Appends `line(leak)` to the work tree's `.gitst-fixtures`, creating it
/// with a header. `Ok(false)` when the entry is already there. Refuses a
/// symlink or anything but a regular file.
pub fn append(root: &Path, leak: &Leak) -> Result<bool, String> {
    // A newline in a file name would write an entry of its own.
    if leak.path.chars().any(char::is_control) {
        return Err("path has a control character, not written".into());
    }
    let path = root.join(FILE);
    let existing = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!("{FILE} is a symlink, not written"));
        }
        Ok(m) if !m.is_file() => return Err(format!("{FILE} is not a file, not written")),
        Ok(_) => Some(std::fs::read_to_string(&path).map_err(|e| format!("{FILE}: {e}"))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{FILE}: {e}")),
    };
    let want = entry(leak);
    let mut add = String::new();
    match &existing {
        Some(text) => {
            let present = text
                .lines()
                .any(|l| l.split('#').next().unwrap_or("").trim() == want);
            if present {
                return Ok(false);
            }
            if !text.is_empty() && !text.ends_with('\n') {
                add.push('\n');
            }
        }
        None => {
            add.push_str(HEADER);
            add.push('\n');
        }
    }
    add.push_str(&line(leak));
    add.push('\n');
    let mut opts = OpenOptions::new();
    opts.append(true).create(true);
    // A symlink put there since the check is still refused.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    let mut file = opts.open(&path).map_err(|e| format!("{FILE}: {e}"))?;
    file.write_all(add.as_bytes())
        .map_err(|e| format!("{FILE}: {e}"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Leak, LeakSource};

    fn hex(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn content(path: &str, fp: &str) -> Leak {
        Leak {
            rule: "aws-access-key",
            label: "AWS access key",
            path: path.into(),
            line: Some(3),
            snippet: Some("AKIA••••8KWD".into()),
            fingerprint: Some(fp.into()),
            source: LeakSource::Untracked,
        }
    }

    fn named(path: &str) -> Leak {
        Leak {
            rule: "ssh-private-key",
            label: "SSH private key",
            path: path.into(),
            line: None,
            snippet: None,
            fingerprint: None,
            source: LeakSource::Untracked,
        }
    }

    #[test]
    fn parse_reads_entries_comments_and_ignores_junk() {
        let text = format!(
            "# c\n\n  sha256:{}  # x\npath:tests/id_rsa\nsha256:short\nbogus\n",
            hex('a')
        );
        let f = Fixtures::parse(&text);
        assert!(f.hides(&content("any/file.txt", &hex('a'))));
        assert!(f.hides(&named("tests/id_rsa")));
        assert!(!f.hides(&content("x", "short")));
        assert!(!f.hides(&named("tests/id_rsa.pub")));
        assert!(!f.hides(&content("tests/id_rsa", &hex('b'))));
    }

    #[test]
    fn path_entries_never_hide_content_findings_and_vice_versa() {
        let f = Fixtures::parse(&format!("path:x\nsha256:{}\n", hex('c')));
        assert!(!f.hides(&content("x", &hex('d'))));
        let mut by_name = named("y");
        by_name.fingerprint = None;
        assert!(!f.hides(&by_name));
    }

    #[test]
    fn read_treats_missing_big_and_symlinked_files_as_empty() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(Fixtures::read(d.path()), Fixtures::default());
        std::fs::write(d.path().join(FILE), "x".repeat(MAX_BYTES as usize + 1)).unwrap();
        assert_eq!(Fixtures::read(d.path()), Fixtures::default());
        let good = format!("sha256:{}\n", hex('e'));
        std::fs::write(d.path().join(FILE), &good).unwrap();
        assert!(Fixtures::read(d.path()).hides(&content("f", &hex('e'))));
        #[cfg(unix)]
        {
            let other = tempfile::tempdir().unwrap();
            std::fs::write(other.path().join("real"), &good).unwrap();
            std::fs::remove_file(d.path().join(FILE)).unwrap();
            std::os::unix::fs::symlink(other.path().join("real"), d.path().join(FILE)).unwrap();
            assert_eq!(Fixtures::read(d.path()), Fixtures::default());
        }
    }

    #[test]
    fn append_creates_with_header_then_appends() {
        let d = tempfile::tempdir().unwrap();
        let leak = content("tests/f.txt", &hex('a'));
        assert_eq!(append(d.path(), &leak), Ok(true));
        let text = std::fs::read_to_string(d.path().join(FILE)).unwrap();
        assert_eq!(text, format!("{HEADER}\n{}\n", line(&leak)));
        assert_eq!(append(d.path(), &leak), Ok(false));
        assert_eq!(std::fs::read_to_string(d.path().join(FILE)).unwrap(), text);
        let other = named("keys/id_rsa");
        assert_eq!(append(d.path(), &other), Ok(true));
        assert!(
            std::fs::read_to_string(d.path().join(FILE))
                .unwrap()
                .ends_with(&format!("{}\n{}\n", line(&leak), line(&other)))
        );
    }

    #[test]
    fn append_adds_missing_trailing_newline() {
        let d = tempfile::tempdir().unwrap();
        let first = format!("sha256:{}", hex('b'));
        std::fs::write(d.path().join(FILE), &first).unwrap();
        let leak = content("tests/f.txt", &hex('a'));
        assert_eq!(append(d.path(), &leak), Ok(true));
        assert_eq!(
            std::fs::read_to_string(d.path().join(FILE)).unwrap(),
            format!("{first}\n{}\n", line(&leak))
        );
    }

    #[test]
    fn append_refuses_symlink_and_directory() {
        let leak = content("tests/f.txt", &hex('a'));
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(FILE)).unwrap();
        assert_eq!(
            append(d.path(), &leak),
            Err(".gitst-fixtures is not a file, not written".to_string())
        );
        #[cfg(unix)]
        {
            let d = tempfile::tempdir().unwrap();
            let target = d.path().join("target");
            std::os::unix::fs::symlink(&target, d.path().join(FILE)).unwrap();
            assert_eq!(
                append(d.path(), &leak),
                Err(".gitst-fixtures is a symlink, not written".to_string())
            );
            assert!(!target.exists());
        }
    }

    #[test]
    fn append_refuses_paths_with_control_characters() {
        let d = tempfile::tempdir().unwrap();
        let sneaky = named(&format!("x\nsha256:{}", hex('9')));
        assert_eq!(
            append(d.path(), &sneaky),
            Err("path has a control character, not written".to_string())
        );
        assert!(!d.path().join(FILE).exists());
    }

    #[test]
    fn line_holds_no_raw_value() {
        let fp = hex('f');
        assert_eq!(
            line(&content("tests/f.txt", &fp)),
            format!("sha256:{fp}  # aws-access-key AKIA••••8KWD tests/f.txt")
        );
        assert_eq!(
            line(&named("keys/id_ed25519")),
            "path:keys/id_ed25519  # ssh-private-key"
        );
        assert_eq!(entry(&named("keys/id_ed25519")), "path:keys/id_ed25519");
    }
}
