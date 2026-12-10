//! `GitBackend` implemented by running the `git` command.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::guard::Guard;
use super::leakscan::{LeakScanConfig, LeakScanner, MAX_SCANNED_COMMITS};
use super::parse::{
    self, BRANCH_FORMAT, CONFIG_LIST, ConfigEntry, LOG_FORMAT, REFLOG_FORMAT, STASH_FORMAT,
};
use super::{FetchError, GitBackend, GitError, Repo, SnapshotOpts, classify_fetch_stderr};
use crate::model::{
    CommitDetail, Counts, DetailData, DetailReq, DiffBlock, DiffKind, DiffLine, Head, Leak,
    NO_UPSTREAM, OUTGOING_COMMITS, OUTGOING_FILES, Outgoing, OutgoingFile, RepoOp, Snapshot,
    Upstream,
};
use crate::write::{Coverage, WriteError, WriteOp, WriteOutcome};

/// Largest untracked file whose lines are counted for the `+N` column.
const MAX_COUNTED_FILE: u64 = 1 << 20;
/// How long a stopped git command gets to clean up and exit before it is
/// killed.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// Longest any git command other than fetch may run. Generous, since a cold
/// `git status` in a very large repository can take many seconds.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Commits listed on each side of a branch detail.
const BRANCH_LOG: usize = 50;
/// Upper bound on remote-tracking reflogs read per refresh.
const MAX_REMOTE_REFLOGS: usize = 10;
/// Most output read from one git command. A command that writes more is
/// stopped, so no output can take the memory gitst has.
const MAX_OUTPUT: usize = 256 << 20;
/// Most of a diff read for a detail view; more could not be read anyway.
const MAX_SHOWN_DIFF: usize = 16 << 20;
/// Most patch text the secret scan reads in one command.
const MAX_PATCH: usize = 64 << 20;
/// Most of stderr kept; only its first line is ever shown.
const MAX_STDERR: usize = 64 << 10;

/// A `git` command that can never take optional locks, prompt, or colour
/// its output, whatever the user's configuration says. It does not guard
/// against the repository's config; see `CliBackend::command`.
pub(crate) fn base_command(cwd: &Path) -> Command {
    let mut c = plain_command(cwd);
    c.arg("--no-optional-locks").env("GIT_OPTIONAL_LOCKS", "0");
    c
}

/// What every git command gitst runs shares: paths are never patterns,
/// nothing prompts or colours, output is in English, and stdin is closed.
/// Reads add the no-locks flags (`base_command`); writes need the locks.
pub(crate) fn plain_command(cwd: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("--literal-pathspecs")
        .arg("-C")
        .arg(cwd)
        .args([
            "-c",
            "color.ui=false",
            "-c",
            "color.diff=false",
            "-c",
            "diff.suppressBlankEmpty=false",
            "-c",
            "core.quotePath=false",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        // A partial clone's status or diff fetches a missing blob itself;
        // not from a refresh (git 2.45 and newer).
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    c
}

pub struct CliBackend {
    pub(super) repo: Repo,
    timeout: Duration,
    leaks: LeakScanner,
    /// Overrides from the config read by the last snapshot.
    guard: Mutex<Arc<Guard>>,
    /// Submodule config files as last read, so that a refresh runs git
    /// only for one that changed.
    submodule_configs: Mutex<HashMap<PathBuf, CachedConfig>>,
    /// Set by `stop`: gitst is quitting.
    stop: AtomicBool,
}

impl CliBackend {
    pub fn new(repo: Repo) -> Self {
        CliBackend {
            repo,
            timeout: GIT_TIMEOUT,
            leaks: LeakScanner::new(LeakScanConfig::default()),
            guard: Mutex::default(),
            submodule_configs: Mutex::default(),
            stop: AtomicBool::new(false),
        }
    }

    /// Sets how long git commands other than fetch may run.
    pub fn with_timeout(self, timeout: Duration) -> Self {
        CliBackend { timeout, ..self }
    }

    /// Sets whether and where to look for possible secrets.
    pub fn with_leak_scan(self, cfg: LeakScanConfig) -> Self {
        CliBackend {
            leaks: LeakScanner::new(cfg),
            ..self
        }
    }

    /// A fresh secret scan of what is staged now.
    pub fn scan_staged(&self) -> (Vec<Leak>, Coverage) {
        let (found, coverage) = self
            .leaks
            .staged_now(&|args| self.git_capped(args, MAX_PATCH));
        (self.leaks.filter(&self.repo.root, found), coverage)
    }

    /// A fresh secret scan of exactly these commits, newest first.
    pub fn scan_range(&self, oids: &[String]) -> (Vec<Leak>, Coverage) {
        let (found, coverage) = self
            .leaks
            .range(&|args| self.git_capped(args, MAX_PATCH), oids);
        (self.leaks.filter(&self.repo.root, found), coverage)
    }

    fn guard(&self) -> Arc<Guard> {
        self.guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// A git command that runs no program the repository's config names.
    pub(crate) fn command(&self) -> Command {
        let mut cmd = base_command(&self.repo.root);
        self.guard().apply(&mut cmd);
        cmd
    }

    /// Runs git and returns stdout; a non-zero exit becomes the first stderr
    /// line. A command still running after the timeout is stopped, so one
    /// wedged call cannot hold up every later snapshot and detail.
    pub(crate) fn git(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        self.run(self.command(), args, MAX_OUTPUT)
    }

    /// `git` with at most `cap` bytes of output; past it the command is
    /// stopped and fails with `GitError::too_large`.
    fn git_capped(&self, args: &[&str], cap: usize) -> Result<Vec<u8>, GitError> {
        self.run(self.command(), args, cap)
    }

    /// What a push of HEAD would send, read as the browse view needs it:
    /// to the target `P` would push to, over the same range it counts.
    /// `None` when there is nowhere to push.
    fn outgoing_detail(&self) -> Result<Option<Outgoing>, GitError> {
        let guarded = |args: &[&str]| self.git(args);
        let line = |args: &[&str]| self.git(args).map(trimmed);
        let Some(oid) = line(&["rev-parse", "--verify", "-q", "HEAD"])
            .ok()
            .filter(|o| !o.is_empty())
        else {
            return Ok(None);
        };
        let exists =
            |rev: &str| line(&["rev-parse", "--verify", "-q", rev]).is_ok_and(|o| !o.is_empty());
        let raw = |args: &[&str]| {
            self.git(args)
                .map(|o| String::from_utf8_lossy(&o).into_owned())
                .map_err(|e| WriteError {
                    summary: e.message,
                    output: String::new(),
                })
        };
        let pushed_to = line(&["symbolic-ref", "-q", "HEAD"]).ok().and_then(|full| {
            let local = full.strip_prefix("refs/heads/")?;
            super::write::push_target_with(local, &raw).ok()
        });
        // As `prepare_push` reads it; the upstream only where it refuses.
        let tracked = match &pushed_to {
            Some((remote, branch, tracking)) => {
                exists(tracking).then(|| (format!("{remote}/{branch}"), tracking.clone()))
            }
            None => line(&["rev-parse", "--abbrev-ref", "@{upstream}"])
                .ok()
                .filter(|_| exists("@{upstream}"))
                .map(|target| (target, "@{upstream}".to_string())),
        };
        if let Some((target, tracking)) = tracked {
            let base = tracking_base(&guarded, &tracking, &oid)?;
            return outgoing(&guarded, &target, &base, &oid, &tracking).map(Some);
        }
        if line(&["remote"])?.is_empty() {
            return Ok(None);
        }
        let unpushed = line(&["rev-list", "--topo-order", &oid, "--not", "--remotes"])?;
        let target = pushed_to.map_or_else(
            || NO_UPSTREAM.to_string(),
            |(remote, branch, _)| format!("{remote}/{branch}"),
        );
        let base = match unpushed.lines().last() {
            Some(oldest) => new_branch_base(&guarded, oldest)?,
            None => oid.clone(),
        };
        outgoing(&guarded, &target, &base, &oid, "--remotes").map(Some)
    }

    fn run(&self, mut cmd: Command, args: &[&str], cap: usize) -> Result<Vec<u8>, GitError> {
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Its own group, so a stop reaches hooks and helpers too.
            cmd.process_group(0);
        }
        let name = subcommand(args);
        let cancelled = || GitError::new(format!("git {name} cancelled"));
        if self.stop.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        let (status, stdout, stderr) =
            match run_bounded(&mut cmd, self.timeout, Some(&self.stop), cap, false, None) {
                Ok(Run::Exited {
                    status,
                    stdout,
                    stderr,
                }) => (status, stdout, stderr),
                Ok(Run::TooLarge) => return Err(GitError::too_large(name)),
                Ok(Run::Cancelled) => return Err(cancelled()),
                Ok(Run::TimedOut) => return Err(GitError::new(format!("git {name} timed out"))),
                Err(e) => return Err(GitError::new(format!("git: {e}"))),
            };
        if status.success() {
            Ok(stdout)
        } else {
            let err = String::from_utf8_lossy(&stderr);
            let line = err
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("git failed");
            Err(GitError::new(line.trim_start_matches("fatal: ")))
        }
    }

    /// Every config entry with its scope. `git config` runs nothing, so it
    /// needs no guard; and with one, the overrides would list as the user's
    /// own. Fails on a git before 2.26, which has no `--show-scope`.
    fn read_config(&self) -> Result<Vec<ConfigEntry>, GitError> {
        self.run(base_command(&self.repo.root), &CONFIG_LIST, MAX_OUTPUT)
            .map(|raw| parse::parse_config(&raw))
    }

    /// Config of the submodules' repositories, whose git runs inside a
    /// status with the same overrides. Covers git directories under
    /// `modules/` and the submodules `.gitmodules` lists. Also returns why
    /// one of those files could not be read, if one could not: the guard
    /// then goes without it, and a submodule's filters may run.
    fn submodule_config(&self) -> (Vec<ConfigEntry>, Option<String>) {
        let mut files = Vec::new();
        let mut error = None;
        find_configs(&self.repo.common_dir.join("modules"), 0, &mut files);
        let gitmodules = self.repo.root.join(".gitmodules");
        if gitmodules.is_file() {
            let listed = self
                .run(
                    base_command(&self.repo.root),
                    &["config", "--file", ".gitmodules", "--list", "-z"],
                    MAX_OUTPUT,
                )
                .unwrap_or_else(|e| {
                    error = Some(format!(".gitmodules: {}", e.message));
                    Vec::new()
                });
            for entry in listed.split(|b| *b == 0) {
                let entry = String::from_utf8_lossy(entry);
                if let Some((key, path)) = entry.split_once('\n')
                    && key.starts_with("submodule.")
                    && key.ends_with(".path")
                {
                    let git_dir = self.repo.root.join(path).join(".git");
                    if git_dir.is_dir() {
                        files.extend(
                            ["config", "config.worktree"]
                                .map(|f| git_dir.join(f))
                                .into_iter()
                                .filter(|f| f.is_file()),
                        );
                    }
                }
            }
        }
        let read = |f: &Path| {
            let f = f.to_string_lossy();
            let f = if cfg!(windows) {
                without_verbatim_prefix(&f)
            } else {
                Cow::Borrowed(&*f)
            };
            let args = [
                "config",
                "--file",
                &f,
                "--includes",
                "--list",
                "--show-scope",
                "-z",
            ];
            self.run(base_command(&self.repo.root), &args, MAX_OUTPUT)
                .map(|raw| parse::parse_config(&raw))
        };
        let mut cache = self
            .submodule_configs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (entries, unread) = cached_configs(&mut cache, files, &read);
        let unread = unread.map(|(f, e)| {
            let f = f.strip_prefix(&self.repo.root).unwrap_or(&f);
            format!("{}: {e}", f.display())
        });
        (entries, error.or(unread))
    }

    /// Reads the config and replaces the overrides every later command
    /// gets. Returns the config, and why it, or a submodule's, could not be
    /// read if it could not: the guard then has only its defaults, or goes
    /// without that submodule's config.
    fn refresh_guard(&self) -> (Vec<ConfigEntry>, Option<String>) {
        let (config, error) = match self.read_config() {
            Ok(config) => (config, None),
            Err(e) => (Vec::new(), Some(e.message)),
        };
        let (submodules, submodule_error) = self.submodule_config();
        let guard = Guard::new(&config, &submodules, &Guard::env);
        *self.guard.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(guard);
        (config, error.or(submodule_error))
    }

    /// Commits on a local branch or HEAD that no remote-tracking ref
    /// has, newest first, or `None` if git could not say. Not
    /// `@{upstream}..HEAD`: a commit pushed to another branch, or merged in
    /// from one, is already out, whatever the upstream says; and one on
    /// another branch is as close to a push. Without a remote, that is
    /// every commit, so a remote added later finds them scanned; the cap is
    /// then the normal state of a history, and `has_remote` false keeps it
    /// out of `errors`.
    fn unpushed(
        &self,
        unborn: bool,
        has_remote: bool,
        errors: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        // One more than is scanned, to tell whether any were left out.
        let n = format!("-n{}", MAX_SCANNED_COMMITS + 1);
        let mut args = vec!["rev-list", n.as_str(), "--branches"];
        if !unborn {
            args.push("HEAD");
        }
        args.extend(["--not", "--remotes"]);
        match self.git(&args) {
            Ok(out) => {
                let mut oids: Vec<String> = String::from_utf8_lossy(&out)
                    .lines()
                    .map(str::to_string)
                    .collect();
                let over = oids.len() > MAX_SCANNED_COMMITS;
                oids.truncate(MAX_SCANNED_COMMITS);
                if over && has_remote {
                    errors.push(format!(
                        "only the newest {MAX_SCANNED_COMMITS} unpushed commits"
                    ));
                }
                Some(oids)
            }
            Err(e) => {
                errors.push(e.message);
                None
            }
        }
    }

    fn op_state(&self) -> Option<RepoOp> {
        let g = &self.repo.git_dir;
        let read_num = |p: &str| -> Option<u32> {
            std::fs::read_to_string(g.join(p)).ok()?.trim().parse().ok()
        };
        if g.join("rebase-merge").is_dir() {
            Some(RepoOp::Rebase {
                step: read_num("rebase-merge/msgnum"),
                total: read_num("rebase-merge/end"),
            })
        } else if g.join("rebase-apply").is_dir() {
            Some(RepoOp::Rebase {
                step: read_num("rebase-apply/next"),
                total: read_num("rebase-apply/last"),
            })
        } else if g.join("MERGE_HEAD").exists() {
            Some(RepoOp::Merge)
        } else if g.join("CHERRY_PICK_HEAD").exists() {
            Some(RepoOp::CherryPick)
        } else if g.join("REVERT_HEAD").exists() {
            Some(RepoOp::Revert)
        } else if g.join("BISECT_LOG").exists() {
            Some(RepoOp::Bisect)
        } else {
            None
        }
    }

    /// Staged and unstaged diffs of one path, or its contents when untracked.
    fn file_detail(&self, path: &str) -> Result<DetailData, GitError> {
        let diff = |cached: bool| {
            // `--no-textconv`: a diff driver is a command from config.
            let mut args = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
            if cached {
                args.push("--cached");
            }
            args.extend(["--", path]);
            shown_diff(self.git_capped(&args, MAX_SHOWN_DIFF))
        };
        let mut blocks = nonempty_block(DiffBlock::STAGED.into(), diff(true)?);
        blocks.extend(nonempty_block(DiffBlock::UNSTAGED.into(), diff(false)?));
        let size = std::fs::metadata(self.repo.root.join(path))
            .map(|m| m.len())
            .ok();
        for line in blocks.iter_mut().flat_map(|b| b.lines.iter_mut()) {
            if line.kind == DiffKind::Meta && line.text.starts_with("Binary files") {
                line.text = match size {
                    Some(s) => format!("binary file changed · {}", human_size(s)),
                    None => "binary file changed".into(),
                };
            }
        }
        if blocks.is_empty() && self.git(&["ls-files", "-z", "--", path])?.is_empty() {
            blocks = nonempty_block(DiffBlock::UNTRACKED.into(), self.untracked_lines(path));
        }
        let filtered = !blocks.is_empty() && self.filtered(path);
        Ok(DetailData::File { blocks, filtered })
    }

    /// Whether `path` has a `filter` attribute. Reading it runs nothing;
    /// a failed read counts as filtered.
    fn filtered(&self, path: &str) -> bool {
        // `-z`: `<path> NUL filter NUL <value> NUL`.
        let Ok(out) = self.git(&["check-attr", "-z", "filter", "--", path]) else {
            return true;
        };
        let value = out.split(|b| *b == 0).nth(2).unwrap_or_default();
        !matches!(value, b"unspecified" | b"unset")
    }

    fn untracked_lines(&self, rel: &str) -> Vec<DiffLine> {
        let path = self.repo.root.join(rel);
        // Links, directories and special files are described, not read: a
        // FIFO or a link to /dev/zero would block or never end.
        // `read_regular` checks again on the file it opens.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return Vec::new();
        };
        let meta_line = |text: String| {
            vec![DiffLine {
                kind: DiffKind::Meta,
                text,
            }]
        };
        if meta.is_symlink() {
            let target = std::fs::read_link(&path)
                .map(|t| t.display().to_string())
                .unwrap_or_default();
            return meta_line(format!("symlink → {target}"));
        }
        if meta.is_dir() {
            return meta_line("directory".into());
        }
        if !meta.is_file() {
            return meta_line("not a regular file".into());
        }
        let bytes = match read_regular(&path, MAX_COUNTED_FILE) {
            FileRead::Contents(bytes) => bytes,
            FileRead::TooLarge(size) => {
                return meta_line(format!("large file · {}", human_size(size)));
            }
            // It changed after the check above.
            FileRead::NotRegular => return meta_line("not a regular file".into()),
        };
        let size = bytes.len() as u64;
        match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => text
                .lines()
                .map(|l| DiffLine {
                    kind: DiffKind::Add,
                    text: l.replace('\t', "    "),
                })
                .collect(),
            _ => meta_line(format!("binary · {}", human_size(size))),
        }
    }

    /// `git fetch` as run in the background, with the overrides `guard`
    /// gives for a fetch.
    pub(crate) fn fetch_command(&self, prune: bool, guard: &Guard) -> Command {
        let mut cmd = base_command(&self.repo.root);
        guard.apply_fetch(&mut cmd);
        // No askpass helper, GUI credential manager or ssh passphrase dialog
        // may pop up for a fetch the user did not start.
        cmd.args(["-c", "credential.interactive=false", "fetch", "--quiet"])
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GCM_INTERACTIVE", "never");
        // The remote's own `upload-pack` runs here for a local remote.
        // Submodules have their own config, and maintenance its own hooks;
        // a background fetch starts neither.
        cmd.args([
            "--upload-pack=git-upload-pack",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
        ]);
        if prune {
            cmd.arg("--prune");
        }
        cmd.stdout(Stdio::null()).stderr(Stdio::piped());
        cmd
    }

    /// An untracked file's `+N` count, and, with `text`, its contents for
    /// the leak scan when it is small and not binary.
    fn read_untracked(&self, rel: &str, text: bool) -> (Counts, Option<String>) {
        let FileRead::Contents(bytes) = read_regular(&self.repo.root.join(rel), MAX_COUNTED_FILE)
        else {
            return (Counts::Unknown, None);
        };
        if bytes.contains(&0) {
            return (Counts::Binary, None);
        }
        let newlines = bytes.iter().filter(|b| **b == b'\n').count();
        let trailing = !bytes.is_empty() && !bytes.ends_with(b"\n");
        let counts = Counts::lines((newlines + trailing as usize) as u32, 0);
        let text = text.then(|| String::from_utf8_lossy(&bytes).into_owned());
        (counts, text)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FileRead {
    Contents(Vec<u8>),
    /// Over the cap; the size seen, which may be the cap plus one if the
    /// file grew while being read.
    TooLarge(u64),
    /// Missing, unreadable, a directory, a link or a special file.
    NotRegular,
}

/// Reads a regular file of at most `cap` bytes without following a link or
/// waiting on a FIFO or device. Every check is made on the opened file, so
/// swapping `path` for a link or FIFO after an earlier look cannot block
/// the caller.
fn read_regular(path: &Path, cap: u64) -> FileRead {
    let Ok(file) = open_no_follow(path) else {
        return FileRead::NotRegular;
    };
    match file.metadata() {
        Ok(m) if !m.is_file() => return FileRead::NotRegular,
        Ok(m) if m.len() > cap => return FileRead::TooLarge(m.len()),
        Ok(_) => {}
        Err(_) => return FileRead::NotRegular,
    }
    let mut bytes = Vec::new();
    match file.take(cap + 1).read_to_end(&mut bytes) {
        Ok(n) if n as u64 > cap => FileRead::TooLarge(n as u64),
        Ok(_) => FileRead::Contents(bytes),
        Err(_) => FileRead::NotRegular,
    }
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // Without O_NONBLOCK, opening a FIFO waits for a writer.
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
}

#[cfg(windows)]
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // Opens a link itself, which then does not pass as a regular file.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// A config file's entries as last read, and the size and modification
/// time it had then.
struct CachedConfig {
    len: u64,
    mtime: Option<SystemTime>,
    entries: Vec<ConfigEntry>,
}

/// The entries of `files`, in order, reading with `read` only a file that
/// is new or whose size or modification time moved since it was last
/// read. Files no longer listed leave the cache. A file that could not be
/// read is left out and not cached, so the next call tries it again; the
/// first such file comes back with why.
fn cached_configs(
    cache: &mut HashMap<PathBuf, CachedConfig>,
    files: Vec<PathBuf>,
    read: &dyn Fn(&Path) -> Result<Vec<ConfigEntry>, GitError>,
) -> (Vec<ConfigEntry>, Option<(PathBuf, String)>) {
    cache.retain(|p, _| files.contains(p));
    let mut out = Vec::new();
    let mut error = None;
    for f in files {
        let Ok(meta) = std::fs::metadata(&f) else {
            cache.remove(&f);
            continue;
        };
        let (len, mtime) = (meta.len(), meta.modified().ok());
        let fresh = cache
            .get(&f)
            .is_some_and(|c| c.len == len && c.mtime == mtime);
        if !fresh {
            let entries = match read(&f) {
                Ok(entries) => entries,
                Err(e) => {
                    cache.remove(&f);
                    error.get_or_insert((f, e.message));
                    continue;
                }
            };
            cache.insert(
                f.clone(),
                CachedConfig {
                    len,
                    mtime,
                    entries,
                },
            );
        }
        out.extend(cache[&f].entries.iter().cloned());
    }
    (out, error)
}

/// `path` without the `\\?\` that `canonicalize` puts in front of it on
/// Windows. Git for Windows will not open a path with a `?` in it (it can
/// still change into one), so a `--file` with the prefix reads nothing.
/// `\\?\UNC\server\share` goes back to `\\server\share`.
fn without_verbatim_prefix(path: &str) -> Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        Cow::Owned(format!(r"\\{rest}"))
    } else {
        Cow::Borrowed(path.strip_prefix(r"\\?\").unwrap_or(path))
    }
}

/// Collects `config` and `config.worktree` files of the git directories
/// under `dir`, a `modules/` directory, which nest for nested submodules.
fn find_configs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    const MAX_DEPTH: usize = 32;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        // Not followed: a link could lead anywhere, or in a circle.
        let Ok(kind) = e.file_type() else {
            continue;
        };
        let name = e.file_name();
        if kind.is_dir()
            && depth < MAX_DEPTH
            && !matches!(name.to_str(), Some("objects" | "refs" | "logs"))
        {
            find_configs(&e.path(), depth + 1, out);
        } else if kind.is_file() && matches!(name.to_str(), Some("config" | "config.worktree")) {
            out.push(e.path());
        }
    }
}

/// Runs git and returns stdout: a guarded read for browsing, a plain one
/// for a push plan.
pub(crate) type Runner<'a> = &'a dyn Fn(&[&str]) -> Result<Vec<u8>, GitError>;

fn trimmed(raw: Vec<u8>) -> String {
    String::from_utf8_lossy(&raw).trim().to_string()
}

/// The base of the range a new branch would send: the first parent of its
/// oldest commit, or the empty tree for a root commit.
pub(crate) fn new_branch_base(git: Runner, oldest: &str) -> Result<String, GitError> {
    match git(&["rev-parse", "--verify", "-q", &format!("{oldest}^1")]) {
        Ok(parent) => Ok(trimmed(parent)),
        // A root commit has no parent: `-q` makes that a silent exit 1.
        Err(e) if silent_exit(&e) => empty_tree(git),
        Err(e) => Err(e),
    }
}

/// `run`'s error for a git that exited non-zero without a word, which is
/// how `-q` and `merge-base` say "no such thing".
fn silent_exit(e: &GitError) -> bool {
    e.message == "git failed"
}

/// The empty tree's id, hashed rather than hardcoded as the repository's
/// hash may not be SHA-1. `/dev/null` is read as an empty file; Git for
/// Windows maps it to `nul`.
fn empty_tree(git: Runner) -> Result<String, GitError> {
    git(&["hash-object", "-t", "tree", "/dev/null"]).map(trimmed)
}

/// The base of a push over an existing tracking ref: where the two sides
/// part, so remote-only changes don't show up reversed. The empty tree
/// when they share no history.
pub(crate) fn tracking_base(git: Runner, tracking: &str, oid: &str) -> Result<String, GitError> {
    match git(&["merge-base", tracking, oid]) {
        Ok(out) => {
            let base = trimmed(out);
            if base.is_empty() {
                empty_tree(git)
            } else {
                Ok(base)
            }
        }
        // No common history is a silent exit 1; a timeout or a cancel is
        // not that, and must not turn into "everything is outgoing".
        Err(e) if silent_exit(&e) => empty_tree(git),
        Err(e) => Err(e),
    }
}

/// What a push of `oid` over `base` would send. `base` is a commit, or the
/// empty tree when the whole history goes out; the files are its diff to
/// `oid`. The commits are those of `oid` not reachable from `not` (the
/// tracking ref, or `--remotes` for a new branch), exactly as
/// `prepare_push` counts them: past a criss-cross merge, everything past
/// one merge base would list more.
pub(crate) fn outgoing(
    git: Runner,
    target: &str,
    base: &str,
    oid: &str,
    not: &str,
) -> Result<Outgoing, GitError> {
    let with = |head: &[&str]| {
        let mut args: Vec<&str> = head.to_vec();
        args.extend([oid, "--not", not, "--"]);
        git(&args)
    };
    let fmt = format!("--format={LOG_FORMAT}");
    let n = format!("-n{OUTGOING_COMMITS}");
    // The push path's git is plain: `log.showSignature` would put text
    // ahead of each commit's fields.
    let commits = parse::parse_log(&with(&["log", "--no-show-signature", &n, &fmt])?);
    let commit_total = trimmed(with(&["rev-list", "--count"])?)
        .parse()
        .unwrap_or(commits.len());
    let diff = |mode: &str| {
        git(&[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            mode,
            "-z",
            base,
            oid,
            "--",
        ])
    };
    let stats = parse::parse_numstat(&diff("--numstat")?);
    let names = diff("--name-status")?;
    let mut fields = names.split(|b| *b == 0).map(String::from_utf8_lossy);
    let mut status = HashMap::new();
    while let (Some(code), Some(path)) = (fields.next(), fields.next()) {
        status.insert(path.into_owned(), code.chars().next().unwrap_or('M'));
    }
    let (mut added, mut removed) = (0, 0);
    for (_, counts) in &stats {
        if let Some((a, r)) = counts.known() {
            added += u64::from(a);
            removed += u64::from(r);
        }
    }
    let file_total = stats.len();
    let files = stats
        .into_iter()
        .take(OUTGOING_FILES)
        .map(|(path, counts)| OutgoingFile {
            status: status.get(&path).copied().unwrap_or('M'),
            path,
            counts,
        })
        .collect();
    Ok(Outgoing {
        target: target.to_string(),
        base: base.to_string(),
        oid: oid.to_string(),
        commits,
        commit_total,
        files,
        file_total,
        added,
        removed,
    })
}

/// A diff for a detail view, or a line saying it is too large to show.
fn shown_diff(out: Result<Vec<u8>, GitError>) -> Result<Vec<DiffLine>, GitError> {
    match out {
        Ok(raw) => Ok(parse::parse_diff(&raw)),
        Err(e) if e.is_too_large() => Ok(vec![DiffLine {
            kind: DiffKind::Meta,
            text: format!(
                "diff too large to show · over {}",
                human_size(MAX_SHOWN_DIFF as u64)
            ),
        }]),
        Err(e) => Err(e),
    }
}

fn nonempty_block(title: String, lines: Vec<DiffLine>) -> Vec<DiffBlock> {
    if lines.is_empty() {
        Vec::new()
    } else {
        vec![DiffBlock { title, lines }]
    }
}

pub(crate) fn human_size(bytes: u64) -> String {
    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;
    const TB: u64 = 1 << 40;
    let scaled = |unit: u64, name: &str| format!("{:.1} {name}", bytes as f64 / unit as f64);
    match bytes {
        b if b < KB => format!("{b} B"),
        b if b < MB => format!("{} KB", b.div_ceil(KB)),
        b if b < GB => scaled(MB, "MB"),
        b if b < TB => scaled(GB, "GB"),
        _ => scaled(TB, "TB"),
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

impl GitBackend for CliBackend {
    fn repo(&self) -> &Repo {
        &self.repo
    }

    fn snapshot(&self, opts: &SnapshotOpts) -> Result<Snapshot, GitError> {
        let (entries, config_error) = self.refresh_guard();
        let config = parse::parse_repo_config(&entries);
        let raw = self.git(&[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--show-stash",
            config.untracked_mode,
        ])?;
        let (header, mut changes) = parse::parse_status(&raw);

        let head = match (&header.oid, &header.head) {
            (None, Some(b)) => Head::Unborn(b.clone()),
            (Some(oid), None) => Head::Detached(oid.chars().take(7).collect()),
            (_, Some(b)) => Head::Branch(b.clone()),
            (None, None) => Head::Detached(String::new()),
        };
        let unborn = matches!(head, Head::Unborn(_));

        let leak_on = self.leaks.enabled();
        let git = |args: &[&str]| self.git_capped(args, MAX_PATCH);
        let mut leaks = Vec::new();
        // Parts of the secret scan that could not run.
        let mut scan_errors = Vec::new();
        // Paths left out stay `Counts::Unknown`, which shows as blank.
        let counted = changes.len() <= opts.numstat_max_files;
        if counted {
            let unstaged = self.git(&["diff", "--no-ext-diff", "--no-textconv", "--numstat", "-z"]);
            let staged = self.git(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--cached",
                "--numstat",
                "-z",
            ]);
            // Half a count would be wrong, so both diffs or neither.
            let mut counts: HashMap<String, Counts> = HashMap::new();
            if let (Ok(unstaged), Ok(staged)) = (unstaged, staged) {
                for (path, n) in parse::parse_numstat(&unstaged)
                    .into_iter()
                    .chain(parse::parse_numstat(&staged))
                {
                    let e = counts.entry(path).or_insert(Counts::lines(0, 0));
                    *e = e.plus(n);
                }
            }
            for c in &mut changes {
                if let Some(n) = counts.get(&c.path) {
                    c.counts = *n;
                } else if c.untracked() {
                    let (n, text) = self.read_untracked(&c.path, leak_on);
                    c.counts = n;
                    if let Some(text) = text {
                        leaks.extend(self.leaks.untracked_file(&c.path, &text));
                    }
                }
            }
        }
        // Past the numstat limit only file names are checked.
        let leak_scan_skipped = (leak_on && !counted).then_some(changes.len());
        if leak_on {
            leaks.extend(
                self.leaks
                    .worktree(&git, &changes, counted, &mut scan_errors),
            );
        }

        changes.sort_by(|a, b| {
            b.conflicted()
                .cmp(&a.conflicted())
                .then_with(|| a.path.cmp(&b.path))
        });
        let changes_omitted = changes.len().saturating_sub(opts.max_changes);
        changes.truncate(opts.max_changes);
        for c in &mut changes {
            c.modified = std::fs::symlink_metadata(self.repo.root.join(&c.path))
                .and_then(|m| m.modified())
                .ok();
        }

        let upstream = header.upstream.clone().map(|name| Upstream {
            name,
            ahead: header.ahead,
            behind: header.behind,
        });

        let mut commits = Vec::new();
        if !unborn {
            let n = format!("-n{}", opts.commits);
            let fmt = format!("--format={LOG_FORMAT}");
            commits = parse::parse_log(&self.git(&["log", &n, &fmt, "HEAD"])?);
            if upstream.is_some()
                && let Ok(out) = self.git(&["rev-list", "-n500", "@{upstream}..HEAD"])
            {
                let ahead: BTreeSet<String> = String::from_utf8_lossy(&out)
                    .lines()
                    .map(str::to_string)
                    .collect();
                for c in &mut commits {
                    c.unpushed = ahead.contains(&c.oid);
                }
            }
        }

        let branches = self
            .git(&[
                "for-each-ref",
                "--sort=-committerdate",
                &format!("--format={BRANCH_FORMAT}"),
                "refs/heads",
            ])
            .map(|o| parse::parse_branches(&o))
            .unwrap_or_default();

        let stashes = if header.stash > 0 {
            self.git(&["stash", "list", &format!("--format={STASH_FORMAT}")])
                .map(|o| parse::parse_stashes(&o))
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let reflog_fmt = format!("--format={REFLOG_FORMAT}");
        let mut reflog = Vec::new();
        if !unborn
            && let Ok(out) = self.git(&["log", "-g", "--date=unix", "-n50", &reflog_fmt, "HEAD"])
        {
            reflog.extend(parse::parse_reflog("HEAD", &out));
        }
        let mut upstreams: Vec<&str> = Vec::new();
        if let Some(u) = &upstream {
            upstreams.push(&u.name);
        }
        for b in &branches {
            if let Some(u) = &b.upstream
                && !upstreams.contains(&u.as_str())
            {
                upstreams.push(u);
            }
        }
        for u in upstreams.into_iter().take(MAX_REMOTE_REFLOGS) {
            let refname = format!("refs/remotes/{u}");
            if let Ok(out) = self.git(&["log", "-g", "--date=unix", "-n20", &reflog_fmt, &refname])
            {
                reflog.extend(parse::parse_reflog(&refname, &out));
            }
        }

        if leak_on {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            self.leaks.recent_pushes(&git, now, &mut scan_errors);
            let unpushed = self.unpushed(unborn, config.has_remote, &mut scan_errors);
            leaks.extend(
                self.leaks
                    .commits(&git, unpushed.as_deref(), &mut scan_errors),
            );
        }

        let tag = if unborn {
            None
        } else {
            self.git(&["describe", "--tags", "--long"])
                .ok()
                .and_then(|o| parse::parse_describe(&String::from_utf8_lossy(&o)))
        };

        let index_lock_age =
            mtime(&self.repo.git_dir.join("index.lock")).map(|t| t.elapsed().unwrap_or_default());
        let leaks = self.leaks.filter(&self.repo.root, leaks);

        Ok(Snapshot {
            head,
            oid: header.oid,
            upstream,
            op: self.op_state(),
            changes,
            changes_omitted,
            commits,
            branches,
            stashes,
            reflog,
            tag,
            stash_count: header.stash,
            index_lock_age,
            // FETCH_HEAD is per worktree, like HEAD.
            last_fetch: mtime(&self.repo.git_dir.join("FETCH_HEAD")),
            has_remote: config.has_remote,
            leaks,
            leak_scan_skipped,
            leak_scan_error: (!scan_errors.is_empty()).then(|| scan_errors.join(" · ")),
            config_error,
        })
    }

    fn detail(&self, req: &DetailReq) -> Result<DetailData, GitError> {
        match req {
            DetailReq::File { path } => self.file_detail(path),
            DetailReq::Commit { rev } => {
                let meta =
                    self.git(&["show", "-s", "--format=%H%x1f%an%x1f%at%x1f%B", rev, "--"])?;
                let meta = String::from_utf8_lossy(&meta);
                let mut f = meta.splitn(4, '\x1f');
                let (oid, author, time, message) = (f.next(), f.next(), f.next(), f.next());
                let stat = self.git(&[
                    "show",
                    "--format=",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--numstat",
                    "-z",
                    "--diff-merges=first-parent",
                    rev,
                    "--",
                ])?;
                Ok(DetailData::Commit(CommitDetail {
                    oid: oid.unwrap_or_default().to_string(),
                    author: author.unwrap_or_default().to_string(),
                    time: time.and_then(|t| t.parse().ok()).unwrap_or(0),
                    message: message.unwrap_or_default().trim_end().to_string(),
                    files: parse::parse_numstat(&stat),
                }))
            }
            DetailReq::CommitFile { rev, path } => {
                let out = self.git_capped(
                    &[
                        "show",
                        "--format=",
                        "--no-color",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--diff-merges=first-parent",
                        rev,
                        "--",
                        path,
                    ],
                    MAX_SHOWN_DIFF,
                );
                let title: String = rev.chars().take(12).collect();
                Ok(DetailData::CommitFile(nonempty_block(
                    title,
                    shown_diff(out)?,
                )))
            }
            DetailReq::Branch { name, upstream } => {
                let fmt = format!("--format={LOG_FORMAT}");
                let n = format!("-n{BRANCH_LOG}");
                let ahead = self.git(&["log", &n, &fmt, &format!("{upstream}..{name}"), "--"])?;
                let behind = self.git(&["log", &n, &fmt, &format!("{name}..{upstream}"), "--"])?;
                let (ahead, behind) = (parse::parse_log(&ahead), parse::parse_log(&behind));
                // Only a list that hit the limit needs counting.
                let (mut ahead_total, mut behind_total) = (ahead.len(), behind.len());
                if ahead_total >= BRANCH_LOG || behind_total >= BRANCH_LOG {
                    let counts = self.git(&[
                        "rev-list",
                        "--left-right",
                        "--count",
                        &format!("{name}...{upstream}"),
                        "--",
                    ])?;
                    let counts = String::from_utf8_lossy(&counts);
                    let mut n = counts.split_whitespace().map(|n| n.parse().ok());
                    ahead_total = n.next().flatten().unwrap_or(ahead_total);
                    behind_total = n.next().flatten().unwrap_or(behind_total);
                }
                Ok(DetailData::Branch {
                    ahead,
                    behind,
                    ahead_total,
                    behind_total,
                })
            }
            DetailReq::Outgoing => self.outgoing_detail().map(DetailData::Outgoing),
            DetailReq::RangeFile { base, oid, path } => {
                let out = self.git_capped(
                    &[
                        "diff",
                        "--no-color",
                        "--no-ext-diff",
                        "--no-textconv",
                        base,
                        oid,
                        "--",
                        path,
                    ],
                    MAX_SHOWN_DIFF,
                );
                let short = |s: &str| s.chars().take(7).collect::<String>();
                let title = format!("{}..{}", short(base), short(oid));
                Ok(DetailData::RangeFile(nonempty_block(
                    title,
                    shown_diff(out)?,
                )))
            }
            DetailReq::Leaks => Err(GitError::new("possible secrets come with the snapshot")),
            DetailReq::Output => Err(GitError::new("output comes with the failure")),
        }
    }

    fn fetch(&self, prune: bool, timeout: Duration, cancel: &AtomicBool) -> Result<(), FetchError> {
        if cancel.load(Ordering::SeqCst) {
            return Err(FetchError::Cancelled);
        }
        // Read just before the fetch, not at the last snapshot. Without
        // it the guard would take away the user's own helpers and ssh
        // command: better not to fetch.
        let config = self
            .read_config()
            .map_err(|e| FetchError::Other(format!("repo config not read · {}", e.message)))?;
        let guard = Guard::new(&config, &[], &Guard::env);
        let mut cmd = self.fetch_command(prune, &guard);
        // Fetch writes nothing to stdout; a flood is not a fetch.
        match run_bounded(&mut cmd, timeout, Some(cancel), 0, true, None) {
            Ok(Run::Exited { status, .. }) if status.success() => Ok(()),
            Ok(Run::Exited { stderr, .. }) => {
                Err(classify_fetch_stderr(&String::from_utf8_lossy(&stderr)))
            }
            Ok(Run::TimedOut) => Err(FetchError::Timeout),
            Ok(Run::Cancelled) => Err(FetchError::Cancelled),
            Ok(Run::TooLarge) => Err(FetchError::Other("too much output".into())),
            Err(e) => Err(FetchError::Other(e.to_string())),
        }
    }

    fn write(
        &self,
        op: &WriteOp,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<WriteOutcome, WriteError> {
        self.run_op(op, timeout, cancel)
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn set_leak_scan(&self, cfg: LeakScanConfig) {
        self.leaks.set_config(cfg);
    }
}

/// How a command run by `run_bounded` ended.
pub(crate) enum Run {
    Exited {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    Cancelled,
    /// Wrote more to stdout than allowed, and was stopped.
    TooLarge,
}

/// Runs `cmd`, collecting whichever of stdout and stderr are piped, and
/// stops it and everything it started after `timeout`, once `cancel` is
/// set, or once stdout passes `cap` bytes. Past `MAX_STDERR`, stderr is
/// read and dropped. `detached` cuts the command off from the terminal.
/// With `input`, stdin is a pipe that gets those bytes and is then closed;
/// otherwise it is whatever `cmd` has. On Unix `cmd` must start a process group (see `ProcessTree`).
pub(crate) fn run_bounded(
    cmd: &mut Command,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    cap: usize,
    detached: bool,
    input: Option<&[u8]>,
) -> std::io::Result<Run> {
    /// How often a cancel is noticed while the command runs.
    const TICK: Duration = Duration::from_millis(50);
    prepare(cmd, detached);
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    let tree = ProcessTree::adopt(&mut child)?;
    // On its own thread, so a command that stops reading cannot stall the
    // timeout. It ends when git has read it all or exits.
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        let bytes = bytes.to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&bytes);
        });
    }
    let (closed_tx, closed) = mpsc::channel();
    let stdout = child
        .stdout
        .take()
        .map(|p| drain(p, Limit::Stop(cap), closed_tx.clone()));
    let stderr = child
        .stderr
        .take()
        .map(|p| drain(p, Limit::Keep(MAX_STDERR), closed_tx.clone()));
    drop(closed_tx);
    let mut open = usize::from(stdout.is_some()) + usize::from(stderr.is_some());
    let mut too_large = false;
    let deadline = Instant::now() + timeout;
    let mut nap = Duration::from_millis(1);
    loop {
        // Pipes close when the command exits, so waiting on them wakes at
        // once; polling for the exit only starts after that.
        if open == 0
            && !too_large
            && let Some(status) = child.try_wait()?
        {
            let join =
                |h: Option<JoinHandle<Vec<u8>>>| h.and_then(|h| h.join().ok()).unwrap_or_default();
            return Ok(Run::Exited {
                status,
                stdout: join(stdout),
                stderr: join(stderr),
            });
        }
        let stop = if too_large {
            Some(Run::TooLarge)
        } else if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            Some(Run::Cancelled)
        } else if Instant::now() >= deadline {
            Some(Run::TimedOut)
        } else {
            None
        };
        if let Some(run) = stop {
            tree.terminate(&mut child);
            let _ = child.wait();
            return Ok(run);
        }
        if open > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            match closed.recv_timeout(left.min(TICK)) {
                Ok(Pipe::Closed) => open -= 1,
                Ok(Pipe::Over) => too_large = true,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => open = 0,
            }
        } else {
            std::thread::sleep(nap);
            nap = (nap * 2).min(TICK);
        }
    }
}

/// How much of a pipe `drain` keeps.
#[derive(Clone, Copy)]
enum Limit {
    /// At most this many bytes; one more, and the command must stop.
    Stop(usize),
    /// The first this many bytes; the rest is read and dropped.
    Keep(usize),
}

/// What `drain` reports.
enum Pipe {
    Closed,
    /// Passed a `Limit::Stop`; reading has stopped.
    Over,
}

/// Reads a pipe on its own thread, so neither pipe can fill up and stall
/// the child, then reports the pipe closed, or over its limit.
fn drain(
    mut pipe: impl Read + Send + 'static,
    limit: Limit,
    done: Sender<Pipe>,
) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        match limit {
            Limit::Stop(cap) => {
                let _ = (&mut pipe).take(cap as u64 + 1).read_to_end(&mut buf);
                if buf.len() > cap {
                    let _ = done.send(Pipe::Over);
                    return Vec::new();
                }
            }
            Limit::Keep(cap) => {
                let _ = (&mut pipe).take(cap as u64).read_to_end(&mut buf);
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
        }
        let _ = done.send(Pipe::Closed);
        buf
    })
}

/// The git command in `args`, past any `-c key=value`, for messages.
fn subcommand<'a>(args: &[&'a str]) -> &'a str {
    let mut args = args.iter();
    while let Some(a) = args.next() {
        if *a == "-c" {
            args.next();
        } else {
            return a;
        }
    }
    ""
}

/// With `detached`, cuts the command off from the terminal so that neither
/// git nor ssh can ever prompt over the TUI.
#[cfg(unix)]
fn prepare(cmd: &mut Command, detached: bool) {
    use std::os::unix::process::CommandExt;
    if detached {
        // A new session has no controlling terminal; it also makes git a
        // group leader, so `ProcessTree::terminate` can signal everything
        // it starts.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
}

/// Starts the command suspended, for `ProcessTree::adopt` to resume once it
/// is in its job, and with `detached`, without a console: then there is
/// nothing for git or ssh to prompt on.
#[cfg(windows)]
fn prepare(cmd: &mut Command, detached: bool) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
    // One call sets every flag: a later one replaces it.
    let console = if detached { CREATE_NO_WINDOW } else { 0 };
    cmd.creation_flags(CREATE_SUSPENDED | console);
}

/// A git command and every process it starts: its process group, which
/// the command must lead.
#[cfg(unix)]
struct ProcessTree;

#[cfg(unix)]
impl ProcessTree {
    fn adopt(_child: &mut Child) -> std::io::Result<Self> {
        Ok(ProcessTree)
    }

    /// Stops a timed-out or cancelled command and everything it started.
    fn terminate(&self, child: &mut Child) {
        // SIGTERM first: git removes its ref lock files on SIGTERM but not on
        // SIGKILL, and a leftover lock would break the user's own next fetch.
        let group = -(child.id() as i32);
        unsafe {
            libc::kill(group, libc::SIGTERM);
        }
        wait_grace(child);
        unsafe {
            libc::kill(group, libc::SIGKILL);
        }
    }
}

/// A git command and every process it starts, held in a job object so that
/// a stop reaches ssh, hooks and helpers as well as git.
#[cfg(windows)]
struct ProcessTree {
    job: Option<std::os::windows::io::OwnedHandle>,
}

#[cfg(windows)]
impl ProcessTree {
    /// Puts the child, started suspended by `prepare`, in a job, then lets
    /// it run, so that nothing it starts can be outside the job.
    fn adopt(child: &mut Child) -> std::io::Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        let job = unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                None
            } else {
                let job = OwnedHandle::from_raw_handle(h);
                (AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) != 0)
                    .then_some(job)
            }
        };
        if !resume(child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("could not start git"));
        }
        Ok(ProcessTree { job })
    }

    /// Stops a timed-out or cancelled command and everything it started.
    fn terminate(&self, child: &mut Child) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // Git removes its ref lock files in atexit handlers, which
        // TerminateProcess skips, and a leftover lock would break the user's
        // own next fetch. So every process is first asked to exit from
        // inside: on a default install the `git.exe` on PATH is a launcher,
        // and the git doing the work is its child.
        let Some(job) = &self.job else {
            if exit_from_inside(child.as_raw_handle()) {
                wait_grace(child);
            }
            let _ = child.kill();
            return;
        };
        let job = job.as_raw_handle();
        let mut asked = false;
        for pid in job_processes(job) {
            asked |= exit_pid_from_inside(pid);
        }
        if asked {
            let grace = Instant::now();
            while grace.elapsed() < KILL_GRACE && !job_processes(job).is_empty() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        unsafe {
            TerminateJobObject(job, STOPPED_EXIT_CODE);
        }
    }
}

/// Resumes every thread of the suspended process `pid`: std keeps no handle
/// to its first thread. Returns whether any was resumed.
#[cfg(windows)]
fn resume(pid: u32) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    let mut resumed = false;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let snap = OwnedHandle::from_raw_handle(snap);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snap.as_raw_handle(), &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    let thread = OwnedHandle::from_raw_handle(thread);
                    resumed |= ResumeThread(thread.as_raw_handle()) != u32::MAX;
                }
            }
            more = Thread32Next(snap.as_raw_handle(), &mut entry) != 0;
        }
    }
    resumed
}

/// Exit status for a stopped command on Windows, as if by SIGTERM.
#[cfg(windows)]
const STOPPED_EXIT_CODE: u32 = 128 + 15;

/// Ids of the processes still running in `job` (the first 64).
#[cfg(windows)]
fn job_processes(job: std::os::windows::io::RawHandle) -> Vec<u32> {
    use windows_sys::Win32::System::JobObjects::{
        JobObjectBasicProcessIdList, QueryInformationJobObject,
    };
    #[repr(C)]
    struct IdList {
        assigned: u32,
        listed: u32,
        ids: [usize; 64],
    }
    let mut list = IdList {
        assigned: 0,
        listed: 0,
        ids: [0; 64],
    };
    // With more than 64 processes the call fails, but still fills the list.
    unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicProcessIdList,
            (&raw mut list).cast(),
            std::mem::size_of::<IdList>() as u32,
            std::ptr::null_mut(),
        );
    }
    let listed = (list.listed as usize).min(list.ids.len());
    list.ids[..listed].iter().map(|id| *id as u32).collect()
}

/// `exit_from_inside` for a process known by its id.
#[cfg(windows)]
fn exit_pid_from_inside(pid: u32) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION, PROCESS_VM_OPERATION,
        PROCESS_VM_READ, PROCESS_VM_WRITE,
    };
    let access = PROCESS_CREATE_THREAD
        | PROCESS_QUERY_INFORMATION
        | PROCESS_VM_OPERATION
        | PROCESS_VM_READ
        | PROCESS_VM_WRITE;
    let h = unsafe { OpenProcess(access, 0, pid) };
    if h.is_null() {
        return false;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(h) };
    exit_from_inside(process.as_raw_handle())
}

/// Runs `ExitProcess` on a new thread inside `process`, the way Git for
/// Windows emulates `kill -TERM`, so that its atexit handlers run.
/// Returns whether the thread was started.
#[cfg(windows)]
fn exit_from_inside(process: std::os::windows::io::RawHandle) -> bool {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::SystemInformation::{
        IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_I386,
    };
    use windows_sys::Win32::System::Threading::{
        CreateRemoteThread, GetCurrentProcess, IsWow64Process2, LPTHREAD_START_ROUTINE,
    };
    use windows_sys::core::{s, w};
    unsafe {
        // kernel32 sits at the same address in every process of one
        // architecture, so our `ExitProcess` is valid in the target only if
        // it is built for ours. IsWow64Process2 tells 32-bit x86 processes
        // from native ones, but on an ARM64 machine it cannot tell emulated
        // x64 from native ARM64, so there the stop is left to the kill.
        let (mut ours, mut native, mut theirs, mut unused) = (0, 0, 0, 0);
        if IsWow64Process2(GetCurrentProcess(), &mut ours, &mut native) == 0
            || !matches!(native, IMAGE_FILE_MACHINE_AMD64 | IMAGE_FILE_MACHINE_I386)
            || IsWow64Process2(process, &mut theirs, &mut unused) == 0
            || ours != theirs
        {
            return false;
        }
        let kernel32 = GetModuleHandleW(w!("kernel32.dll"));
        if kernel32.is_null() {
            return false;
        }
        let Some(exit) = GetProcAddress(kernel32, s!("ExitProcess")) else {
            return false;
        };
        // `ExitProcess(u32)` takes its one argument where a thread routine
        // takes its parameter.
        let start: LPTHREAD_START_ROUTINE = Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            unsafe extern "system" fn(*mut c_void) -> u32,
        >(exit));
        let thread = CreateRemoteThread(
            process,
            std::ptr::null(),
            0,
            start,
            STOPPED_EXIT_CODE as usize as *const c_void,
            0,
            std::ptr::null_mut(),
        );
        if thread.is_null() {
            return false;
        }
        CloseHandle(thread);
        true
    }
}

/// Gives a stopped command `KILL_GRACE` to exit on its own.
fn wait_grace(child: &mut Child) {
    let grace = Instant::now();
    while grace.elapsed() < KILL_GRACE && matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_silent_merge_base_failure_means_no_common_history() {
        use super::{GitError, tracking_base};
        let run = |merge_base: GitError| {
            move |args: &[&str]| match args[0] {
                "merge-base" => Err(merge_base.clone()),
                _ => Ok(b"empty-tree\n".to_vec()),
            }
        };
        let silent = run(GitError::new("git failed"));
        assert_eq!(tracking_base(&silent, "t", "o").unwrap(), "empty-tree");
        let timed_out = run(GitError::new("git merge-base timed out"));
        let e = tracking_base(&timed_out, "t", "o").unwrap_err();
        assert_eq!(e.message, "git merge-base timed out");
    }

    #[test]
    fn verbatim_prefixes_are_taken_off_for_git() {
        use super::without_verbatim_prefix as plain;
        assert_eq!(plain(r"\\?\C:\r\.git\config"), r"C:\r\.git\config");
        assert_eq!(plain(r"\\?\UNC\srv\share\config"), r"\\srv\share\config");
        assert_eq!(plain(r"C:\r\.git\config"), r"C:\r\.git\config");
        assert_eq!(plain("/r/.git/config"), "/r/.git/config");
    }

    #[test]
    fn submodule_config_files_are_read_once_until_they_change() {
        use std::cell::Cell;
        use std::collections::HashMap;
        use std::path::Path;

        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("config");
        std::fs::write(&f, "[a]\n\tb = 1\n").unwrap();
        let mut cache = HashMap::new();
        let reads = Cell::new(0);
        let read = |p: &Path| {
            reads.set(reads.get() + 1);
            Ok(vec![super::ConfigEntry {
                scope: "local".into(),
                key: "a.b".into(),
                value: std::fs::read_to_string(p).unwrap().trim().to_string(),
            }])
        };
        let (first, error) = super::cached_configs(&mut cache, vec![f.clone()], &read);
        assert_eq!((first.len(), error), (1, None));
        assert_eq!(
            super::cached_configs(&mut cache, vec![f.clone()], &read).0,
            first
        );
        assert_eq!(reads.get(), 1, "an unchanged file is not read again");
        std::fs::write(&f, "[a]\n\tb = 22\n").unwrap();
        assert_ne!(
            super::cached_configs(&mut cache, vec![f.clone()], &read).0,
            first
        );
        assert_eq!(reads.get(), 2);
        assert!(
            super::cached_configs(&mut cache, vec![], &read)
                .0
                .is_empty()
        );
        assert!(cache.is_empty(), "a file gone is forgotten");
    }

    #[test]
    fn a_submodule_config_that_cannot_be_read_is_reported_and_read_again() {
        use std::cell::Cell;
        use std::collections::HashMap;
        use std::path::Path;

        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("config");
        std::fs::write(&f, "[a]\n\tb = 1\n").unwrap();
        let mut cache = HashMap::new();
        let reads = Cell::new(0);
        let read = |_: &Path| {
            reads.set(reads.get() + 1);
            Err(super::GitError::new("bad config line 1"))
        };
        for n in 1..=2 {
            let (entries, error) = super::cached_configs(&mut cache, vec![f.clone()], &read);
            assert!(entries.is_empty());
            assert_eq!(error, Some((f.clone(), "bad config line 1".to_string())));
            assert_eq!(reads.get(), n, "a failed read is not cached");
        }
    }

    use std::ffi::OsStr;

    use super::*;

    fn backend() -> CliBackend {
        let p = std::path::PathBuf::from("/tmp");
        CliBackend::new(Repo {
            root: p.clone(),
            git_dir: p.clone(),
            common_dir: p,
        })
    }

    /// Runs `read_regular` on another thread so a blocking open fails the
    /// test instead of hanging it.
    fn read_soon(path: &Path, cap: u64) -> FileRead {
        let (tx, rx) = std::sync::mpsc::channel();
        let path = path.to_path_buf();
        std::thread::spawn(move || tx.send(read_regular(&path, cap)));
        rx.recv_timeout(Duration::from_secs(3))
            .unwrap_or_else(|_| panic!("read_regular blocked"))
    }

    #[test]
    fn read_regular_reads_small_files_and_caps_large_ones() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, "abc").unwrap();
        assert_eq!(read_soon(&p, 3), FileRead::Contents(b"abc".to_vec()));
        assert_eq!(read_soon(&p, 2), FileRead::TooLarge(3));
        assert_eq!(read_soon(dir.path(), 10), FileRead::NotRegular);
        assert_eq!(
            read_soon(&dir.path().join("missing"), 10),
            FileRead::NotRegular
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_never_follows_links_or_opens_fifos() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        assert_eq!(read_soon(&fifo, 10), FileRead::NotRegular);
        let zero = dir.path().join("zero");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert_eq!(read_soon(&zero, 10), FileRead::NotRegular);
        let target = dir.path().join("t");
        std::fs::write(&target, "x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(read_soon(&link, 10), FileRead::NotRegular);
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1500), "2 KB");
        assert_eq!(human_size(5 << 20), "5.0 MB");
        assert_eq!(human_size(3 << 30), "3.0 GB");
        assert_eq!(human_size(2 << 40), "2.0 TB");
    }

    #[test]
    fn fetch_disables_every_prompt() {
        let cmd = backend().fetch_command(false, &Guard::default());
        let envs: HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        let env = |k: &str| {
            envs.get(OsStr::new(k))
                .copied()
                .flatten()
                .and_then(OsStr::to_str)
        };
        assert_eq!(env("GIT_TERMINAL_PROMPT"), Some("0"));
        assert_eq!(env("GIT_NO_LAZY_FETCH"), Some("1"));
        assert_eq!(
            env("GIT_ASKPASS"),
            Some(""),
            "empty disables core.askPass and SSH_ASKPASS in git"
        );
        assert_eq!(env("SSH_ASKPASS"), Some(""));
        assert_eq!(env("SSH_ASKPASS_REQUIRE"), Some("never"));
        assert_eq!(env("GCM_INTERACTIVE"), Some("never"));
        let args: Vec<_> = cmd.get_args().filter_map(OsStr::to_str).collect();
        assert!(args.contains(&"credential.interactive=false"), "{args:?}");
    }
}
