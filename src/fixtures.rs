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
            let chars = unescape(raw);
            let entry = trim(&chars);
            if let Some(h) = value_after(entry, "sha256:") {
                let h = h.to_ascii_lowercase();
                if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                    f.hashes.insert(h);
                }
            } else if let Some(p) = value_after(entry, "path:")
                && !p.is_empty()
            {
                f.paths.insert(p);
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

/// A line's characters up to its comment, each with whether a backslash
/// escaped it. A backslash keeps the character after it: `\#` is a `#` in
/// a path, not a comment, `\\` a backslash, and `\ ` a space that trimming
/// keeps, at either end of a path.
fn unescape(raw: &str) -> Vec<(char, bool)> {
    let mut out = Vec::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '#' => break,
            '\\' => out.push(chars.next().map_or(('\\', false), |n| (n, true))),
            c => out.push((c, false)),
        }
    }
    out
}

/// `cs` without the whitespace at either end that no backslash escaped.
fn trim(cs: &[(char, bool)]) -> &[(char, bool)] {
    let loose = |&(c, escaped): &(char, bool)| !escaped && c.is_whitespace();
    let start = cs.iter().position(|x| !loose(x)).unwrap_or(cs.len());
    let end = cs.iter().rposition(|x| !loose(x)).map_or(start, |i| i + 1);
    &cs[start..end]
}

/// What follows `prefix` in `cs`, trimmed.
fn value_after(cs: &[(char, bool)], prefix: &str) -> Option<String> {
    let n = prefix.chars().count();
    let head = cs.get(..n)?;
    head.iter()
        .map(|&(c, _)| c)
        .eq(prefix.chars())
        .then(|| trim(&cs[n..]).iter().map(|&(c, _)| c).collect())
}

/// `path` as `unescape` reads it back: `\` and `#` escaped, and so is
/// whitespace at either end, which the reader would otherwise trim.
fn escape(path: &str) -> String {
    let lead = path.len() - path.trim_start().len();
    let tail = path.trim_end().len();
    let mut out = String::with_capacity(path.len());
    for (i, c) in path.char_indices() {
        let edge = i < lead || i >= tail;
        if c == '\\' || c == '#' || (edge && c.is_whitespace()) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The entry that marks `leak`, as written in the file.
pub fn entry(leak: &Leak) -> String {
    match &leak.fingerprint {
        Some(fp) => format!("sha256:{fp}"),
        None => format!("path:{}", escape(&leak.path)),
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
    let mut add = String::new();
    match &existing {
        Some(text) => {
            // Read as `read` would, so that whatever already hides the
            // finding counts, however it is spelled.
            if Fixtures::parse(text).hides(leak) {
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
    fn paths_with_hashes_backslashes_and_edge_spaces_round_trip() {
        let paths = [
            "tests/#1/id_rsa",
            "a #b",
            "a#",
            "#start",
            r"back\slash",
            r"ends\",
            r"\#",
            " lead",
            "trail ",
            "  both\u{a0}",
            "in side",
        ];
        for p in paths {
            let leak = named(p);
            let f = Fixtures::parse(&format!("{}\n", line(&leak)));
            assert!(f.hides(&leak), "{p:?} from {:?}", line(&leak));
            assert_eq!(f.paths.len(), 1, "{p:?}");
        }
        assert_eq!(entry(&named("t/#1 x")), r"path:t/\#1 x");
        assert_eq!(entry(&named(" a ")), r"path:\ a\ ");
    }

    #[test]
    fn append_finds_a_marked_path_with_a_hash() {
        let d = tempfile::tempdir().unwrap();
        let leak = named("tests/#1/id_rsa");
        assert_eq!(append(d.path(), &leak), Ok(true));
        assert!(Fixtures::read(d.path()).hides(&leak));
        assert_eq!(append(d.path(), &leak), Ok(false));
    }

    #[test]
    fn append_counts_an_entry_however_it_is_spelled() {
        let d = tempfile::tempdir().unwrap();
        let fp = hex('a');
        std::fs::write(
            d.path().join(FILE),
            format!("  SHA256:{}\n", fp.to_uppercase()),
        )
        .unwrap();
        // Prefixes are case-sensitive: that line marks nothing.
        assert_eq!(append(d.path(), &content("f", &fp)), Ok(true));
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join(FILE),
            format!("  sha256:  {}#x\n", fp.to_uppercase()),
        )
        .unwrap();
        assert_eq!(append(d.path(), &content("f", &fp)), Ok(false));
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
