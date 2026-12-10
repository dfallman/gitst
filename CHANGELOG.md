# Changelog

## 0.2.3 (2026-12-10)

### Added

- `W` opens the `Write ▾` menu in write mode, and closes it again. The
  menu lists each item's key, and that key runs it.

## 0.2.2 (2026-12-10)

### Added

- Test fixtures. In the possible-secrets view (`s`), `t` marks the selected
  finding as a test fixture. In write mode, after a `y`, Gitst adds it to
  `.gitst-fixtures` at the root of the repository: a token by its SHA-256,
  never its value, so that fake key is hidden in every file and commit,
  pushed or not; a file found by its name, by its path. Commit the file to
  share the marks.
- Outside write mode, `t` writes nothing and shows the `leak_allow` entry
  for the finding's file, to paste into `config.toml`.
- `leak_scan` and `leak_allow` reload when `config.toml` changes, so a new
  `leak_allow` entry applies without a restart. A `config.toml` that is a
  symlink is followed to its target.

## 0.2.1 (2026-11-23)

### Fixed

- The view keeps up with commits, pushes, fetches, checkouts, staging,
  and stashes made outside gitst, so the `↑N` count of unpushed commits
  stays current. If the file watcher misses an event, gitst checks `.git`
  itself every two seconds instead of waiting for the next timed fetch.
  Repositories that store refs in reftable are covered too.
- The clock in the header shows `--:--` for a time out of range instead
  of failing.

## 0.2.0 (2026-11-18)

### Added

- An opt-in write mode, with `-w`/`--write` or `write = true` in the
  config. Gitst stays read-only without it. In write mode it stages files
  and single hunks (`a`, `A`), commits and amends (`C`, with `Ctrl-E` for
  your editor), pushes (`P`), pulls fast-forward only (`U`), and stashes
  (`S`), and pops, applies, and drops stashes (`p`, `o`, `D`). The actions
  run as ordinary git commands, with your hooks and config. Reads stay
  guarded.
- The header offers `Push · Write ▾`. `Write ▾` opens a menu with
  `Stage all`, `Commit`, `Pull`, and `Stash`, so write mode fits a narrow
  pane. Each file in Changes has a `+` or `−` button, and a diff has
  `+ stage file` and `+ stage` on each hunk.
- An Outgoing view lists the commits and files a push sends, with `+`/`−`
  counts. Press `r` or click `↑N` to open it, in read-only mode too.
- Commit and push act on exactly what was checked: the staged tree, HEAD,
  and the pushed commit are pinned, and a fresh secret scan covers what
  goes out.

### Changed

- A push goes out at once, unless the secret scan found something, the
  scan was partial, or the push creates the branch on the remote. Then
  the Outgoing view opens and asks first, and a possible secret takes `y`
  only.
- A failed write action stays in the warning band until cleared, and
  `!` opens git's output when there is any.

## 0.1.16 (2026-10-23)

### Added

- `c` clears the warnings under the header, and clicking a warning clears
  that one. A cleared warning shows again if it changes, or goes away and
  comes back. The secrets band and a failed refresh cannot be cleared.

### Changed

- A long warning wraps onto up to three rows, when there are rows to
  spare, instead of being cut off at the end of one. A pane at least 12
  rows tall has room for three warning rows, up from two.

## 0.1.15 (2026-10-15)

### Changed

- The version no longer goes up with each commit. `scripts/release.sh`
  bumps it (minor by default), tags the release, and pushes it.

## 0.1.14 (2026-10-15)

### Added

- Each change shows how long ago its file was last written, at the right
  of its row like the ages in Activity, until the path would run short.
- The top line starts with the repository's folder name, when there is
  room: `gitst · main`.
- The help box shows the version in its title.

### Changed

- The fold triangles are larger: `▼` and `▶`.
- Ages are redrawn as they change, each second under a minute, instead of
  up to 30 seconds late. Without a file watcher, polling keeps its own
  pace, so this does not run git more often.

## 0.1.13 (2026-10-09)

### Security

- On Windows, a submodule's own config is read again, so its filter drivers
  no longer run on every refresh. Git for Windows would not open the path
  gitst gave it, and the guard went without that config.
- A submodule's config that cannot be read, or a `.gitmodules` that cannot,
  shows a `repo config not read` warning naming the file, instead of being
  skipped without a word. The guard goes without that config, so the
  submodule's filters may run. The file is tried again on the next refresh.

## 0.1.12 (2026-10-09)

### Security

- gitst no longer runs programs that the repository's own config names.
  `.git/config`, `config.worktree`, the files they include, and submodules'
  config can be written by whatever writes the repository, and git ran
  several of their settings while gitst only read: `core.fsmonitor` hooks and
  filter drivers on every refresh, `gpg.program` for a signed commit in the
  log, diff drivers (`textconv`) in an open diff, and `core.sshCommand`, credential helpers, `core.gitProxy`, remote helpers,
  `remote.<name>.uploadpack`, `core.alternateRefsCommand`, a widened
  `protocol.ext.allow`, and hooks on a background fetch. Each is now put back
  to your global or system value, or turned off. Background fetches also skip
  submodules and automatic maintenance.
- A background fetch keeps your own `http.sslVerify`, proxy, certificate
  authority, and cookie file settings. Set in the repository's config, they
  could route the fetch, and the credentials your helper gives it, through
  someone else's server, or send your cookies to the remote.
- Output read from git is capped, so a huge diff or patch can no longer take
  all memory. A diff over 16 MB says it is too large to show.

### Changed

- The secret scan covers commits on every local branch that no remote has, in
  a repository without a remote too, and commits pushed from this clone in the
  last day, to any remote ref, so a commit pushed before gitst saw it is
  still reported. Files
  over 1 MiB are left out of patches, as they are for untracked files.
- When part of the secret scan cannot run (a git error or timeout, a commit
  too large to read, or more than 50 unpushed commits in a repository with a
  remote), a `secret scan incomplete` warning says so, and the last findings
  are kept.
- An open diff reloads only when the refresh shows that its file, HEAD, or the
  branch changed, and details load on their own thread, so opening one never
  waits for a refresh.
- Git 2.31 or newer is needed: the guard's overrides reach git through
  `GIT_CONFIG_KEY_n`, which older gits ignore. Before 2.26 the repository's
  config cannot be read at all, and a `repo config not read` warning says
  so; a background fetch does not run then.
- The toolchain is pinned in `rust-toolchain.toml`, and CI checks
  dependencies against the RustSec advisory database.

### Fixed

- Quitting stops a refresh that is still running, along with any hook it
  started.
- A detail view opened in a pane under 24 columns wide is drawn, instead of
  the one-line summary.
- Warnings that do not fit share the last row instead of being dropped, and
  the dashboard is dimmed only while the error that dims it is on screen. A
  config warning is no longer replaced by a file-watching error.
- A burst of events in an ignored directory, such as a build, no longer holds
  back the refresh for an edit.
- On Windows, git starts suspended and runs only once it is in its job, so
  that nothing it starts can escape a stop.
- `git add` together with an edit in one refresh shows both a staging row and
  an edit row in Activity. An edit that keeps the line counts marks the file
  as changed.
- The Commits section's `↑N` counts every commit ahead of the upstream, not
  only those among the 50 loaded.
- `collapsed` names an unknown section in a warning, and `icons` takes any
  case and warns about other values.
- A time ahead of the clock shows as `in 3h`, not `now`.
- The waiting screen picks up `git init` at once.
- The scrollbar in a detail view no longer covers the last column of text.
- An HTTP fetch that fails for lack of credentials shows as `auth`.
- The release workflow gives the Homebrew tap token to git through `gh`,
  never in a URL.

## 0.1.8 (2026-10-03)

### Added

- Secret warnings. gitst now looks for things that should not be pushed:
  `.env` files, SSH and other private keys, key stores, credentials files,
  Terraform state, and tokens with a recognisable prefix (AWS, GitHub, GitLab,
  Slack, Stripe, Google, Anthropic, OpenAI, npm, and SendGrid). It checks
  untracked files, staged and unstaged changes, and commits that are not pushed
  yet.
- A red band under the header shows what was found, and changed files and
  commits with a finding are marked in their rows.
- A findings view: click the band, or press `s`, to list each finding with a
  masked snippet. A finding opens its diff.
- `leak_scan` (default `true`) turns the scan on or off.
- `leak_allow` lists paths that are never warned about, in `.gitignore`
  syntax. Invalid patterns are reported as config errors.
- A line containing `gitst:allow` or `gitleaks:allow` is never reported.

gitst only warns. It never blocks a commit or a push and never changes a file,
and it checks everything offline. Above `numstat_max_files` changes, only file
names are checked.
