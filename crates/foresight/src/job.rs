//! Job model and the single source of truth for rsync argv construction.
//!
//! Every rsync invocation in the app goes through [`Job::build_argv`]. No inline
//! argv vectors elsewhere, no shell strings ever: the subprocess is always
//! spawned with an argv vector, so no user-supplied string is shell-interpreted.
//! Paths are carried as [`PathBuf`]/[`OsString`] end to end and never
//! lossy-converted to UTF-8 before reaching argv.
//!
//! The two command lines this produces are the reporting contract that
//! `rsync-events` is tested against (see that crate's docs):
//!
//! ```text
//! rsync -a --info=progress2 --out-format='%i %n%L' [--delete] SRC DST   # Sync
//! rsync -a -n -i [--delete] SRC DST                                     # Preview
//! ```
//!
//! `SRC` is passed **verbatim** by default, so a selected folder lands inside
//! the destination as `DST/<folder>/` — what dragging a folder onto the app
//! visibly promises. A trailing `/` (rsync's "contents of", which spills the
//! folder's children directly into `DST`) is only ever appended when the user
//! explicitly turns on [`Job::sync_contents`]. See [`Job::source_args`].

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Which of the two contract command lines to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `-n -i`: a dry run that itemizes changes to populate the preview list.
    Preview,
    /// `--info=progress2 --out-format='%i %n%L'`: the real transfer.
    Sync,
}

/// One selected source: a path and whether it is a directory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Source {
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Which way a filter rule decides: keep what it matches, or skip it.
///
/// `Exclude` is the default because it is the rule people reach for first, and
/// because every rule that existed before include rules was an exclude — so a
/// preset loaded without a recorded kind means exactly that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterKind {
    /// `--include=<pattern>`: keep a match even if a *later* rule would skip it.
    Include,
    /// `--exclude=<pattern>`: skip a match.
    #[default]
    Exclude,
}

impl FilterKind {
    /// The argv flag this kind emits, without its `=value`.
    pub fn flag(self) -> &'static str {
        match self {
            Self::Include => "--include",
            Self::Exclude => "--exclude",
        }
    }

    /// Human label for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Include => "Include",
            Self::Exclude => "Exclude",
        }
    }

    /// Stable token for on-disk presets. Not the label: the label is display
    /// text and may be reworded or translated, while this is a storage format.
    pub fn as_key(self) -> &'static str {
        match self {
            Self::Include => "include",
            Self::Exclude => "exclude",
        }
    }

    /// Parse [`as_key`]. Anything unrecognised — including a key written by a
    /// future version — reads as `Exclude`, the conservative answer: an
    /// unreadable rule then skips files rather than silently letting them
    /// through a filter set that was meant to be restrictive.
    ///
    /// [`as_key`]: Self::as_key
    pub fn from_key(key: &str) -> Self {
        match key {
            "include" => Self::Include,
            _ => Self::Exclude,
        }
    }
}

/// One filter rule: a pattern and what to do with what it matches.
///
/// Rules are an **ordered** list, not two sets. rsync walks the filter rules in
/// argv order and the *first* one that matches a path decides it, so position
/// is meaning: `--include=*.jpg` above `--exclude=*` keeps the JPEGs, while the
/// same two rules swapped keep nothing. Both orders are expressible on purpose
/// — see [`Job::filters`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilterRule {
    pub kind: FilterKind,
    /// Stored verbatim. It becomes one argv element, so it may contain spaces.
    pub pattern: String,
}

impl FilterRule {
    pub fn include(pattern: impl Into<String>) -> Self {
        Self {
            kind: FilterKind::Include,
            pattern: pattern.into(),
        }
    }

    pub fn exclude(pattern: impl Into<String>) -> Self {
        Self {
            kind: FilterKind::Exclude,
            pattern: pattern.into(),
        }
    }

    /// The exact argv element this rule contributes.
    fn to_arg(&self) -> OsString {
        OsString::from(format!("{}={}", self.kind.flag(), self.pattern))
    }
}

/// What sits at the top of the transfer — the thing a leading `/` in a filter
/// pattern is anchored to.
///
/// That `/` is **not** the filesystem root. rsync anchors it to the root of the
/// transfer, and what that is depends on how the sources were given: `Photos`
/// puts a single entry named `Photos` there, while `Photos/` puts the folder's
/// children there instead. So the same rule can hold in one mode and be dead in
/// the other, which is why this is modelled rather than left to the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferTop {
    /// Each source arrives under its own name; these are those names.
    Names(Vec<String>),
    /// A lone folder's *contents* are the top. `dir` is where to look to see
    /// what they are — `None` for a remote folder, which nothing here can list.
    Inside { dir: Option<PathBuf>, name: String },
}

impl TransferTop {
    /// `remote_source_path` is the path half of a remote source endpoint, which
    /// replaces the local sources when present. A typed trailing `/` on it
    /// means "contents of", exactly as it does to rsync.
    pub fn new(sources: &[Source], remote_source_path: Option<&str>, sync_contents: bool) -> Self {
        let base = |p: &Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        if let Some(path) = remote_source_path {
            let name = base(Path::new(path.trim_end_matches('/')));
            return if path.ends_with('/') {
                Self::Inside { dir: None, name }
            } else {
                Self::Names(vec![name])
            };
        }
        if sync_contents && sources.len() == 1 && sources[0].is_dir {
            return Self::Inside {
                dir: Some(sources[0].path.clone()),
                name: base(&sources[0].path),
            };
        }
        Self::Names(sources.iter().map(|s| base(&s.path)).collect())
    }
}

/// A rule whose leading `/` anchors it somewhere it can never match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadAnchor {
    /// The pattern that says what was evidently meant, when one can be worked
    /// out — a full disk path rewritten relative to the transfer.
    pub suggestion: Option<String>,
}

impl FilterRule {
    /// Whether this rule is anchored (`/…`) to something that is not at the top
    /// of the transfer, and so cannot match anything at all.
    ///
    /// The classic way in is pasting a full path — `/home/me/Photos/private` —
    /// as an exclude. rsync accepts it, matches nothing, and says nothing; the
    /// folder then transfers like any other. Deliberately conservative: only a
    /// literal first component is judged (a wildcard there could match
    /// anything), and with no sources chosen yet there is nothing to judge by.
    pub fn dead_anchor(&self, top: &TransferTop) -> Option<DeadAnchor> {
        if !self.pattern.starts_with('/') {
            return None;
        }
        let comps: Vec<&str> = self.pattern.split('/').filter(|c| !c.is_empty()).collect();
        let first = *comps.first()?;
        if first.contains(['*', '?', '[']) {
            return None;
        }
        let tail = if self.pattern.ends_with('/') { "/" } else { "" };
        let rebuild =
            |rest: &[&str]| (!rest.is_empty()).then(|| format!("/{}{tail}", rest.join("/")));

        match top {
            TransferTop::Names(names) => {
                if names.is_empty() || names.iter().any(|n| n == first) {
                    return None;
                }
                // The last component that names a source is where the transfer
                // really starts: keep from there. (A sandboxed source path is a
                // portal handle, so a prefix test against it would never hit;
                // the folder's name is the part both spellings share.)
                let suggestion = comps
                    .iter()
                    .rposition(|c| names.iter().any(|n| n == c))
                    .and_then(|i| rebuild(&comps[i..]));
                Some(DeadAnchor { suggestion })
            }
            TransferTop::Inside { dir, name } => {
                // Here the folder's own name is *not* part of any path, so what
                // follows its last mention is what was meant.
                let suggestion = comps
                    .iter()
                    .rposition(|c| c == name)
                    .and_then(|i| rebuild(&comps[i + 1..]));
                let dead = match dir {
                    Some(dir) => dir.join(first).symlink_metadata().is_err(),
                    // Nothing can list a remote folder, so only the one
                    // recognisable mistake is called out.
                    None => suggestion.is_some(),
                };
                dead.then_some(DeadAnchor { suggestion })
            }
        }
    }
}

/// Indices of the Include rules that cannot change what transfers.
///
/// rsync copies anything no rule matches, so an Include only does something
/// when a later Exclude would otherwise have caught the same path. With no
/// Exclude after it, the rule keeps what would have been kept anyway. The
/// classic way in is a list holding only `Include *.jpg`, made by someone who
/// expects "only JPEGs" and gets every file — with Move on, every file leaves
/// the source.
///
/// Extra arguments are emitted after the list, so they can supply the Exclude
/// that makes an Include count. When they hold anything that adds filter rules,
/// nothing is reported: a false warning would teach people to ignore the real
/// ones.
pub fn inert_includes(filters: &[FilterRule], extra_args: &[String]) -> Vec<usize> {
    let adds_rules = |arg: &String| {
        [
            "--exclude",
            "--include",
            "--filter",
            "--cvs-exclude",
        ]
        .iter()
        .any(|flag| arg.starts_with(flag))
            // A short-option cluster such as -f, -F, -C or -avC.
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.contains(['f', 'F', 'C']))
    };
    if extra_args.iter().any(adds_rules) {
        return Vec::new();
    }
    // Everything from here on has no Exclude below it.
    let tail = filters
        .iter()
        .rposition(|r| r.kind == FilterKind::Exclude)
        .map_or(0, |i| i + 1);
    (tail..filters.len())
        .filter(|&i| filters[i].kind == FilterKind::Include)
        .collect()
}

/// The rules to append so the Include rules decide what transfers: `*/` keeps
/// every folder open so rsync can look inside, then `*` skips everything else.
///
/// `None` when the list already holds `Exclude *` — then it sits above the
/// Includes and hides everything before they are reached, and appending a
/// second one would not help; the arrows are the fix.
pub fn only_included_fix(filters: &[FilterRule]) -> Option<Vec<FilterRule>> {
    if filters
        .iter()
        .any(|r| r.kind == FilterKind::Exclude && r.pattern == "*")
    {
        return None;
    }
    let mut add = Vec::new();
    if !filters
        .iter()
        .any(|r| r.kind == FilterKind::Include && r.pattern == "*/")
    {
        add.push(FilterRule::include("*/"));
    }
    add.push(FilterRule::exclude("*"));
    Some(add)
}

/// The remote half of a transfer, if there is one.
///
/// rsync refuses a remote source *and* a remote destination in one command
/// ("The source and destination cannot both be remote"), so at most one side
/// can be remote. That is why this is a single optional field rather than two:
/// the illegal combination is not representable, so no check has to remember to
/// reject it.
///
/// Each variant holds a ready-made operand from
/// [`Endpoint::operand`](crate::endpoint::Endpoint::operand), passed to rsync
/// verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// Pull: this operand replaces the local sources.
    Source(String),
    /// Push: this operand replaces the local destination.
    Dest(String),
}

/// A configured sync. The preview and the real run are built from the *same*
/// `Job`, so the dry run faithfully predicts what the transfer will do —
/// including deletions when [`delete`](Self::delete) is on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Job {
    /// One or more sources — files and/or folders, possibly from different
    /// locations. rsync accepts them as `src1 src2 … dst`.
    pub sources: Vec<Source>,
    pub dest: PathBuf,
    /// The remote side, if this is a remote job. When it is
    /// [`Remote::Source`] the local `sources` are unused; when it is
    /// [`Remote::Dest`], `dest` is.
    pub remote: Option<Remote>,
    /// Mirror deletions (`--delete`). Off by default; a safety rail in the UI.
    /// Only offered for the single-directory case (see [`is_single_dir`]).
    ///
    /// [`is_single_dir`]: Self::is_single_dir
    pub delete: bool,
    /// Copy the *contents* of a single selected folder into the destination
    /// (rsync's trailing-slash form) instead of the folder itself.
    ///
    /// Off by default: a folder named `Photos` normally lands as
    /// `dest/Photos/…`. With this on it becomes `dest/…`, spilling its children
    /// straight into the destination. Only meaningful when [`is_single_dir`] —
    /// a trailing slash on a file makes rsync reject it as "not a directory".
    ///
    /// [`is_single_dir`]: Self::is_single_dir
    pub sync_contents: bool,

    // -- Advanced options (all optional; none change rsync's *reporting*
    //    format, so the rsync-events contract is unaffected) ---------------
    /// `-v`: verbose. Adds informational lines (file list, per-file names,
    /// stats trailer) that the parser surfaces as `Message` events — shown
    /// verbatim in the transfer log. Does not alter the `%i %n%L` format.
    pub verbose: bool,
    /// `--remove-source-files`: delete each source file after it transfers
    /// (turns a copy into a move). No effect during the `-n` dry run.
    pub remove_source_files: bool,
    /// `--bwlimit=<RATE>`, where RATE is an rsync rate token with a unit suffix
    /// (`"85M"`, `"500K"`, `"2G"` — rsync's default unit is KiB/s). `None` or an
    /// empty string means unlimited (the flag is omitted).
    pub bwlimit: Option<String>,
    /// Filter rules in the order the user arranged them — one `--include=` or
    /// `--exclude=` each, emitted in exactly this order because rsync stops at
    /// the first rule that matches a path. Filtering never changes rsync's
    /// *reporting* format, so the `rsync-events` contract is unaffected.
    pub filters: Vec<FilterRule>,
    /// `-e <command>`: the remote shell rsync should use, for a job with a
    /// remote endpoint. `None` for a purely local job — which is every job
    /// today, until the endpoint UI lands.
    ///
    /// Built by [`crate::ssh::rsh_command`], not here: this module composes
    /// argv and holds no policy about *which* ssh options are right. Note this
    /// is the one value rsync re-tokenises itself, so it arrives pre-quoted —
    /// see that module for the rules it has to obey.
    pub remote_shell: Option<String>,
    /// Extra rsync arguments, already tokenised (never shell-interpreted).
    pub extra_args: Vec<String>,
}

impl Job {
    /// Convenience constructor: a single directory source, everything else
    /// default. The app builds `Job` from window state directly; used by tests.
    #[allow(dead_code)]
    pub fn new(source: impl Into<PathBuf>, dest: impl Into<PathBuf>) -> Self {
        Self {
            sources: vec![Source {
                path: source.into(),
                is_dir: true,
            }],
            dest: dest.into(),
            ..Self::default()
        }
    }

    /// Exactly one source and it is a directory. Only this shape may offer
    /// `--delete` and the [`sync_contents`] choice; any other shape (a file, or
    /// several sources) is a "collect" that drops each item *into* dest.
    ///
    /// [`sync_contents`]: Self::sync_contents
    pub fn is_single_dir(&self) -> bool {
        // A remote source is never "known to be a single directory": the path
        // was typed, not picked, and nothing here has stat'd the far end. The
        // two options this gates would otherwise act on a guess.
        !matches!(self.remote, Some(Remote::Source(_)))
            && self.sources.len() == 1
            && self.sources[0].is_dir
    }

    /// Whether a dry run of this job can say which filter rules matched.
    ///
    /// It needs rules to report on, and a **local** sender. rsync does not
    /// forward `--debug` to the far end (checked against 3.5.0: the server
    /// argv carries no trace of it — which also keeps this clear of `rrsync`,
    /// which refuses the option outright as of that release). So on a pull the
    /// remote sender hides paths in silence, no line comes back, and every
    /// exclude would look as if it had matched nothing. No evidence is better
    /// than evidence that is wrong in the alarming direction.
    pub fn reports_filter_hits(&self) -> bool {
        !self.filters.is_empty() && !matches!(self.remote, Some(Remote::Source(_)))
    }

    /// The source operands, in argv order.
    ///
    /// Every source is passed verbatim — a folder therefore nests as
    /// `dest/<folder>/` and a file lands as `dest/<name>`. The single exception
    /// is an explicit [`sync_contents`] request on a lone folder, which appends
    /// the trailing `/` that tells rsync "the contents of this directory".
    ///
    /// [`sync_contents`]: Self::sync_contents
    fn source_args(&self) -> Vec<OsString> {
        if self.sync_contents && self.is_single_dir() {
            return vec![with_trailing_slash(&self.sources[0].path)];
        }
        self.sources
            .iter()
            .map(|s| s.path.as_os_str().to_os_string())
            .collect()
    }

    /// Build the exact argv for `mode`. The program name (`rsync`) is **not**
    /// included — the caller supplies the bundled binary path to the spawner.
    ///
    /// Sources are laid out by [`source_args`]: verbatim by default (a folder
    /// nests as `dest/<dir>/`, a file lands as `dest/<name>`), with the
    /// trailing-slash "contents of" form reserved for an explicit
    /// [`sync_contents`] request on a lone folder.
    ///
    /// [`source_args`]: Self::source_args
    /// [`sync_contents`]: Self::sync_contents
    pub fn build_argv(&self, mode: Mode) -> Vec<OsString> {
        let mut argv: Vec<OsString> = Vec::new();
        argv.push(OsString::from("-a"));

        // Optional user flags go first so they can never override the reporting
        // flags below (rsync takes the last value for --info/--out-format).
        if self.verbose {
            argv.push(OsString::from("-v"));
        }
        if self.remove_source_files {
            argv.push(OsString::from("--remove-source-files"));
        }
        if let Some(rate) = &self.bwlimit {
            if !rate.is_empty() {
                argv.push(OsString::from(format!("--bwlimit={rate}")));
            }
        }
        // Order within this loop is load-bearing: rsync applies the first
        // matching filter rule and ignores the rest, so the list order the user
        // arranged in the UI is the precedence they get.
        for rule in &self.filters {
            argv.push(rule.to_arg());
        }
        // Emitted before extra_args so a user-supplied -e still wins (rsync
        // takes the last), keeping the escape hatch an escape hatch.
        if let Some(shell) = &self.remote_shell {
            argv.push(OsString::from("-e"));
            argv.push(OsString::from(shell));
        }
        // Deliberately NO `-s` (--secluded-args) here — see the test below.
        for token in &self.extra_args {
            argv.push(OsString::from(token));
        }

        // Reporting flags — the rsync-events contract. Always last among flags.
        match mode {
            Mode::Preview => {
                argv.push(OsString::from("-n"));
                argv.push(OsString::from("-i"));
                // Ask rsync which rule matched which path, so the preview can
                // name the rules that matched nothing. A mistyped exclude is
                // otherwise silent — and with --remove-source-files, silent
                // means the folder it was meant to hold back gets moved.
                if self.reports_filter_hits() {
                    argv.push(OsString::from("--debug=FILTER"));
                }
            }
            Mode::Sync => {
                argv.push(OsString::from("--info=progress2"));
                argv.push(OsString::from("--out-format=%i %n%L"));
            }
        }

        if self.delete {
            argv.push(OsString::from("--delete"));
        }

        // Operands. A remote operand replaces its side wholesale and is pushed
        // verbatim — never through `with_trailing_slash`, whose "contents of"
        // slash would silently change a path the user typed by hand.
        match &self.remote {
            Some(Remote::Source(op)) => argv.push(OsString::from(op)),
            _ => argv.extend(self.source_args()),
        }
        match &self.remote {
            Some(Remote::Dest(op)) => argv.push(OsString::from(op)),
            _ => argv.push(self.dest.as_os_str().to_os_string()),
        }
        argv
    }
}

/// Return `path` as an `OsString` guaranteed to end in a single `/`, operating
/// on raw bytes so non-UTF-8 paths survive untouched.
fn with_trailing_slash(path: &Path) -> OsString {
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    if bytes.last() != Some(&b'/') {
        bytes.push(b'/');
    }
    OsString::from_vec(bytes)
}

/// Convenience for logging/display only — never feed this back into argv.
pub fn argv_display(argv: &[OsString]) -> String {
    argv.iter()
        .map(|a| OsStr::to_string_lossy(a).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Engine runner — spawn the bundled rsync and stream events (Milestone 3)
// ---------------------------------------------------------------------------

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use rsync_events::{classify_exit, Event, Severity, StreamParser};
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// rsync's exit code for "received SIGUSR1 or SIGINT" (SIGTERM and SIGHUP end
/// it the same way). It is a cancel only when Foresight sent the signal.
const RSYNC_INTERRUPTED: i32 = 20;

/// The message for a run that something other than Foresight ended: `signal`
/// is the one that killed rsync, or `None` when rsync reported being
/// interrupted itself. Plain about the cause, because the run did not finish
/// and, for a mirror, may have deleted some of what it was going to. A dry run
/// writes nothing, so for one the message says the preview is what is lost.
fn stopped_from_outside(signal: Option<i32>, dry_run: bool) -> String {
    let how = match signal {
        Some(sig) => match signal_name(sig) {
            Some(name) => format!("killed by signal {sig}, {name}"),
            None => format!("killed by signal {sig}"),
        },
        None => "it received an interrupt signal".to_string(),
    };
    let effect = if dry_run {
        "Nothing was changed; the preview is incomplete."
    } else {
        "The destination may be incomplete."
    };
    format!(
        "rsync stopped unexpectedly ({how}). It may have crashed, or the \
         system may have run out of memory, or another program ended it. \
         {effect}"
    )
}

/// Whether `argv` asks rsync for a dry run (`-n`, as [`Job::build_argv`] writes
/// it, or the long form typed into the extra arguments).
fn asks_for_dry_run(argv: &[OsString]) -> bool {
    // Only options count: after a `--` (one typed into the extra arguments)
    // rsync takes `-n` for a file name and really transfers, so a run with
    // `-- -n` is not a dry run and must not be reported as one.
    // A value that is literally `-n` (`--exclude -n` typed as two tokens)
    // would still read as a dry run here; that needs an exclude pattern named
    // "-n", and only the wording of a failure depends on it.
    argv.iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "-n" || a == "--dry-run")
}

fn signal_name(sig: i32) -> Option<&'static str> {
    Some(match sig {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        _ => return None,
    })
}

/// POSIX SIGTERM — asks rsync to stop cleanly (it exits ~20 → "cancelled").
const SIGTERM: i32 = 15;

/// How long a stopped rsync gets to leave by itself before it is killed.
///
/// SIGTERM is the good way out: rsync removes the temporary file it was
/// writing, tells its other processes to go, and exits 20. Measured on a local
/// transfer that takes a few milliseconds, so this is not a wait anyone
/// normally sees. It is long enough for a clean exit that has real work to do
/// (unlinking a large partial file on a slow disk, an ssh connection saying
/// goodbye) and short enough that a window asked to close is not still there
/// when the user has looked away and back. What a kill costs is a stray
/// `.name.XXXXXX` temporary in the destination — debris, not damage — which is
/// why waiting much longer than this to avoid one is not worth a window that
/// will not go.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(5);

/// How long SIGKILL gets to show results before the run is given up on.
///
/// A killed process cannot refuse, but it can fail to *finish*: blocked inside
/// the kernel on a dead network mount it stays until that call returns, and a
/// descendant can hold the output pipe open so the end of the stream never
/// comes. Neither is something another signal would fix, so after this the
/// run is reported as over — with the kill still pending against the process
/// for whenever the kernel lets go of it.
pub(crate) const KILL_GRACE: Duration = Duration::from_secs(2);

/// The outcome of a run, mapped through [`classify_exit`].
#[derive(Debug, Clone)]
pub struct Completion {
    pub severity: Severity,
    pub message: String,
    /// rsync's exit code, or `None` when the process was signalled/cancelled.
    pub code: Option<i32>,
}

/// What a live run is doing to the two ends — which is what decides whether
/// stopping it is worth a question, and what that question has to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// `-n`: nothing is written anywhere.
    DryRun,
    /// A real transfer.
    Transfer {
        /// `--remove-source-files`: what has transferred has left the source.
        moves: bool,
        /// Any `--delete…`: the destination is losing files as it goes.
        deletes: bool,
    },
}

impl RunKind {
    /// Read from the argv the run is actually started with rather than from
    /// the [`Job`], so a flag typed into the extra arguments counts too.
    pub fn of(mode: Mode, argv: &[OsString]) -> Self {
        if mode == Mode::Preview {
            return RunKind::DryRun;
        }
        let has = |test: &dyn Fn(&[u8]) -> bool| argv.iter().any(|a| test(a.as_bytes()));
        RunKind::Transfer {
            moves: has(&|a| a == b"--remove-source-files"),
            deletes: has(&|a| a == b"--del" || a.starts_with(b"--delete")),
        }
    }
}

/// A live rsync process. Hold it for as long as the run should live: dropping
/// it while the process is still running stops the process (see the `Drop`
/// impl). Dropping it once the run has completed does nothing.
#[derive(Debug)]
pub struct Runner {
    proc: gio::Subprocess,
    cancelled: Rc<Cell<bool>>,
    /// Set just before `on_done` is called; from then on nothing here signals.
    finished: Rc<Cell<bool>>,
    /// Cancelled to wake the watchdog: by a stop, or by the run ending.
    wake: gio::Cancellable,
    /// The two waits the watchdog applies: [`STOP_GRACE`] and [`KILL_GRACE`].
    /// Held here rather than read from the constants so the tests can stop a
    /// process without taking seven seconds over it.
    graces: Rc<Cell<(Duration, Duration)>>,
    /// Where the run's futures live, so a blocking stop can turn that loop.
    context: glib::MainContext,
    kind: RunKind,
}

impl Runner {
    /// Ask rsync to stop. The completion arrives as [`Severity::Cancelled`].
    pub fn cancel(&self) {
        self.cancelled.set(true);
        self.proc.send_signal(SIGTERM);
    }

    /// Stop the process and make sure of it: [`cancel`](Self::cancel), then
    /// SIGKILL if it has not gone within [`STOP_GRACE`], then — if even that
    /// does not end the run within [`KILL_GRACE`] — the run is given up on.
    /// Either way `on_done` fires, as `Cancelled`, within the two waits.
    ///
    /// Returns at once; the waiting is done by the main loop. Harmless on a
    /// run that has finished.
    pub fn stop(&self) {
        self.stop_within(STOP_GRACE, KILL_GRACE);
    }

    fn stop_within(&self, term_grace: Duration, kill_grace: Duration) {
        if self.finished.get() {
            return;
        }
        self.graces.set((term_grace, kill_grace));
        self.cancel();
        self.wake.cancel();
    }

    /// [`stop`](Self::stop) for when there will be no main loop afterwards
    /// (application shutdown): turns the loop itself until the run has ended.
    /// Bounded by the same two waits. `on_done` fires from inside this call,
    /// so the caller must not be holding a borrow that `on_done` needs.
    pub fn stop_and_wait(&self) {
        self.stop_and_wait_within(STOP_GRACE, KILL_GRACE);
    }

    fn stop_and_wait_within(&self, term_grace: Duration, kill_grace: Duration) {
        self.stop_within(term_grace, kill_grace);
        // The watchdog does the escalating; this only keeps its loop turning.
        // The margin is for the loop's own latency — past it something is
        // wrong with the loop, and waiting longer would not help.
        let deadline = Instant::now() + term_grace + kill_grace + Duration::from_secs(1);
        while !self.finished.get() && Instant::now() < deadline {
            if !self.context.iteration(false) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// The run has not completed yet.
    pub fn is_live(&self) -> bool {
        !self.finished.get()
    }

    pub fn kind(&self) -> RunKind {
        self.kind
    }

    /// Say what the run is. Until told otherwise a run is taken to be a plain
    /// transfer — the assumption that errs towards asking.
    pub fn with_kind(mut self, kind: RunKind) -> Self {
        self.kind = kind;
        self
    }

    /// The process id, for the tests that check it is really gone.
    #[cfg(any(test, feature = "selftest"))]
    pub(crate) fn pid(&self) -> Option<u32> {
        self.proc.identifier().and_then(|id| id.parse().ok())
    }
}

/// The last line of defence against an rsync left running with nothing to
/// stop it: a `Runner` that goes away while its process is live takes the
/// process with it. No caller has to remember to, which is the point — the
/// bug this answers was a path (closing the window) that nobody had thought
/// of as ending a run.
///
/// It cannot touch a run that has completed: `finished` is set before
/// `on_done` is called and the completion is computed before that, so by the
/// time the window lets go of the runner in its completion handler there is
/// nothing left here to signal and nothing left to classify. GSubprocess also
/// forgets the pid once it has reaped the child, so a late signal cannot land
/// on a stranger that was given the same number.
///
/// The one thing this does change: a `Runner` can no longer be dropped early
/// by code that wants the run to carry on. It said "hold it" before; now it
/// means it.
impl Drop for Runner {
    fn drop(&mut self) {
        // The waits are the defaults unless a test shortened them.
        let (term_grace, kill_grace) = self.graces.get();
        self.stop_within(term_grace, kill_grace);
    }
}

/// Have the kernel stop the child if this process dies without having done
/// so itself.
///
/// Everything else that stops a run — the close guard, the shutdown hook, the
/// signal handlers, `Drop for Runner` — is code of ours, and runs only if we
/// get to run it. A SIGKILL does not let us (the OOM killer, a session manager
/// out of patience, `kill -9`), nor does a crash, nor does GDK, which ends the
/// process on the spot when the compositor goes away — at logout, quite
/// possibly before any SIGTERM has arrived. `PR_SET_PDEATHSIG` is the one thing
/// that covers all of those: it is set in the child between fork and exec, and
/// from then on the kernel sends the child SIGTERM when its parent is gone.
///
/// Three things to know about it:
///
/// - It is tied to the **thread** that forked, not the process. GSubprocess
///   forks in the calling thread, so a run must be spawned from a thread that
///   lives as long as the run should: the main thread, in the app. Spawned
///   from a worker that then ends, rsync would be stopped mid-transfer with
///   the app still open. Do not move the spawn into a thread pool.
/// - If the parent dies before the child has made the call, nothing would ever
///   be sent. Hence the second look at the parent's pid, taken here before the
///   fork: if it has changed, the parent is already gone and the child does
///   not go on to exec.
/// - It is SIGTERM, which rsync acts on by removing its temporary file and
///   taking its own children with it. A process that ignores SIGTERM is not
///   covered; SIGKILL would cover it and cost rsync that cleanup, which is the
///   wrong trade for a backstop.
///
/// This is the one place in the crate that is allowed `unsafe`. The call has
/// no safe form in std, and the crates that offer one would each be a new
/// package in the offline release build.
#[allow(unsafe_code)]
fn tie_to_this_process(launcher: &gio::SubprocessLauncher) {
    let parent = std::process::id();
    launcher.set_child_setup(move || {
        // Between fork and exec, in a copy of a multithreaded process: only
        // async-signal-safe calls, and nothing that allocates or locks.
        // `parent_id` is getppid(2) and nothing more.
        // SAFETY: prctl and _exit are async-signal-safe and are given plain
        // integers; _exit does not return.
        let armed =
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) } == 0;
        if !armed || std::os::unix::process::parent_id() != parent {
            unsafe { libc::_exit(127) }
        }
    });
}

/// Spawn `rsync argv…` (bundled rsync resolved via PATH → `/app/bin` in the
/// sandbox), streaming its output on the main context. `on_event` fires for
/// every parsed [`Event`] as bytes arrive; `on_done` fires once at exit.
///
/// stderr is merged into stdout so a single [`StreamParser`] sees rsync's error
/// lines too. Output is read incrementally and never collected in full first,
/// so the main loop is never blocked.
///
/// rsync runs in a locale of the app's choosing, not the one the app was
/// started in: `LC_ALL=C.UTF-8` — see [`CHILD_LOCALE`] for why, and for what
/// happens where that locale does not exist. Only the child's environment is
/// changed; the app's own locale, and with it the language of its interface,
/// is not.
pub fn spawn_rsync<F, D>(
    argv: Vec<OsString>,
    on_event: F,
    on_done: D,
) -> Result<Runner, glib::Error>
where
    F: Fn(Event) + 'static,
    D: FnOnce(Completion) + 'static,
{
    spawn_program(OsStr::new("rsync"), argv, on_event, on_done)
}

/// One change to the child's environment: set `name` to the value, or remove
/// it when there is none.
type EnvEdit = (&'static str, Option<&'static str>);

/// What is changed in rsync's environment so that what it prints does not
/// depend on how the app was launched.
///
/// The locale is part of the output format, as the version is. Measured on
/// rsync 3.5.0, which reads two categories and no others:
///
/// - `LC_CTYPE` decides which bytes of a name are text. In a UTF-8 locale
///   `ñ` is written as itself; in C/POSIX — which is also what libc falls back
///   to, silently, when the locale named in the environment is not installed —
///   every byte above 0x7f is escaped and the name arrives as `\#303\#261`.
/// - `LC_NUMERIC` decides the separators. Where the decimal point is a comma
///   (`de_DE`, `fr_FR`, …) rsync writes `3.500.001` and `1,09GB/s`, and the
///   first of those is not a progress line to the parser: on such a desktop
///   the progress stopped being read at the first 1,000 bytes.
///
/// rsync's own messages are not translated and neither are the errno texts in
/// them (it never sets `LC_MESSAGES`), but the child it starts for a remote job
/// is not rsync, so that category is pinned with the rest rather than trusted.
///
/// So `LC_ALL`, which overrides every category and `LANG`, to `C.UTF-8`: a
/// UTF-8 codeset and the C conventions for everything else. `LANGUAGE` is
/// removed, so that nothing on the stream is translated whatever else changes.
///
/// `C.UTF-8` is named without first asking whether it is there. It is part of
/// the runtime the app ships on (org.gnome.Platform has `C`, `C.utf8`, `POSIX`
/// and the `en_*` family built in; every other language is an extension that
/// is installed or not), and of glibc itself since 2.35. An earlier version
/// asked libc, through `newlocale`, and fell back through `en_US.UTF-8` to the
/// user's own codeset — which took an `unsafe` block to guard against a
/// machine the app does not ship to. Where the locale is missing after all,
/// libc falls back to C: the numbers are still the ones the parser reads, and
/// names outside ASCII are shown as rsync's escapes. Nothing is misread.
///
/// The environment is otherwise the app's, untouched: the `ssh` that rsync
/// starts inherits it, `SSH_AUTH_SOCK` included.
const CHILD_LOCALE: [EnvEdit; 2] = [("LC_ALL", Some("C.UTF-8")), ("LANGUAGE", None)];

/// [`spawn_rsync`] with the program named, so the tests can put something in
/// rsync's place that behaves as rsync must never be assumed not to: ignoring
/// SIGTERM, or leaving a process behind that holds the output open.
///
/// The child gets the app's environment with [`CHILD_LOCALE`] applied to it,
/// and nothing else changed.
fn spawn_program<F, D>(
    program: &OsStr,
    argv: Vec<OsString>,
    on_event: F,
    on_done: D,
) -> Result<Runner, glib::Error>
where
    F: Fn(Event) + 'static,
    D: FnOnce(Completion) + 'static,
{
    let dry_run = asks_for_dry_run(&argv);
    let mut full: Vec<&OsStr> = Vec::with_capacity(argv.len() + 1);
    full.push(program);
    full.extend(argv.iter().map(OsString::as_os_str));

    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_MERGE,
    );
    for (name, value) in CHILD_LOCALE {
        match value {
            Some(value) => launcher.setenv(name, value, true),
            None => launcher.unsetenv(name),
        }
    }
    tie_to_this_process(&launcher);
    let proc = launcher.spawn(&full)?;
    let stdout = proc.stdout_pipe().expect("STDOUT_PIPE requested");
    let cancelled = Rc::new(Cell::new(false));
    let finished = Rc::new(Cell::new(false));
    let graces = Rc::new(Cell::new((STOP_GRACE, KILL_GRACE)));
    let wake = gio::Cancellable::new();
    // Cancelled by the watchdog to make the reader stop waiting for a process
    // that a kill did not end.
    let abandon = gio::Cancellable::new();

    glib::spawn_future_local(glib::clone!(
        #[strong]
        proc,
        #[strong]
        cancelled,
        #[strong]
        finished,
        #[strong]
        wake,
        #[strong]
        abandon,
        async move {
            let mut parser = StreamParser::new();
            loop {
                let read = gio::CancellableFuture::new(
                    stdout.read_bytes_future(8192, glib::Priority::DEFAULT),
                    abandon.clone(),
                );
                match read.await {
                    Ok(Ok(bytes)) if bytes.is_empty() => break, // EOF
                    Ok(Ok(bytes)) => {
                        // As read, undecoded: a read can end inside a
                        // character, and only the parser knows where the
                        // lines are.
                        for ev in parser.feed_bytes(&bytes) {
                            on_event(ev);
                        }
                    }
                    Ok(Err(_)) | Err(_) => break,
                }
            }
            for ev in parser.finish() {
                on_event(ev);
            }

            let reaped = gio::CancellableFuture::new(proc.wait_future(), abandon.clone())
                .await
                .is_ok();
            // `cancelled` comes first and is always set on the way to an
            // abandoned run, so the exit status is only ever asked of a process
            // that has one. Only what Foresight asked for is a cancel: a
            // signal it did not send, or rsync's "interrupted" exit 20 that it
            // did not provoke, means something else ended the run, and the
            // destination may be half done.
            let completion = if cancelled.get() || !reaped {
                Completion {
                    severity: Severity::Cancelled,
                    message: "Sync was cancelled.".to_string(),
                    code: None,
                }
            } else if proc.has_signaled() {
                Completion {
                    severity: Severity::Error,
                    message: stopped_from_outside(Some(proc.term_sig()), dry_run),
                    code: None,
                }
            } else {
                let code = proc.exit_status();
                if code == RSYNC_INTERRUPTED {
                    Completion {
                        severity: Severity::Error,
                        message: stopped_from_outside(None, dry_run),
                        code: Some(code),
                    }
                } else {
                    let (severity, message) = classify_exit(code);
                    Completion {
                        severity,
                        message,
                        code: Some(code),
                    }
                }
            };
            // In this order: the outcome is settled, then the runner is
            // disarmed, and only then does anyone hear about it — so whatever
            // `on_done` drops or stops finds a run that is already over.
            finished.set(true);
            wake.cancel();
            on_done(completion);
        }
    ));

    // The watchdog. Asleep until a stop (or the end of the run) wakes it, then
    // it is the bounded wait: it lives in the loop rather than in `stop` so
    // that `stop` can be called from anywhere, `Drop` included, without
    // needing a loop of its own or anything that can fail.
    glib::spawn_future_local(glib::clone!(
        #[strong]
        proc,
        #[strong]
        finished,
        #[strong]
        wake,
        #[strong]
        graces,
        async move {
            let _ = gio::CancellableFuture::new(std::future::pending::<()>(), wake).await;
            if finished.get() {
                return;
            }
            let (term_grace, kill_grace) = graces.get();
            glib::timeout_future(term_grace).await;
            if finished.get() {
                return;
            }
            // GSubprocess sends this only while it still holds the pid.
            proc.force_exit();
            glib::timeout_future(kill_grace).await;
            if !finished.get() {
                abandon.cancel();
            }
        }
    ));

    Ok(Runner {
        proc,
        cancelled,
        finished,
        wake,
        graces,
        context: glib::MainContext::ref_thread_default(),
        kind: RunKind::Transfer {
            moves: false,
            deletes: false,
        },
    })
}

/// Looking at processes from outside, for the tests that have to know a
/// process is gone rather than be told so by the code under test.
#[cfg(any(test, feature = "selftest"))]
pub(crate) mod procs {
    use std::time::{Duration, Instant};

    pub fn alive(pid: u32) -> bool {
        // A zombie still has an entry; it is dead for every purpose here.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z')),
            Err(_) => false,
        }
    }

    fn parent_of(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // pid (comm) state ppid … — comm may hold spaces and parentheses.
        let (_, rest) = stat.rsplit_once(") ")?;
        rest.split_whitespace().nth(1)?.parse().ok()
    }

    /// `pid` and everything descended from it. Taken *before* a stop: once
    /// the parent dies its children are re-parented and cannot be found.
    pub fn tree(pid: u32) -> Vec<u32> {
        let all: Vec<(u32, u32)> = std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter_map(|p| Some((p, parent_of(p)?)))
            .collect();
        let mut found = vec![pid];
        let mut i = 0;
        while i < found.len() {
            let parent = found[i];
            found.extend(all.iter().filter(|(_, pp)| *pp == parent).map(|(p, _)| *p));
            i += 1;
        }
        found
    }

    /// Those of `pids` still alive once `within` has passed — returning early
    /// when none are. rsync's other processes leave a moment after the one
    /// that was signalled, so "gone" has to be allowed that moment.
    pub fn survivors(pids: &[u32], within: Duration) -> Vec<u32> {
        let deadline = Instant::now() + within;
        loop {
            let left: Vec<u32> = pids.iter().copied().filter(|p| alive(*p)).collect();
            if left.is_empty() || Instant::now() >= deadline {
                return left;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Leaves a test's private context empty. GLib finalises the context wherever
/// its last reference goes, and a Rust future still in it panics there; when
/// that is a GLib worker thread the panic cannot unwind and aborts the whole
/// test binary. So everything the run left behind is dispatched, and the
/// workers get a moment to let go, before the test thread drops the context.
#[cfg(test)]
fn settle(ctx: &glib::MainContext) {
    for _ in 0..10 {
        while ctx.iteration(false) {}
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::ffi::OsStrExt;

    /// Ends the loop after 30 s so a hung child fails its test instead of
    /// wedging the suite. The timeout is attached to the test's own context:
    /// the default one is shared by every test thread, and nothing iterates it.
    fn guard_against_a_hang(ctx: &glib::MainContext, main_loop: &glib::MainLoop) {
        // The source's closure must be Send; it only ever runs in `ctx`, on this thread.
        let ml = glib::thread_guard::ThreadGuard::new(main_loop.clone());
        glib::timeout_source_new_seconds(30, None, glib::Priority::DEFAULT, move || {
            ml.get_ref().quit();
            glib::ControlFlow::Break
        })
        .attach(Some(ctx));
    }

    fn as_strs(argv: &[OsString]) -> Vec<&str> {
        argv.iter().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn preview_matches_contract() {
        let job = Job::new("/data/src", "/data/dst");
        let argv = job.build_argv(Mode::Preview);
        assert_eq!(as_strs(&argv), ["-a", "-n", "-i", "/data/src", "/data/dst"]);
    }

    #[test]
    fn sync_matches_contract() {
        let job = Job::new("/data/src", "/data/dst");
        let argv = job.build_argv(Mode::Sync);
        assert_eq!(
            as_strs(&argv),
            [
                "-a",
                "--info=progress2",
                "--out-format=%i %n%L",
                "/data/src",
                "/data/dst",
            ]
        );
    }

    #[test]
    fn delete_toggle_inserted_before_paths_in_both_modes() {
        let mut job = Job::new("/s", "/d");
        job.delete = true;
        assert_eq!(
            as_strs(&job.build_argv(Mode::Preview)),
            ["-a", "-n", "-i", "--delete", "/s", "/d"]
        );
        assert_eq!(
            as_strs(&job.build_argv(Mode::Sync)),
            [
                "-a",
                "--info=progress2",
                "--out-format=%i %n%L",
                "--delete",
                "/s",
                "/d"
            ]
        );
    }

    #[test]
    fn delete_off_by_default() {
        let job = Job::new("/s", "/d");
        assert!(!job.delete);
        assert!(!job.build_argv(Mode::Sync).iter().any(|a| a == "--delete"));
    }

    /// The reported bug: a dropped folder must arrive *as a folder*, not have
    /// its children spill loose into the destination. That means no trailing
    /// slash unless the user explicitly asks for one.
    #[test]
    fn a_lone_folder_is_passed_verbatim_so_it_nests_in_dest() {
        let argv = Job::new("/a/b", "/x").build_argv(Mode::Sync);
        assert!(argv.iter().any(|s| s.as_bytes() == b"/a/b"));
        assert!(
            !argv.iter().any(|s| s.as_bytes() == b"/a/b/"),
            "a trailing slash would spill b's contents into /x: {argv:?}"
        );
    }

    #[test]
    fn sync_contents_opts_into_a_single_trailing_slash() {
        let contents = |p: &str| Job {
            sync_contents: true,
            ..Job::new(p, "/x")
        };
        // no slash -> exactly one added
        let a = contents("/a/b").build_argv(Mode::Sync);
        assert!(a.iter().any(|s| s.as_bytes() == b"/a/b/"));
        // already slashed -> not doubled
        let b = contents("/a/b/").build_argv(Mode::Sync);
        assert!(b.iter().any(|s| s.as_bytes() == b"/a/b/"));
        assert!(!b.iter().any(|s| s.as_bytes() == b"/a/b//"));
    }

    /// `sync_contents` is a single-folder concept: a trailing slash on a file
    /// makes rsync reject it, and on a multi-source collect it is meaningless.
    #[test]
    fn sync_contents_is_ignored_unless_the_source_is_a_lone_folder() {
        let file = Job {
            sources: vec![file_source("/a/notes.txt")],
            dest: PathBuf::from("/x"),
            sync_contents: true,
            ..Default::default()
        };
        let argv = file.build_argv(Mode::Sync);
        assert!(argv.iter().any(|s| s.as_bytes() == b"/a/notes.txt"));
        assert!(!argv.iter().any(|s| s.as_bytes() == b"/a/notes.txt/"));

        let two = Job {
            sources: vec![dir_source("/a/one"), dir_source("/a/two")],
            dest: PathBuf::from("/x"),
            sync_contents: true,
            ..Default::default()
        };
        let argv = two.build_argv(Mode::Sync);
        assert!(argv.iter().any(|s| s.as_bytes() == b"/a/one"));
        assert!(argv.iter().any(|s| s.as_bytes() == b"/a/two"));
        assert!(!argv.iter().any(|s| s.as_bytes().ends_with(b"/one/")));
    }

    #[test]
    fn dest_is_passed_verbatim_without_trailing_slash() {
        let argv = Job::new("/s", "/d/e").build_argv(Mode::Preview);
        assert_eq!(argv.last().unwrap().as_bytes(), b"/d/e");
    }

    fn file_source(path: &str) -> Source {
        Source {
            path: PathBuf::from(path),
            is_dir: false,
        }
    }
    fn dir_source(path: &str) -> Source {
        Source {
            path: PathBuf::from(path),
            is_dir: true,
        }
    }

    #[test]
    fn file_source_has_no_trailing_slash() {
        // A single-file source must be passed verbatim — a trailing slash makes
        // rsync reject it as "not a directory".
        let job = Job {
            sources: vec![file_source("/a/b/notes.txt")],
            dest: PathBuf::from("/x"),
            delete: false,
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        assert!(argv.iter().any(|s| s.as_bytes() == b"/a/b/notes.txt"));
        assert!(!argv.iter().any(|s| s.as_bytes() == b"/a/b/notes.txt/"));
    }

    /// By default a folder and a file source look identical in argv — both
    /// verbatim, both landing *inside* dest. Only `sync_contents` separates them.
    #[test]
    fn dir_and_file_sources_are_both_verbatim_by_default() {
        let dir = Job {
            sources: vec![dir_source("/data/x")],
            dest: PathBuf::from("/d"),
            delete: false,
            ..Default::default()
        };
        let file = Job {
            sources: vec![file_source("/data/x")],
            ..dir.clone()
        };
        for job in [&dir, &file] {
            assert!(job
                .build_argv(Mode::Sync)
                .iter()
                .any(|s| s.as_bytes() == b"/data/x"));
        }
        let contents = Job {
            sync_contents: true,
            ..dir
        };
        assert!(contents
            .build_argv(Mode::Sync)
            .iter()
            .any(|s| s.as_bytes() == b"/data/x/"));
    }

    #[test]
    fn multiple_sources_are_each_verbatim_before_dest() {
        // Two items from different locations -> collected into dest; no source
        // gets a trailing slash (even the directory nests as dest/dl/).
        let job = Job {
            sources: vec![
                file_source("/home/u/Downloads/a.txt"),
                dir_source("/home/u/Documents/dl"),
            ],
            dest: PathBuf::from("/backup"),
            delete: false,
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        // reversed tail: [dest, source2, source1]
        let tail: Vec<&[u8]> = argv.iter().rev().take(3).map(|s| s.as_bytes()).collect();
        assert_eq!(tail[0], b"/backup");
        assert_eq!(tail[1], b"/home/u/Documents/dl");
        assert_eq!(tail[2], b"/home/u/Downloads/a.txt");
        assert!(!job.is_single_dir());
    }

    #[test]
    fn single_dir_predicate_rejects_two_dirs_and_files() {
        assert!(Job::new("/one", "/d").is_single_dir());
        let two = Job {
            sources: vec![dir_source("/one"), dir_source("/two")],
            dest: PathBuf::from("/d"),
            delete: false,
            ..Default::default()
        };
        assert!(!two.is_single_dir());
        let file = Job {
            sources: vec![file_source("/one")],
            dest: PathBuf::from("/d"),
            ..Default::default()
        };
        assert!(!file.is_single_dir());
    }

    #[test]
    fn out_format_is_one_argv_element_not_shell_split() {
        // The space inside --out-format=%i %n%L must live in a SINGLE argv
        // element; a shell string would have split it into two args.
        let argv = Job::new("/s", "/d").build_argv(Mode::Sync);
        assert!(argv.iter().any(|a| a.as_bytes() == b"--out-format=%i %n%L"));
    }

    #[test]
    fn advanced_flags_are_emitted() {
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            verbose: true,
            remove_source_files: true,
            bwlimit: Some("85M".into()),
            filters: vec![FilterRule::exclude("*.tmp"), FilterRule::exclude(".git")],
            extra_args: vec!["--checksum".into(), "--partial".into()],
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let has = |s: &str| argv.iter().any(|a| a.as_bytes() == s.as_bytes());
        assert!(has("-v"));
        assert!(has("--remove-source-files"));
        assert!(has("--bwlimit=85M"));
        assert!(has("--exclude=*.tmp"));
        assert!(has("--exclude=.git"));
        assert!(has("--checksum"));
        assert!(has("--partial"));
    }

    /// The whole reason filter rules are a list rather than a text field: a
    /// pattern with a space must reach rsync as ONE argument. There is no shell
    /// here, so `--exclude=My Documents/` is unambiguous — but only if nothing
    /// upstream split it first.
    #[test]
    fn a_filter_rule_containing_spaces_stays_a_single_argument() {
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            filters: vec![
                FilterRule::exclude("My Documents/"),
                FilterRule::include("Old Backups/**"),
            ],
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let rules: Vec<_> = argv
            .iter()
            .filter(|a| {
                a.as_bytes().starts_with(b"--exclude=") || a.as_bytes().starts_with(b"--include=")
            })
            .collect();
        assert_eq!(rules.len(), 2, "one argument per rule, not per word");
        assert_eq!(rules[0].as_bytes(), b"--exclude=My Documents/");
        assert_eq!(rules[1].as_bytes(), b"--include=Old Backups/**");
    }

    /// Each kind emits its own flag; nothing else in argv changes.
    #[test]
    fn each_filter_kind_emits_its_own_flag() {
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            filters: vec![FilterRule::include("*.jpg"), FilterRule::exclude("*")],
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let has = |s: &str| argv.iter().any(|a| a.as_bytes() == s.as_bytes());
        assert!(has("--include=*.jpg"));
        assert!(has("--exclude=*"));
    }

    /// The point of an ordered list rather than an includes set plus an
    /// excludes set: rsync takes the FIRST rule that matches, so the two orders
    /// below mean opposite things and both must be expressible. A two-list UI
    /// (all includes, then all excludes) could only ever produce the first.
    #[test]
    fn filter_rules_reach_argv_in_list_order() {
        let filters_of = |argv: &[OsString]| -> Vec<String> {
            argv.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .filter(|a| a.starts_with("--include=") || a.starts_with("--exclude="))
                .collect()
        };

        // "Only JPEGs" — the include must precede the catch-all exclude.
        let only_jpegs = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            filters: vec![
                FilterRule::include("*/"),
                FilterRule::include("*.jpg"),
                FilterRule::exclude("*"),
            ],
            ..Default::default()
        };
        assert_eq!(
            filters_of(&only_jpegs.build_argv(Mode::Sync)),
            vec!["--include=*/", "--include=*.jpg", "--exclude=*"]
        );

        // "JPEGs, but nothing under build/" — the exclude must precede the
        // include, which is precisely what an includes-first model cannot say.
        let not_in_build = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            filters: vec![
                FilterRule::exclude("build/"),
                FilterRule::include("*.jpg"),
                FilterRule::exclude("*"),
            ],
            ..Default::default()
        };
        assert_eq!(
            filters_of(&not_in_build.build_argv(Mode::Sync)),
            vec!["--exclude=build/", "--include=*.jpg", "--exclude=*"]
        );
    }

    /// Preview and Sync must filter identically, or the dry run stops
    /// predicting the transfer — the app's whole premise.
    #[test]
    fn both_modes_get_the_same_filter_rules() {
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            filters: vec![FilterRule::include("*.jpg"), FilterRule::exclude("*")],
            ..Default::default()
        };
        let rules = |mode| -> Vec<String> {
            job.build_argv(mode)
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .filter(|a| a.starts_with("--include=") || a.starts_with("--exclude="))
                .collect()
        };
        assert_eq!(rules(Mode::Preview), rules(Mode::Sync));
    }

    /// `-e` is two argv elements, and the command stays whole in the second.
    /// rsync re-tokenises that string itself, so it must arrive exactly as
    /// `ssh.rs` quoted it — anything splitting it here would silently drop the
    /// host-key policy and fall back to ssh's defaults.
    #[test]
    fn the_remote_shell_reaches_argv_as_one_element() {
        let shell = "ssh -o 'UserKnownHostsFile=/a b/known_hosts' -o StrictHostKeyChecking=yes";
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            remote_shell: Some(shell.into()),
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let at = argv
            .iter()
            .position(|a| a.as_bytes() == b"-e")
            .expect("-e emitted");
        assert_eq!(argv[at + 1].as_bytes(), shell.as_bytes());
    }

    #[test]
    fn no_remote_shell_means_no_dash_e() {
        let argv = Job::new("/s", "/d").build_argv(Mode::Sync);
        assert!(!argv.iter().any(|a| a.as_bytes() == b"-e"));
    }

    /// The escape hatch has to stay an escape hatch: a `-e` typed into Extra
    /// arguments is emitted later, and rsync takes the last one.
    #[test]
    fn a_user_supplied_remote_shell_still_wins() {
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            remote_shell: Some("ssh -o StrictHostKeyChecking=yes".into()),
            extra_args: vec!["-e".into(), "ssh -p 2222".into()],
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let positions: Vec<_> = argv
            .iter()
            .enumerate()
            .filter(|(_, a)| a.as_bytes() == b"-e")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(positions.len(), 2, "both are emitted: {argv:?}");
        assert_eq!(argv[positions[1] + 1].as_bytes(), b"ssh -p 2222");
    }

    /// A remote destination replaces the local one and is the last operand.
    #[test]
    fn a_remote_destination_replaces_the_local_one() {
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/unused"),
            remote: Some(Remote::Dest("miguel@nas.local:/srv/backup".into())),
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        assert_eq!(
            argv.last().unwrap().as_bytes(),
            b"miguel@nas.local:/srv/backup"
        );
        assert!(
            !argv.iter().any(|a| a.as_bytes() == b"/unused"),
            "the local dest must not also be emitted: {argv:?}"
        );
        assert!(argv.iter().any(|a| a.as_bytes() == b"/s"), "{argv:?}");
    }

    /// A remote source replaces the local sources and comes before the dest.
    #[test]
    fn a_remote_source_replaces_the_local_ones() {
        let job = Job {
            sources: vec![dir_source("/unused")],
            dest: PathBuf::from("/local/dest"),
            remote: Some(Remote::Source("miguel@nas.local:/srv/photos".into())),
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let src = argv
            .iter()
            .position(|a| a.as_bytes() == b"miguel@nas.local:/srv/photos")
            .expect("remote source emitted");
        let dst = argv
            .iter()
            .position(|a| a.as_bytes() == b"/local/dest")
            .expect("local dest emitted");
        assert!(src < dst, "source precedes destination: {argv:?}");
        assert!(!argv.iter().any(|a| a.as_bytes() == b"/unused"));
    }

    /// The trailing-slash rule is for folders the user *picked*. A remote path
    /// was typed, so appending to it would change what they asked for — and
    /// `sync_contents` must not reach across the network to do that.
    #[test]
    fn a_remote_operand_never_grows_a_trailing_slash() {
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            remote: Some(Remote::Dest("u@h:/srv/backup".into())),
            sync_contents: true,
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        assert_eq!(argv.last().unwrap().as_bytes(), b"u@h:/srv/backup");

        // ...and the same for a remote source, where sync_contents would
        // otherwise be the one place a slash could sneak in.
        let job = Job {
            sources: vec![],
            dest: PathBuf::from("/d"),
            remote: Some(Remote::Source("u@h:/srv/photos".into())),
            sync_contents: true,
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        assert!(argv.iter().any(|a| a.as_bytes() == b"u@h:/srv/photos"));
        assert!(!argv.iter().any(|a| a.as_bytes() == b"u@h:/srv/photos/"));
    }

    /// A remote path with a space is safe **without** `--secluded-args`, and we
    /// deliberately do not send it.
    ///
    /// This started as the opposite: `-s` looked like the flag that keeps the
    /// app's no-shell promise on the far machine. Measuring it said otherwise.
    /// Since 3.2.4 rsync backslash-escapes shell-active characters in remote
    /// args **by default**, so spaces are already protected — verified by
    /// pushing to a remote `my backups/` over ssh with and without `-s` and
    /// getting the same correct result. And `-s` does not buy literal
    /// wildcards either: it moves wildcard expansion from the remote shell to
    /// the remote *rsync*, which still expands them.
    ///
    /// What it does cost is real: `-s` is refused by restricted shells like
    /// `rrsync`, which is exactly how a careful person locks down a backup
    /// target. Sending it by default would break the best-configured
    /// destinations to fix a problem rsync already fixed.
    #[test]
    fn remote_jobs_do_not_send_secluded_args() {
        let remote = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            remote: Some(Remote::Dest("u@h:/srv/my backups".into())),
            ..Default::default()
        };
        assert!(
            !remote
                .build_argv(Mode::Sync)
                .iter()
                .any(|a| a.as_bytes() == b"-s"),
            "-s breaks rrsync targets and rsync's default escaping already covers this"
        );
    }

    /// `--delete` and *Sync folder contents* are offered only for a lone
    /// directory. A remote source cannot be known to be one — nothing here
    /// stat'd the far end — so the options must not be offered for it. A remote
    /// *destination* is unaffected: the local source is still a folder we
    /// picked and can see.
    #[test]
    fn a_remote_source_is_never_a_known_single_directory() {
        let pull = Job {
            sources: vec![],
            dest: PathBuf::from("/d"),
            remote: Some(Remote::Source("u@h:/srv/photos".into())),
            ..Default::default()
        };
        assert!(!pull.is_single_dir());

        let push = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            remote: Some(Remote::Dest("u@h:/srv/backup".into())),
            ..Default::default()
        };
        assert!(
            push.is_single_dir(),
            "the local side is still a known folder"
        );
    }

    #[test]
    fn bwlimit_none_or_empty_omits_the_flag() {
        for bw in [None, Some(String::new())] {
            let job = Job {
                sources: vec![dir_source("/s")],
                dest: PathBuf::from("/d"),
                bwlimit: bw,
                ..Default::default()
            };
            assert!(!job
                .build_argv(Mode::Sync)
                .iter()
                .any(|a| a.as_bytes().starts_with(b"--bwlimit")));
        }
    }

    #[test]
    fn bwlimit_carries_the_unit_suffix() {
        // 85 MB/s must reach rsync as --bwlimit=85M, not a raw KB number.
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            bwlimit: Some("85M".into()),
            ..Default::default()
        };
        assert!(job
            .build_argv(Mode::Sync)
            .iter()
            .any(|a| a.as_bytes() == b"--bwlimit=85M"));
    }

    #[test]
    fn reporting_flags_come_after_user_flags_so_they_win() {
        // A user who types --info=... in extra args must not defeat our
        // --info=progress2: ours is emitted later, and rsync takes the last.
        let job = Job {
            sources: vec![dir_source("/s")],
            dest: PathBuf::from("/d"),
            extra_args: vec!["--info=flist2".into()],
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let user = argv.iter().position(|a| a.as_bytes() == b"--info=flist2");
        let ours = argv
            .iter()
            .position(|a| a.as_bytes() == b"--info=progress2");
        assert!(user.unwrap() < ours.unwrap(), "ours must be last: {argv:?}");
    }

    #[test]
    fn advanced_flags_precede_the_paths() {
        let job = Job {
            sources: vec![file_source("/s/a.txt")],
            dest: PathBuf::from("/d"),
            filters: vec![FilterRule::exclude("*.bak")],
            ..Default::default()
        };
        let argv = job.build_argv(Mode::Sync);
        let exclude = argv.iter().position(|a| a.as_bytes() == b"--exclude=*.bak");
        let src = argv.iter().position(|a| a.as_bytes() == b"/s/a.txt");
        assert!(exclude.unwrap() < src.unwrap());
    }

    #[test]
    fn non_utf8_path_is_preserved_byte_for_byte() {
        use std::os::unix::ffi::OsStrExt;
        let src = PathBuf::from(OsStr::from_bytes(b"/bad/\xff\xfename"));
        let argv = Job::new(&src, "/d").build_argv(Mode::Preview);
        assert!(argv.iter().any(|a| a.as_bytes() == b"/bad/\xff\xfename"));
        // ...and the opt-in slash is appended to the raw bytes, not to a lossy
        // UTF-8 round-trip of them.
        let contents = Job {
            sync_contents: true,
            ..Job::new(&src, "/d")
        };
        assert!(contents
            .build_argv(Mode::Preview)
            .iter()
            .any(|a| a.as_bytes() == b"/bad/\xff\xfename/"));
    }

    // -- engine runner: drives real rsync through spawn_rsync ---------------

    fn rsync_available() -> bool {
        std::process::Command::new("rsync")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// End-to-end: spawn real rsync via `spawn_rsync`, pump a glib main loop,
    /// and assert the streamed events, the mapped completion, and the actual
    /// file copy. Exercises the incremental reader + StreamParser wiring.
    #[test]
    fn spawn_rsync_streams_events_and_copies() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        let tmp = std::env::temp_dir().join(format!("foresight-test-{}", std::process::id()));
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"hello world").unwrap();
        std::fs::write(src.join("sub/b.txt"), vec![b'x'; 4096]).unwrap();

        let changes: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let saw_progress = Rc::new(Cell::new(false));
        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));

        let job = Job {
            sources: vec![Source {
                path: src.clone(),
                is_dir: true,
            }],
            dest: dst.clone(),
            delete: false,
            ..Default::default()
        };

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            // Held until the loop is done: a dropped Runner stops its process.
            let _runner = {
                let changes = changes.clone();
                let saw_progress = saw_progress.clone();
                let completion = completion.clone();
                let ml = main_loop.clone();
                let on_event = move |ev: Event| match ev {
                    Event::Change(c) => changes.borrow_mut().push(c.path),
                    Event::Progress(_) => saw_progress.set(true),
                    Event::Message(_) | Event::Filter(_) => {}
                };
                let on_done = move |c: Completion| {
                    *completion.borrow_mut() = Some(c);
                    ml.quit();
                };
                spawn_rsync(job.build_argv(Mode::Sync), on_event, on_done).expect("spawn rsync")
            };

            // Safety valve so a hung child can't wedge the test suite.
            guard_against_a_hang(&ctx, &main_loop);
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let completion = completion.borrow().clone().expect("on_done fired");
        assert_eq!(completion.severity, Severity::Success, "{completion:?}");
        assert_eq!(completion.code, Some(0));

        let changes = changes.borrow();
        assert!(
            changes.iter().any(|p| p == "src/a.txt"),
            "expected src/a.txt in itemized changes, got {changes:?}"
        );
        assert!(saw_progress.get(), "expected at least one progress event");

        // The folder arrived as a folder: dst/src/…, not dst/… .
        assert_eq!(
            std::fs::read(dst.join("src/a.txt")).unwrap(),
            b"hello world"
        );
        assert!(dst.join("src/sub/b.txt").exists());
        assert!(
            !dst.join("a.txt").exists(),
            "source contents must not spill loose into the destination"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The opt-in inverse: `sync_contents` makes dest a copy of the folder's
    /// children, which is what `--delete` mirroring wants.
    #[test]
    fn spawn_rsync_sync_contents_spills_children_into_dest() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        let tmp = std::env::temp_dir().join(format!("foresight-contents-{}", std::process::id()));
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"hello world").unwrap();

        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
        let job = Job {
            sources: vec![Source {
                path: src.clone(),
                is_dir: true,
            }],
            dest: dst.clone(),
            sync_contents: true,
            ..Default::default()
        };

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let ml = main_loop.clone();
            let comp = completion.clone();
            let _runner = spawn_rsync(
                job.build_argv(Mode::Sync),
                |_ev| {},
                move |c: Completion| {
                    *comp.borrow_mut() = Some(c);
                    ml.quit();
                },
            )
            .expect("spawn rsync");
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let completion = completion.borrow().clone().expect("on_done fired");
        assert_eq!(completion.severity, Severity::Success, "{completion:?}");
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"hello world");
        assert!(!dst.join("src").exists(), "contents mode must not nest");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A single-file source (`source_is_dir: false`) lands as `dest/<file>`.
    #[test]
    fn spawn_rsync_copies_a_single_file() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        let tmp = std::env::temp_dir().join(format!("foresight-file-{}", std::process::id()));
        let src_dir = tmp.join("src");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        // Two files exist in the source dir, but we transfer only ONE of them.
        std::fs::write(src_dir.join("wanted.txt"), b"just me").unwrap();
        std::fs::write(src_dir.join("other.txt"), b"not me").unwrap();

        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
        let job = Job {
            sources: vec![Source {
                path: src_dir.join("wanted.txt"),
                is_dir: false,
            }],
            dest: dst.clone(),
            delete: false,
            ..Default::default()
        };

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let ml = main_loop.clone();
            let comp = completion.clone();
            let _runner = spawn_rsync(
                job.build_argv(Mode::Sync),
                |_ev| {},
                move |c: Completion| {
                    *comp.borrow_mut() = Some(c);
                    ml.quit();
                },
            )
            .expect("spawn rsync");
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let completion = completion.borrow().clone().expect("on_done fired");
        assert_eq!(completion.severity, Severity::Success, "{completion:?}");

        // The one file landed at dest/wanted.txt; the sibling did NOT come along.
        assert_eq!(std::fs::read(dst.join("wanted.txt")).unwrap(), b"just me");
        assert!(
            !dst.join("other.txt").exists(),
            "single-file transfer must not pull in siblings"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Two files from *different* source directories both land in one dest.
    #[test]
    fn spawn_rsync_collects_files_from_two_locations() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        let tmp = std::env::temp_dir().join(format!("foresight-multi-{}", std::process::id()));
        let loc_a = tmp.join("downloads");
        let loc_b = tmp.join("documents");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(&loc_a).unwrap();
        std::fs::create_dir_all(&loc_b).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(loc_a.join("from_downloads.txt"), b"A").unwrap();
        std::fs::write(loc_b.join("from_documents.txt"), b"B").unwrap();

        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
        let job = Job {
            sources: vec![
                Source {
                    path: loc_a.join("from_downloads.txt"),
                    is_dir: false,
                },
                Source {
                    path: loc_b.join("from_documents.txt"),
                    is_dir: false,
                },
            ],
            dest: dst.clone(),
            delete: false,
            ..Default::default()
        };

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let ml = main_loop.clone();
            let comp = completion.clone();
            let _runner = spawn_rsync(
                job.build_argv(Mode::Sync),
                |_ev| {},
                move |c: Completion| {
                    *comp.borrow_mut() = Some(c);
                    ml.quit();
                },
            )
            .expect("spawn rsync");
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let completion = completion.borrow().clone().expect("on_done fired");
        assert_eq!(completion.severity, Severity::Success, "{completion:?}");
        // Both files, from two different locations, are now in dest.
        assert_eq!(std::fs::read(dst.join("from_downloads.txt")).unwrap(), b"A");
        assert_eq!(std::fs::read(dst.join("from_documents.txt")).unwrap(), b"B");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// An itemized change as the tests below compare it: path and `%L` target.
    type Named = (String, Option<String>);

    /// Runs `rsync argv…` under the given `LC_ALL` through the real read loop
    /// and returns every itemized change as `(path, link_target)`, with the
    /// exit code. The locale is set on the child alone, through `env`, so the
    /// other tests' processes never see it.
    fn changes_under_locale(lc_all: &str, argv: Vec<OsString>) -> (Option<i32>, Vec<Named>) {
        let changes: Rc<RefCell<Vec<Named>>> = Rc::default();
        let code: Rc<Cell<Option<i32>>> = Rc::default();

        let mut full = vec![
            OsString::from(format!("LC_ALL={lc_all}")),
            OsString::from("rsync"),
        ];
        full.extend(argv);

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let on_event = {
                let changes = changes.clone();
                move |ev: Event| {
                    if let Event::Change(c) = ev {
                        changes.borrow_mut().push((c.path, c.link_target));
                    }
                }
            };
            let on_done = {
                let code = code.clone();
                let ml = main_loop.clone();
                move |c: Completion| {
                    code.set(c.code);
                    ml.quit();
                }
            };
            // Held to the end of the run: a `Runner` that is dropped while its
            // process is live stops the process.
            let _runner =
                spawn_program(OsStr::new("env"), full, on_event, on_done).expect("spawn rsync");
            guard_against_a_hang(&ctx, &main_loop);
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let changes = changes.borrow().clone();
        (code.get(), changes)
    }

    /// Issue #9, against the real binary. The read loop takes rsync's output
    /// 8192 bytes at a time, so with enough names some read ends inside a
    /// character; decoded per read, both halves became U+FFFD and the path
    /// shown was not a path on disk.
    ///
    /// The names are 2-, 3- and 4-byte characters behind a prefix whose length
    /// changes from one file to the next, so that the boundaries do not all
    /// fall at the same place in a name. Every path that arrives has to be one
    /// that was created, and every one created has to arrive.
    #[test]
    fn non_ascii_names_survive_the_read_boundaries() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = std::env::temp_dir().join(format!("foresight-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _cleanup = Cleanup(tmp.clone());
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        const FILES: usize = 1200;
        let mut expected: std::collections::BTreeSet<Named> = Default::default();
        expected.insert(("src/".to_string(), None));
        let mut output_bytes = 0;
        for i in 0..FILES {
            let name = format!("{}ñandú-日本語-😀-é{i:04}.txt", "a".repeat(i % 7));
            std::fs::write(src.join(&name), b"x").unwrap();
            // "<11 flags> src/<name>\n"
            output_bytes += 11 + 1 + 4 + name.len() + 1;
            expected.insert((format!("src/{name}"), None));
        }
        // `%L`: the target is a name too, and sits at the end of the line.
        std::os::unix::fs::symlink("ñandú-日本語-😀-é0000.txt", src.join("lien-é")).unwrap();
        expected.insert((
            "src/lien-é".to_string(),
            Some("ñandú-日本語-😀-é0000.txt".to_string()),
        ));
        assert!(
            output_bytes > 4 * 8192,
            "the itemized lines must span several reads, got {output_bytes} bytes"
        );

        let job = Job {
            sources: vec![Source {
                path: src.clone(),
                is_dir: true,
            }],
            dest: dst.clone(),
            ..Default::default()
        };

        // The dry run first, while the destination is still empty; then the
        // transfer, whose lines are interleaved with `\r`-terminated progress.
        for mode in [Mode::Preview, Mode::Sync] {
            let (code, changes) = changes_under_locale("C.UTF-8", job.build_argv(mode));
            assert_eq!(code, Some(0), "{mode:?}");

            let ascii_only = changes
                .iter()
                .all(|(p, _)| p.is_ascii() && (p == "src/" || p.contains("\\#")));
            if ascii_only && !changes.is_empty() {
                // rsync escaped every byte above 0x7f, which is what it does
                // when the locale it was given does not exist.
                eprintln!("skipping: no C.UTF-8 locale for rsync to run under");
                return;
            }

            for (path, target) in &changes {
                assert!(
                    !path.contains('\u{FFFD}')
                        && !target.as_deref().unwrap_or("").contains('\u{FFFD}'),
                    "{mode:?}: a character was split: {path:?} -> {target:?}"
                );
                assert!(
                    expected.contains(&(path.clone(), target.clone())),
                    "{mode:?}: not a name that exists: {path:?} -> {target:?}"
                );
            }
            let received: std::collections::BTreeSet<_> = changes.iter().cloned().collect();
            assert_eq!(received.len(), changes.len(), "{mode:?}: a path twice");
            assert_eq!(received.len(), expected.len(), "{mode:?}: paths missing");
        }

        // What arrived is what is on disk.
        let on_disk = std::fs::read_dir(dst.join("src")).unwrap().count();
        assert_eq!(on_disk, FILES + 1);
    }

    /// The other half of the measurement: what reaches the parser is decided
    /// by rsync's locale. In the C locale rsync escapes every byte above 0x7f
    /// as `\#ooo`, and escapes bytes that are not valid UTF-8 in a UTF-8 locale
    /// the same way — so the path in an event is the text rsync printed, not
    /// always the name on disk.
    #[test]
    fn rsync_escapes_what_its_locale_cannot_show() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = std::env::temp_dir().join(format!("foresight-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _cleanup = Cleanup(tmp.clone());
        let src = tmp.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(tmp.join("dst")).unwrap();
        std::fs::write(src.join("ñ.txt"), b"x").unwrap();
        // Latin-1 é, then a lone 0xff: valid in no UTF-8 locale.
        let latin1 = OsString::from_vec(b"latin1-\xe9-\xff.txt".to_vec());
        if std::fs::write(src.join(&latin1), b"x").is_err() {
            eprintln!("skipping: this filesystem refuses names that are not UTF-8");
            return;
        }

        let job = Job {
            sources: vec![Source {
                path: src.clone(),
                is_dir: true,
            }],
            dest: tmp.join("dst"),
            ..Default::default()
        };
        let paths = |lc_all: &str| -> Vec<String> {
            let (code, changes) = changes_under_locale(lc_all, job.build_argv(Mode::Preview));
            assert_eq!(code, Some(0), "{lc_all}");
            changes.into_iter().map(|(p, _)| p).collect()
        };

        assert_eq!(
            paths("C"),
            ["src/", r"src/latin1-\#351-\#377.txt", r"src/\#303\#261.txt"]
        );

        let utf8 = paths("C.UTF-8");
        if utf8.iter().any(|p| p == r"src/\#303\#261.txt") {
            eprintln!("skipping the UTF-8 half: no C.UTF-8 locale for rsync to run under");
            return;
        }
        assert_eq!(utf8, ["src/", r"src/latin1-\#351-\#377.txt", "src/ñ.txt"]);
    }

    // -- the locale rsync runs in -------------------------------------------

    /// The pin does not depend on anything: not on what the app was started
    /// in, and not on what is installed. It is these two edits, always.
    #[test]
    fn the_locale_is_pinned_whole_and_unconditionally() {
        assert_eq!(
            CHILD_LOCALE,
            [("LC_ALL", Some("C.UTF-8")), ("LANGUAGE", None)]
        );
    }

    /// Runs `program argv…` through the real spawn and read loop and returns
    /// how it ended with every event it produced.
    fn run_to_the_end(program: &str, argv: Vec<OsString>) -> (Completion, Vec<Event>) {
        let events: Rc<RefCell<Vec<Event>>> = Rc::default();
        let completion: Rc<RefCell<Option<Completion>>> = Rc::default();

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let on_event = {
                let events = events.clone();
                move |ev: Event| events.borrow_mut().push(ev)
            };
            let on_done = {
                let completion = completion.clone();
                let ml = main_loop.clone();
                move |c: Completion| {
                    *completion.borrow_mut() = Some(c);
                    ml.quit();
                }
            };
            // Held to the end of the run: a `Runner` that is dropped while its
            // process is live stops the process.
            let _runner = if program == "rsync" {
                spawn_rsync(argv, on_event, on_done)
            } else {
                spawn_program(OsStr::new(program), argv, on_event, on_done)
            }
            .expect("spawn");
            guard_against_a_hang(&ctx, &main_loop);
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let completion = completion.borrow().clone().expect("on_done fired");
        let events = events.borrow().clone();
        (completion, events)
    }

    /// The pin is `setenv` on the launcher and nothing else: the child has the
    /// app's environment, with the locale variables changed. What `ssh` needs
    /// to find the agent is in there with the rest.
    #[test]
    fn the_child_has_the_apps_environment_with_the_locale_pinned() {
        let (completion, events) = run_to_the_end("env", vec![]);
        assert_eq!(completion.code, Some(0), "{completion:?}");

        let theirs: std::collections::BTreeMap<String, String> = events
            .iter()
            .filter_map(|ev| match ev {
                Event::Message(m) => m.text.split_once('='),
                _ => None,
            })
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();

        for (name, value) in CHILD_LOCALE {
            let value = value.map(str::to_string);
            assert_eq!(theirs.get(name), value.as_ref(), "{name}");
        }

        let mut compared = 0;
        for (name, value) in std::env::vars_os() {
            let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
                continue;
            };
            // `env` prints a line per variable, so one whose value has lines
            // of its own cannot be read back; `_` is the shell's, not ours.
            let pinned = CHILD_LOCALE.iter().any(|(n, _)| *n == name);
            if pinned || name == "_" || value.contains(['\n', '\r']) {
                continue;
            }
            // The parser trims a line, and the values are read through it.
            assert_eq!(
                theirs.get(name).map(|v| v.trim()),
                Some(value.trim()),
                "{name}"
            );
            compared += 1;
        }
        assert!(compared > 0, "PATH at least is always there");
        if let Some(sock) = std::env::var_os("SSH_AUTH_SOCK") {
            assert_eq!(
                theirs
                    .get("SSH_AUTH_SOCK")
                    .map(|v| OsString::from(v.trim())),
                Some(sock),
                "the agent socket has to reach ssh"
            );
        }
    }

    /// Marks the process that [`under_a_hostile_locale`] does its work in.
    const HOSTILE: &str = "FORESIGHT_TEST_HOSTILE_LOCALE";

    /// Every variable libc or gettext reads a locale from.
    const LOCALE_VARS: [&str; 6] = [
        "LC_ALL",
        "LC_CTYPE",
        "LC_NUMERIC",
        "LC_MESSAGES",
        "LANG",
        "LANGUAGE",
    ];

    /// What rsync prints must not depend on the locale the app was started
    /// in, so the app is started in the ones that went wrong: C, where names
    /// were escaped; a locale that is not installed, which is C without saying
    /// so; and one whose decimal point is a comma, where `3.500.001` was not a
    /// progress line.
    ///
    /// The environment belongs to the whole process and the tests share it,
    /// one thread each, so it is not changed here. This test starts the test
    /// binary again — that one test of it, [`under_a_hostile_locale`] — with
    /// the locale in the environment of that process alone, which is also the
    /// honest way round: the locale is then hostile from the first instruction,
    /// as it is for an app launched in it.
    #[test]
    fn rsync_output_does_not_depend_on_the_locale_of_the_app() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        let hostile: [&[(&str, &str)]; 3] = [
            &[("LC_ALL", "C")],
            &[("LANG", "xx_XX.UTF-8")],
            &[
                ("LANG", "de_DE.UTF-8"),
                ("LC_ALL", "de_DE.UTF-8"),
                ("LANGUAGE", "de"),
            ],
        ];
        let me = std::env::current_exe().expect("the test binary");
        for vars in hostile {
            let mut helper = std::process::Command::new(&me);
            helper
                .args(["--exact", "job::tests::under_a_hostile_locale"])
                .args(["--nocapture", "--test-threads=1"])
                .env(HOSTILE, format!("{vars:?}"));
            for name in LOCALE_VARS {
                helper.env_remove(name);
            }
            helper.envs(vars.iter().copied());

            let out = helper.output().expect("run the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "{vars:?}: {}\n{stdout}\n{stderr}",
                out.status
            );
            // A filter that matched nothing is a success too.
            assert!(
                stdout.contains("test result: ok. 1 passed"),
                "{vars:?}: the helper did not run its test\n{stdout}\n{stderr}"
            );
        }
    }

    /// The work of [`rsync_output_does_not_depend_on_the_locale_of_the_app`],
    /// done in a process of its own. Run with the rest of the suite it has
    /// nothing to do and passes.
    #[test]
    fn under_a_hostile_locale() {
        let Some(hostile) = std::env::var_os(HOSTILE) else {
            return;
        };

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                // The copy has the mode of the original, and a folder that
                // cannot be listed cannot be removed with what is in it.
                for locked in ["src/cerrado", "dst/src/cerrado"] {
                    let open = std::fs::Permissions::from_mode(0o755);
                    let _ = std::fs::set_permissions(self.0.join(locked), open);
                }
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = std::env::temp_dir().join(format!("foresight-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cleanup = Cleanup(tmp.clone());
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(src.join("cerrado")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        const NAMES: [&str; 3] = ["año ñ.txt", "日本語.txt", "emoji 😀.txt"];
        // Large enough that the byte count is written with separators.
        const BIG: usize = 3_500_000;
        for name in NAMES {
            std::fs::write(src.join(name), b"x").unwrap();
        }
        std::fs::write(src.join("big.bin"), vec![0u8; BIG]).unwrap();
        std::os::unix::fs::symlink("año ñ.txt", src.join("lien-é")).unwrap();
        let total = (BIG + NAMES.len()) as u64;

        let unreadable = {
            use std::os::unix::fs::PermissionsExt;
            let locked = src.join("cerrado");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // Not so for root, who reads what it likes.
            std::fs::read_dir(&locked).is_err()
        };

        // Whether names can be promised: only where the locale that is pinned
        // exists. Where it does not, libc gives rsync C and the names arrive
        // escaped — which is what the pin is documented to do there.
        let whole = std::process::Command::new("locale")
            .arg("-a")
            .output()
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("C.utf8") || l.eq_ignore_ascii_case("C.UTF-8"))
            })
            .unwrap_or(false);
        if !whole {
            eprintln!("no C.UTF-8 here: names are not checked");
        }

        let job = Job {
            sources: vec![Source {
                path: src.clone(),
                is_dir: true,
            }],
            dest: dst.clone(),
            ..Default::default()
        };

        for mode in [Mode::Preview, Mode::Sync] {
            let at = format!("{hostile:?} {mode:?}");
            let (completion, events) = run_to_the_end("rsync", job.build_argv(mode));

            let changes: Vec<(&str, Option<&str>)> = events
                .iter()
                .filter_map(|ev| match ev {
                    Event::Change(c) => Some((c.path.as_str(), c.link_target.as_deref())),
                    _ => None,
                })
                .collect();
            if whole {
                for name in NAMES {
                    let path = format!("src/{name}");
                    assert!(
                        changes.contains(&(path.as_str(), None)),
                        "{at}: {path:?} is not in {changes:?}"
                    );
                }
                assert!(
                    changes.contains(&("src/lien-é", Some("año ñ.txt"))),
                    "{at}: the link is not in {changes:?}"
                );
                assert!(
                    !changes.iter().any(|(path, _)| path.contains("\\#")),
                    "{at}: a name was escaped: {changes:?}"
                );
            }

            let messages: Vec<&rsync_events::Message> = events
                .iter()
                .filter_map(|ev| match ev {
                    Event::Message(m) => Some(m),
                    _ => None,
                })
                .collect();
            if unreadable {
                assert_eq!(completion.code, Some(23), "{at}: {completion:?}");
                assert!(
                    messages.iter().any(|m| m.is_error
                        && m.text.starts_with("rsync: [sender] opendir ")
                        && m.text.ends_with("failed: Permission denied (13)")),
                    "{at}: the error was not collected: {messages:?}"
                );
            } else {
                assert_eq!(completion.code, Some(0), "{at}: {completion:?}");
            }

            if mode == Mode::Sync {
                let last = events
                    .iter()
                    .rev()
                    .find_map(|ev| match ev {
                        Event::Progress(p) => Some(p),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{at}: no progress at all in {events:?}"));
                assert_eq!(last.bytes_done, total, "{at}: {last:?}");
                assert_eq!(last.check_phase.as_deref(), Some("to-chk"), "{at}");
                assert_eq!(last.check_remaining, Some(0), "{at}");
                // Since 3.5.2 a rate has three significant digits, so it may
                // have no point at all ("500MB/s") or a thousands separator
                // ("113,295B/s"). What a leaked locale would add is a decimal
                // comma: one followed by fewer than three digits.
                let decimal_comma = last
                    .rate_human
                    .split(',')
                    .skip(1)
                    .any(|after| after.chars().take_while(char::is_ascii_digit).count() < 3);
                assert!(
                    !decimal_comma,
                    "{at}: the rate has a decimal comma: {last:?}"
                );
                // A progress line the parser did not know is a message. The
                // very last one is: rsync ends it with nothing, and the
                // summary of a run that had errors follows it on the same
                // line. That is so in every locale and is not judged here.
                assert!(
                    !messages
                        .iter()
                        .any(|m| m.text.contains("/s ") && !m.text.contains(")rsync error: ")),
                    "{at}: a progress line was not read: {messages:?}"
                );
            }
        }

        assert_eq!(std::fs::read(dst.join("src/año ñ.txt")).unwrap(), b"x");
        drop(cleanup);
        assert!(!tmp.exists(), "{} was left behind", tmp.display());
        // The app's own locale is as it was: only the child's was set.
        assert_eq!(std::env::var_os("LC_ALL").is_some(), {
            let hostile = hostile.to_string_lossy();
            hostile.contains("LC_ALL")
        });
    }

    /// Filter rules against the real engine, not just the argv we build.
    ///
    /// Runs the same tree twice, changing only where `--exclude=build/` sits
    /// relative to `--include=*.jpg`. rsync obeys the first rule that matches,
    /// so the two orders must land different files — this is the behaviour the
    /// ordered list exists to give users, and the assertion that would fail if
    /// anything upstream ever sorted or grouped the rules.
    #[test]
    fn filter_rule_order_decides_what_real_rsync_copies() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        let tmp = std::env::temp_dir().join(format!("foresight-filters-{}", std::process::id()));
        let src = tmp.join("src");
        std::fs::create_dir_all(src.join("photos")).unwrap();
        std::fs::create_dir_all(src.join("build")).unwrap();
        std::fs::write(src.join("keep.jpg"), b"jpg").unwrap();
        std::fs::write(src.join("notes.txt"), b"txt").unwrap();
        std::fs::write(src.join("photos/a.jpg"), b"jpg").unwrap();
        std::fs::write(src.join("photos/b.txt"), b"txt").unwrap();
        std::fs::write(src.join("build/gen.jpg"), b"jpg").unwrap();

        let run = |dst: &Path, filters: Vec<FilterRule>| {
            std::fs::create_dir_all(dst).unwrap();
            let job = Job {
                sources: vec![Source {
                    path: src.clone(),
                    is_dir: true,
                }],
                dest: dst.to_path_buf(),
                sync_contents: true, // children land directly in dst
                filters,
                ..Default::default()
            };
            let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
            let ctx = glib::MainContext::new();
            ctx.with_thread_default(|| {
                let main_loop = glib::MainLoop::new(Some(&ctx), false);
                let ml = main_loop.clone();
                let comp = completion.clone();
                let _runner = spawn_rsync(
                    job.build_argv(Mode::Sync),
                    |_ev| {},
                    move |c: Completion| {
                        *comp.borrow_mut() = Some(c);
                        ml.quit();
                    },
                )
                .expect("spawn rsync");
                main_loop.run();
                drop(_runner);
                settle(&ctx);
            })
            .expect("run with thread-default context");
            let completion = completion.borrow().clone().expect("on_done fired");
            assert_eq!(completion.severity, Severity::Success, "{completion:?}");
        };

        // "Every JPEG except anything under build/" — the exclude is first, so
        // it decides build/ before the include ever sees what is inside it.
        let guarded = tmp.join("guarded");
        run(
            &guarded,
            vec![
                FilterRule::exclude("build/"),
                FilterRule::include("*/"),
                FilterRule::include("*.jpg"),
                FilterRule::exclude("*"),
            ],
        );
        assert!(guarded.join("keep.jpg").exists(), "a JPEG at the top level");
        assert!(
            guarded.join("photos/a.jpg").exists(),
            "a JPEG in a subfolder"
        );
        assert!(!guarded.join("notes.txt").exists(), "--exclude=* drops it");
        assert!(
            !guarded.join("photos/b.txt").exists(),
            "--exclude=* drops it"
        );
        assert!(
            !guarded.join("build").exists(),
            "the exclude runs before the include, so build/ never opens"
        );

        // The same four rules with the exclude moved last: now --include=*.jpg
        // matches build/gen.jpg first and the file comes through. Nothing but
        // rule order differs between the two runs.
        let open = tmp.join("open");
        run(
            &open,
            vec![
                FilterRule::include("*/"),
                FilterRule::include("*.jpg"),
                FilterRule::exclude("build/"),
                FilterRule::exclude("*"),
            ],
        );
        assert!(
            open.join("build/gen.jpg").exists(),
            "the include now wins, so the same tree yields a different result"
        );

        // What `inert_includes` claims, against the engine: an Include with no
        // Exclude below it copies everything, exactly as no rules at all would.
        let lone = vec![FilterRule::include("*.jpg")];
        assert_eq!(inert_includes(&lone, &[]), [0]);
        let inert = tmp.join("inert");
        run(&inert, lone.clone());
        assert!(
            inert.join("notes.txt").exists() && inert.join("build/gen.jpg").exists(),
            "an Include alone narrows nothing"
        );

        // And the offered fix does what the warning promises: only JPEGs.
        let mut fixed_rules = lone;
        fixed_rules.extend(only_included_fix(&fixed_rules).unwrap());
        assert!(inert_includes(&fixed_rules, &[]).is_empty());
        let fixed = tmp.join("fixed");
        run(&fixed, fixed_rules);
        assert!(fixed.join("keep.jpg").exists() && fixed.join("photos/a.jpg").exists());
        assert!(!fixed.join("notes.txt").exists() && !fixed.join("photos/b.txt").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_include_counts_only_with_an_exclude_below_it() {
        let inc = FilterRule::include;
        let exc = FilterRule::exclude;
        assert!(inert_includes(&[], &[]).is_empty());
        assert!(inert_includes(&[exc("*.tmp")], &[]).is_empty());
        assert_eq!(inert_includes(&[inc("*.jpg"), inc("*.png")], &[]), [0, 1]);
        // An Exclude above does not help: rsync reads downward.
        assert_eq!(inert_includes(&[exc("build/"), inc("*.jpg")], &[]), [1]);
        // One below covers every Include above it, but not one after it.
        assert_eq!(
            inert_includes(&[inc("*.jpg"), exc("*"), inc("*.png")], &[]),
            [2]
        );
        assert!(inert_includes(&[inc("*/"), inc("*.jpg"), exc("*")], &[]).is_empty());
    }

    #[test]
    fn extra_arguments_that_add_rules_silence_the_inert_include_check() {
        let lone = [FilterRule::include("*.jpg")];
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for silencing in [
            &["--exclude=*"][..],
            &["--exclude", "*"],
            &["--exclude-from=list"],
            &["--filter=- *"],
            &["-f", "- *"],
            &["-F"],
            &["-avC"],
            &["--cvs-exclude"],
        ] {
            assert!(
                inert_includes(&lone, &args(silencing)).is_empty(),
                "{silencing:?}"
            );
        }
        for harmless in [&["--checksum"][..], &["-z", "--partial"], &["--stats"]] {
            assert_eq!(inert_includes(&lone, &args(harmless)), [0], "{harmless:?}");
        }
    }

    #[test]
    fn the_fix_appends_what_is_missing_and_stands_aside_for_a_buried_catch_all() {
        let inc = FilterRule::include;
        let exc = FilterRule::exclude;
        assert_eq!(
            only_included_fix(&[inc("*.jpg")]),
            Some(vec![inc("*/"), exc("*")])
        );
        assert_eq!(
            only_included_fix(&[inc("*/"), inc("*.jpg")]),
            Some(vec![exc("*")])
        );
        // `Exclude *` above the Include: appending another changes nothing.
        assert_eq!(only_included_fix(&[exc("*"), inc("*.jpg")]), None);
    }

    /// Cancellation maps to `Severity::Cancelled`, not an error wall.
    #[test]
    fn cancel_maps_to_cancelled() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        let tmp = std::env::temp_dir().join(format!("foresight-cancel-{}", std::process::id()));
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("big.bin"), vec![0u8; 4 * 1024 * 1024]).unwrap();

        // Throttle (100 KB/s) so the single-file transfer streams progress for
        // seconds; we cancel on the first Progress event — deterministically
        // mid-transfer, without depending on wall-clock timers.
        let src_arg = {
            let mut s = src.as_os_str().to_os_string();
            s.push("/");
            s
        };
        let argv: Vec<OsString> = vec![
            OsString::from("-a"),
            OsString::from("--bwlimit=100"),
            OsString::from("--info=progress2"),
            src_arg,
            dst.as_os_str().to_os_string(),
        ];

        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
        // Shared so the event handler can cancel the runner it belongs to.
        let runner_slot: Rc<RefCell<Option<Runner>>> = Rc::new(RefCell::new(None));

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let ml = main_loop.clone();
            let comp = completion.clone();

            let slot_for_event = runner_slot.clone();
            let on_event = move |ev: Event| {
                if let Event::Progress(_) = ev {
                    if let Some(runner) = slot_for_event.borrow().as_ref() {
                        runner.cancel();
                    }
                }
            };
            let on_done = move |c: Completion| {
                *comp.borrow_mut() = Some(c);
                ml.quit();
            };
            let runner = spawn_rsync(argv, on_event, on_done).expect("spawn rsync");
            *runner_slot.borrow_mut() = Some(runner);
            main_loop.run();
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let completion = completion.borrow().clone().expect("on_done fired");
        assert_eq!(completion.severity, Severity::Cancelled, "{completion:?}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // -- stopping: the process is gone, not merely told to go ----------------

    /// A transfer throttled to 100 KB/s over a 4 MiB file: about forty seconds
    /// if nothing stops it, so whatever these tests do, they do it to a
    /// process that is in the middle of writing.
    fn slow_transfer(tag: &str) -> (PathBuf, Vec<OsString>) {
        let tmp = std::env::temp_dir().join(format!("foresight-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("big.bin"), vec![0u8; 4 * 1024 * 1024]).unwrap();
        let argv = vec![
            OsString::from("-a"),
            OsString::from("--bwlimit=100"),
            OsString::from("--info=progress2"),
            with_trailing_slash(&src),
            dst.into_os_string(),
        ];
        (tmp, argv)
    }

    /// Stands in for an rsync that will not take SIGTERM for an answer. `exec`
    /// keeps it one process, and an ignored signal stays ignored across it.
    /// Passed to `sh -c`, so there is no script file to write or leave behind.
    const DEAF: &str = "trap '' TERM; echo ready; exec sleep 600";
    /// The same, with a second process that inherits the output pipe and
    /// survives the kill: the stream never ends, as with a helper that lingers.
    const DEAF_WITH_STRAGGLER: &str = "trap '' TERM; sleep 600 & echo ready; exec sleep 600";

    struct Stopped {
        completion: Option<Completion>,
        /// The process and its descendants, as they were just before the stop.
        tree: Vec<u32>,
        /// From the stop to `on_done`.
        took: Duration,
    }

    /// Start `program`, wait for its first sign of life, apply `stop` to the
    /// runner from inside the event handler — mid-run by construction, with no
    /// timer deciding when — and run the loop until `on_done`.
    fn stop_mid_run(
        program: &str,
        argv: Vec<OsString>,
        stop: impl Fn(Runner) -> Option<Runner> + 'static,
    ) -> Stopped {
        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
        let tree: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
        let times: Rc<Cell<Option<(Instant, Instant)>>> = Rc::new(Cell::new(None));
        let stopped_at: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
        let slot: Rc<RefCell<Option<Runner>>> = Rc::new(RefCell::new(None));

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);

            let on_event = glib::clone!(
                #[strong]
                slot,
                #[strong]
                tree,
                #[strong]
                stopped_at,
                move |_ev: Event| {
                    if stopped_at.get().is_some() {
                        return;
                    }
                    let runner = slot.borrow_mut().take().expect("runner is in its slot");
                    *tree.borrow_mut() = procs::tree(runner.pid().expect("a pid"));
                    stopped_at.set(Some(Instant::now()));
                    *slot.borrow_mut() = stop(runner);
                }
            );
            let on_done = glib::clone!(
                #[strong]
                completion,
                #[strong]
                times,
                #[strong]
                stopped_at,
                #[strong]
                main_loop,
                move |c: Completion| {
                    *completion.borrow_mut() = Some(c);
                    if let Some(at) = stopped_at.get() {
                        times.set(Some((at, Instant::now())));
                    }
                    main_loop.quit();
                }
            );
            let runner =
                spawn_program(OsStr::new(program), argv, on_event, on_done).expect("spawn");
            let pid = runner.pid();
            *slot.borrow_mut() = Some(runner);

            // Safety valve, on this context: nothing here may wedge the suite.
            glib::spawn_future_local(glib::clone!(
                #[strong]
                main_loop,
                async move {
                    glib::timeout_future(Duration::from_secs(30)).await;
                    main_loop.quit();
                }
            ));
            main_loop.run();
            settle(&ctx);

            // Whatever went wrong above, do not leave the process behind.
            if tree.borrow().is_empty() {
                tree.borrow_mut().extend(pid);
            }
        })
        .expect("run with thread-default context");

        let tree = tree.borrow().clone();
        let result = Stopped {
            completion: completion.borrow().clone(),
            took: times.get().map(|(a, b)| b - a).unwrap_or(Duration::MAX),
            tree,
        };
        drop(slot);
        result
    }

    /// Kill by pid — what is left is left by a failing test, or on purpose.
    fn kill(pids: &[u32]) {
        for pid in pids.iter().filter(|p| procs::alive(**p)) {
            let _ = std::process::Command::new("kill")
                .arg("-KILL")
                .arg(pid.to_string())
                .status();
        }
    }

    const A_MOMENT: Duration = Duration::from_secs(3);

    /// The close path: after `stop`, rsync — all of it, not just the process
    /// that was signalled — is gone, and it went by SIGTERM, long before the
    /// kill would have been due.
    #[test]
    fn stop_leaves_no_rsync_process_behind() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }
        let (tmp, argv) = slow_transfer("stop");
        let run = stop_mid_run("rsync", argv, |runner| {
            runner.stop();
            Some(runner)
        });
        let left = procs::survivors(&run.tree, A_MOMENT);
        kill(&left);
        let _ = std::fs::remove_dir_all(&tmp);

        let completion = run.completion.expect("on_done fired");
        assert_eq!(completion.severity, Severity::Cancelled, "{completion:?}");
        assert!(
            run.tree.len() > 1,
            "a local transfer is several processes, found {:?}",
            run.tree
        );
        assert!(left.is_empty(), "still running: {left:?}");
        assert!(
            run.took < STOP_GRACE,
            "rsync should leave on SIGTERM, took {:?}",
            run.took
        );
    }

    /// The bounded wait: a process that ignores SIGTERM is killed once the
    /// grace is up — not before, and not never.
    #[test]
    fn a_process_that_ignores_sigterm_is_killed_after_the_grace() {
        let grace = Duration::from_millis(400);
        let run = stop_mid_run("sh", vec!["-c".into(), DEAF.into()], move |runner| {
            runner.stop_within(grace, Duration::from_secs(10));
            Some(runner)
        });
        let left = procs::survivors(&run.tree, A_MOMENT);
        kill(&left);

        let completion = run.completion.expect("on_done fired");
        assert_eq!(completion.severity, Severity::Cancelled, "{completion:?}");
        assert!(left.is_empty(), "still running: {left:?}");
        assert!(
            run.took >= grace,
            "killed after {:?}, before the grace was up — SIGTERM was not ignored?",
            run.took
        );
        assert!(
            run.took < Duration::from_secs(5),
            "took {:?}: ended by something other than the kill",
            run.took
        );
    }

    /// Plain `cancel` — the Cancel button — is SIGTERM and nothing more, as it
    /// always was. The stand-in ignores it and is still there well after the
    /// (shortened) waits a `stop` would have applied.
    #[test]
    fn cancel_alone_does_not_escalate() {
        let done = Rc::new(Cell::new(false));
        let ready = Rc::new(Cell::new(false));
        let ctx = glib::MainContext::new();
        let (alive_after_cancel, tree) = ctx
            .with_thread_default(|| {
                let runner = spawn_program(
                    OsStr::new("sh"),
                    vec!["-c".into(), DEAF.into()],
                    glib::clone!(
                        #[strong]
                        ready,
                        move |_| ready.set(true)
                    ),
                    glib::clone!(
                        #[strong]
                        done,
                        move |_| done.set(true)
                    ),
                )
                .expect("spawn");
                let pid = runner.pid().expect("a pid");
                let turn_for = |d: Duration, until: &dyn Fn() -> bool| {
                    let end = Instant::now() + d;
                    while !until() && Instant::now() < end {
                        if !ctx.iteration(false) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                };
                turn_for(Duration::from_secs(10), &|| ready.get());
                let tree = procs::tree(pid);
                runner.cancel();
                turn_for(Duration::from_millis(600), &|| done.get());
                let alive = procs::alive(pid) && !done.get();

                // And now really stop it, which is also the cleanup.
                runner.stop_and_wait_within(Duration::from_millis(100), Duration::from_secs(5));
                settle(&ctx);
                (alive, tree)
            })
            .expect("run with thread-default context");
        let left = procs::survivors(&tree, A_MOMENT);
        kill(&left);

        assert!(ready.get(), "the stand-in never started");
        assert!(alive_after_cancel, "cancel did more than send SIGTERM");
        assert!(done.get(), "stop_and_wait returned before on_done");
        assert!(left.is_empty(), "still running: {left:?}");
    }

    /// The last bound: killed, but the output never ends because something
    /// else holds it open. The run is reported over anyway, so a window
    /// waiting on it to close is not left waiting for good.
    #[test]
    fn a_run_whose_output_never_ends_is_given_up_on() {
        let run = stop_mid_run(
            "sh",
            vec!["-c".into(), DEAF_WITH_STRAGGLER.into()],
            |runner| {
                runner.stop_within(Duration::from_millis(200), Duration::from_millis(300));
                Some(runner)
            },
        );
        let main_pid = run.tree[0];
        let main_left = procs::survivors(&[main_pid], A_MOMENT);
        // The straggler is the point of the test, and is ours to clear away.
        let stragglers: Vec<u32> = run
            .tree
            .iter()
            .copied()
            .filter(|p| *p != main_pid)
            .collect();
        let straggler_was_alive = stragglers.iter().any(|p| procs::alive(*p));
        kill(&run.tree);
        let left = procs::survivors(&run.tree, A_MOMENT);

        let completion = run.completion.expect("on_done fired");
        assert_eq!(completion.severity, Severity::Cancelled, "{completion:?}");
        assert!(main_left.is_empty(), "the killed process is still running");
        assert!(
            straggler_was_alive,
            "nothing was holding the output open, so this tested nothing: {:?}",
            run.tree
        );
        assert!(
            run.took >= Duration::from_millis(500) && run.took < Duration::from_secs(5),
            "took {:?}",
            run.took
        );
        assert!(left.is_empty(), "test cleanup left {left:?}");
    }

    /// Defence in depth: a `Runner` dropped while its process is live takes
    /// the process with it, and the run still reports — as cancelled.
    #[test]
    fn dropping_a_live_runner_stops_its_process() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }
        let (tmp, argv) = slow_transfer("drop");
        let run = stop_mid_run("rsync", argv, |runner| {
            drop(runner);
            None
        });
        let left = procs::survivors(&run.tree, A_MOMENT);
        kill(&left);
        let _ = std::fs::remove_dir_all(&tmp);

        let completion = run.completion.expect("on_done fired");
        assert_eq!(completion.severity, Severity::Cancelled, "{completion:?}");
        assert!(left.is_empty(), "still running: {left:?}");
        assert!(run.took < STOP_GRACE, "took {:?}", run.took);
    }

    /// …and a deaf process dropped the same way is killed by the watchdog,
    /// which has to outlive the `Runner` that woke it.
    #[test]
    fn dropping_a_live_runner_still_escalates() {
        let run = stop_mid_run("sh", vec!["-c".into(), DEAF.into()], |runner| {
            // `Drop` applies the waits the runner holds; shortened here so
            // the test does not take five seconds.
            runner
                .graces
                .set((Duration::from_millis(300), Duration::from_secs(10)));
            drop(runner);
            None
        });
        let left = procs::survivors(&run.tree, A_MOMENT);
        kill(&left);

        let completion = run.completion.expect("on_done fired");
        assert_eq!(completion.severity, Severity::Cancelled, "{completion:?}");
        assert!(left.is_empty(), "still running: {left:?}");
    }

    /// The risk a killing `Drop` carries: a run that ended by itself must be
    /// classified by its exit code, and dropping its `Runner` — in `on_done`,
    /// as the window does, or later — must not turn it into a cancelled one or
    /// signal anything.
    #[test]
    fn dropping_a_finished_runner_changes_nothing() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }
        let tmp = std::env::temp_dir().join(format!("foresight-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::create_dir_all(tmp.join("dst")).unwrap();
        std::fs::write(tmp.join("src/a.txt"), b"hello world").unwrap();
        let job = Job {
            sources: vec![dir_source(tmp.join("src").to_str().unwrap())],
            dest: tmp.join("dst"),
            ..Default::default()
        };

        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
        let slot: Rc<RefCell<Option<Runner>>> = Rc::new(RefCell::new(None));
        let live_in_on_done = Rc::new(Cell::new(true));
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let on_done = glib::clone!(
                #[strong]
                completion,
                #[strong]
                slot,
                #[strong]
                live_in_on_done,
                #[strong]
                main_loop,
                move |c: Completion| {
                    // What the window's completion handler does.
                    let runner = slot.borrow_mut().take().expect("runner is in its slot");
                    live_in_on_done.set(runner.is_live());
                    drop(runner);
                    *completion.borrow_mut() = Some(c);
                    main_loop.quit();
                }
            );
            let runner =
                spawn_rsync(job.build_argv(Mode::Sync), |_| {}, on_done).expect("spawn rsync");
            *slot.borrow_mut() = Some(runner);
            main_loop.run();
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let copied = std::fs::read(tmp.join("dst/src/a.txt"));
        let _ = std::fs::remove_dir_all(&tmp);

        let completion = completion.borrow().clone().expect("on_done fired");
        assert!(!live_in_on_done.get(), "still armed when on_done ran");
        assert_eq!(completion.severity, Severity::Success, "{completion:?}");
        assert_eq!(completion.code, Some(0));
        assert_eq!(copied.unwrap(), b"hello world");
    }

    /// The shutdown path has no loop to come back to, so it must not return
    /// until the process has gone.
    #[test]
    fn stop_and_wait_returns_only_once_the_process_is_gone() {
        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }
        let (tmp, argv) = slow_transfer("wait");
        let started = Rc::new(Cell::new(false));
        let done = Rc::new(Cell::new(false));
        let ctx = glib::MainContext::new();
        let (tree, done_on_return, alive_on_return) = ctx
            .with_thread_default(|| {
                let runner = spawn_rsync(
                    argv,
                    glib::clone!(
                        #[strong]
                        started,
                        move |ev| {
                            if let Event::Progress(_) = ev {
                                started.set(true);
                            }
                        }
                    ),
                    glib::clone!(
                        #[strong]
                        done,
                        move |_| done.set(true)
                    ),
                )
                .expect("spawn rsync");
                let pid = runner.pid().expect("a pid");
                let end = Instant::now() + Duration::from_secs(20);
                while !started.get() && Instant::now() < end {
                    ctx.iteration(true);
                }
                let tree = procs::tree(pid);
                runner.stop_and_wait();
                settle(&ctx);
                (tree, done.get(), procs::alive(pid))
            })
            .expect("run with thread-default context");
        let left = procs::survivors(&tree, A_MOMENT);
        kill(&left);
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(started.get(), "the transfer never reported progress");
        assert!(done_on_return, "returned before on_done");
        assert!(!alive_on_return, "returned with the process running");
        assert!(left.is_empty(), "still running: {left:?}");
    }

    #[test]
    fn a_run_is_known_by_what_its_argv_does() {
        let job = Job::new("/s", "/d");
        assert_eq!(
            RunKind::of(Mode::Preview, &job.build_argv(Mode::Preview)),
            RunKind::DryRun
        );
        assert_eq!(
            RunKind::of(Mode::Sync, &job.build_argv(Mode::Sync)),
            RunKind::Transfer {
                moves: false,
                deletes: false
            }
        );
        let job = Job {
            remove_source_files: true,
            delete: true,
            ..Job::new("/s", "/d")
        };
        assert_eq!(
            RunKind::of(Mode::Sync, &job.build_argv(Mode::Sync)),
            RunKind::Transfer {
                moves: true,
                deletes: true
            }
        );
        // Typed by hand into the extra arguments, it is no less a deletion.
        let job = Job {
            extra_args: vec!["--delete-after".into()],
            ..Job::new("/s", "/d")
        };
        assert_eq!(
            RunKind::of(Mode::Sync, &job.build_argv(Mode::Sync)),
            RunKind::Transfer {
                moves: false,
                deletes: true
            }
        );
        // A dry run of a move is still a dry run.
        let job = Job {
            remove_source_files: true,
            ..Job::new("/s", "/d")
        };
        assert_eq!(
            RunKind::of(Mode::Preview, &job.build_argv(Mode::Preview)),
            RunKind::DryRun
        );
    }

    /// What rsync really does when a dry run cannot read part of the source,
    /// measured rather than assumed (3.5.0): exit 23, an `rsync:` line naming
    /// the directory, and — the part that matters to the confirmation built
    /// on a dry run — a deletions list that **stops where the error was met**.
    /// rsync deletes directory by directory: what it had dealt with before the
    /// error is listed (and, in a real run, deleted); everything after it is
    /// not, and rsync says so once, on a line that does not start with
    /// `rsync:`. In this test's tree the stale file sits in a folder reached
    /// after the error, so the list comes out empty and reads exactly like
    /// "nothing to delete". `tests/fixtures/dry_run_io_error.txt` shows the
    /// other case, one deletion listed above the error and one missing below
    /// it. Either way the list is not the whole of what a complete run would
    /// delete, and nothing in it says so.
    #[test]
    fn a_dry_run_that_cannot_read_a_folder_is_partial_and_its_deletions_stop_short() {
        use std::os::unix::fs::PermissionsExt;

        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        /// Hands the folder back and removes the tree, however the test ends.
        struct Cleanup {
            locked: PathBuf,
            tmp: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ =
                    std::fs::set_permissions(&self.locked, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::remove_dir_all(&self.tmp);
            }
        }

        let tmp = std::env::temp_dir().join(format!("foresight-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        let cleanup = Cleanup {
            locked: src.join("locked"),
            tmp: tmp.clone(),
        };
        std::fs::create_dir_all(src.join("ok")).unwrap();
        std::fs::create_dir_all(src.join("locked")).unwrap();
        std::fs::create_dir_all(dst.join("src/ok")).unwrap();
        std::fs::write(src.join("ok/a.txt"), b"a").unwrap();
        std::fs::write(src.join("ok/skip.tmp"), b"t").unwrap();
        std::fs::write(src.join("locked/b.txt"), b"b").unwrap();
        // In a folder rsync reads without trouble, and absent from the source:
        // a complete dry run lists it for deletion.
        std::fs::write(dst.join("src/ok/stale.txt"), b"old").unwrap();

        let job = Job {
            sources: vec![Source {
                path: src.clone(),
                is_dir: true,
            }],
            dest: dst.clone(),
            delete: true,
            filters: vec![FilterRule::exclude("*.tmp")],
            ..Default::default()
        };

        struct Seen {
            completion: Completion,
            deleted: Vec<String>,
            errors: Vec<String>,
            messages: Vec<String>,
            filter_hits: usize,
        }
        let dry_run = |job: &Job| -> Seen {
            let seen = Rc::new(RefCell::new(Seen {
                completion: Completion {
                    severity: Severity::Error,
                    message: "on_done never fired".into(),
                    code: None,
                },
                deleted: Vec::new(),
                errors: Vec::new(),
                messages: Vec::new(),
                filter_hits: 0,
            }));
            let ctx = glib::MainContext::new();
            ctx.with_thread_default(|| {
                let main_loop = glib::MainLoop::new(Some(&ctx), false);
                let ml = main_loop.clone();
                let on_event = {
                    let seen = seen.clone();
                    move |ev: Event| {
                        let mut seen = seen.borrow_mut();
                        match ev {
                            Event::Change(c) if c.deleted => seen.deleted.push(c.path),
                            Event::Message(m) if m.is_error => seen.errors.push(m.text),
                            Event::Message(m) => seen.messages.push(m.text),
                            Event::Filter(_) => seen.filter_hits += 1,
                            Event::Change(_) | Event::Progress(_) => {}
                        }
                    }
                };
                let on_done = {
                    let seen = seen.clone();
                    move |c: Completion| {
                        seen.borrow_mut().completion = c;
                        ml.quit();
                    }
                };
                // Held to the end of the run: a `Runner` that is dropped while
                // its process is live stops the process.
                let _runner = spawn_rsync(job.build_argv(Mode::Preview), on_event, on_done)
                    .expect("spawn rsync");
                guard_against_a_hang(&ctx, &main_loop);
                main_loop.run();
                drop(_runner);
                settle(&ctx);
            })
            .expect("run with thread-default context");
            Rc::try_unwrap(seen)
                .ok()
                .expect("the run is over")
                .into_inner()
        };

        // The control: everything readable, and the stale file is listed.
        let complete = dry_run(&job);
        assert_eq!(complete.completion.code, Some(0), "{:?}", complete.errors);
        assert_eq!(complete.deleted, ["src/ok/stale.txt"]);
        assert_eq!(complete.filter_hits, 1);

        std::fs::set_permissions(&cleanup.locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&cleanup.locked).is_ok() {
            eprintln!("skipped: directory permissions are not enforced for this user");
            return;
        }

        let partial = dry_run(&job);
        assert_eq!(partial.completion.code, Some(23), "{:?}", partial.errors);
        assert_eq!(partial.completion.severity, Severity::Partial);
        assert_eq!(partial.errors.len(), 3, "{:?}", partial.errors);
        assert!(
            partial.errors[0].starts_with("rsync: [sender] opendir ")
                && partial.errors[0].ends_with("/src/locked\" failed: Permission denied (13)"),
            "{:?}",
            partial.errors
        );
        // Not prefixed with `rsync:`, and collected as an error all the same:
        // it is the line that says the deletions were skipped.
        assert_eq!(
            partial.errors[1],
            "IO error encountered -- skipping file deletion"
        );
        assert!(
            partial.errors[2].starts_with(
                "rsync error: some files/attrs were not transferred (see previous errors) (code 23)"
            ),
            "{:?}",
            partial.errors
        );
        // Same destination, same stale file, in a folder that was read.
        assert!(partial.deleted.is_empty(), "{:?}", partial.deleted);
        assert!(
            !partial.messages.iter().any(|m| m.contains("IO error")),
            "{:?}",
            partial.messages
        );
        // The rules were still applied to what could be read — which is what
        // makes the counts look like findings when they are not.
        assert_eq!(partial.filter_hits, 1);
    }

    /// A real transfer that cannot read one file ends with exit 23, and rsync
    /// writes its summary straight after the last progress update, with no
    /// line ending between them (the newline it owes goes to stdout, which is
    /// buffered; the summary to stderr, which is not). The summary is the
    /// line the warning is built around, so it has to arrive as the error it
    /// is — and the update it was glued to as an update.
    #[test]
    fn a_transfer_that_cannot_read_a_file_reports_the_summary_and_the_cause() {
        use std::os::unix::fs::PermissionsExt;

        if !rsync_available() {
            eprintln!("skipping: rsync not on PATH");
            return;
        }

        /// Hands the file back and removes the tree, however the test ends.
        struct Cleanup {
            locked: PathBuf,
            tmp: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ =
                    std::fs::set_permissions(&self.locked, std::fs::Permissions::from_mode(0o644));
                let _ = std::fs::remove_dir_all(&self.tmp);
            }
        }

        let tmp = std::env::temp_dir().join(format!("foresight-glued-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        let cleanup = Cleanup {
            locked: src.join("locked.bin"),
            tmp: tmp.clone(),
        };
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.bin"), vec![b'a'; 20_000]).unwrap();
        std::fs::write(&cleanup.locked, vec![b'l'; 20_000]).unwrap();
        std::fs::write(src.join("sub/z (100%).bin"), vec![b'z'; 30_000]).unwrap();
        std::fs::set_permissions(&cleanup.locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&cleanup.locked).is_ok() {
            eprintln!("skipped: file permissions are not enforced for this user");
            return;
        }

        let job = Job {
            sources: vec![Source {
                path: src.clone(),
                is_dir: true,
            }],
            dest: dst.clone(),
            ..Default::default()
        };

        /// What arrived, in order, reduced to what the test asks about.
        #[derive(Debug, PartialEq)]
        enum Seen {
            Progress { remaining: Option<u64> },
            Change(String),
            Error(String),
            Chatter(String),
        }
        let seen: Rc<RefCell<Vec<Seen>>> = Rc::new(RefCell::new(Vec::new()));
        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));

        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let on_event = {
                let seen = seen.clone();
                move |ev: Event| {
                    seen.borrow_mut().push(match ev {
                        Event::Progress(p) => Seen::Progress {
                            remaining: p.check_remaining,
                        },
                        Event::Change(c) => Seen::Change(c.path),
                        Event::Message(m) if m.is_error => Seen::Error(m.text),
                        Event::Message(m) => Seen::Chatter(m.text),
                        Event::Filter(f) => Seen::Chatter(f.path),
                    })
                }
            };
            let on_done = {
                let completion = completion.clone();
                let ml = main_loop.clone();
                move |c: Completion| {
                    *completion.borrow_mut() = Some(c);
                    ml.quit();
                }
            };
            // Held to the end of the run: a `Runner` that is dropped while its
            // process is live stops the process.
            let _runner =
                spawn_rsync(job.build_argv(Mode::Sync), on_event, on_done).expect("spawn rsync");
            guard_against_a_hang(&ctx, &main_loop);
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("run with thread-default context");

        let completion = completion.borrow().clone().expect("on_done fired");
        let seen = seen.borrow();
        assert_eq!(completion.code, Some(23), "{seen:?}");
        assert_eq!(completion.severity, Severity::Partial);

        let errors: Vec<&str> = seen
            .iter()
            .filter_map(|s| match s {
                Seen::Error(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 2, "{seen:?}");
        // Why.
        assert!(
            errors[0].starts_with("rsync: [sender] send_files failed to open ")
                && errors[0].ends_with("/src/locked.bin\": Permission denied (13)"),
            "{seen:?}"
        );
        // And what it came to. At the start of its own text: nothing of the
        // progress update is left in front of it.
        assert!(
            errors[1].starts_with(
                "rsync error: some files/attrs were not transferred (see previous errors) (code 23)"
            ),
            "{seen:?}"
        );
        // Nothing fell through as chatter — which is where the glued line
        // used to end up, whole.
        assert!(
            !seen.iter().any(|s| matches!(s, Seen::Chatter(_))),
            "{seen:?}"
        );
        // The summary is the last thing said, and what came just before it is
        // the final progress update, not lost to the line it was glued to.
        let n = seen.len();
        assert!(matches!(seen[n - 1], Seen::Error(_)), "{seen:?}");
        assert_eq!(
            seen[n - 2],
            Seen::Progress { remaining: Some(0) },
            "{seen:?}"
        );

        // What could be read was copied; what could not was not.
        assert_eq!(std::fs::read(dst.join("src/a.bin")).unwrap().len(), 20_000);
        assert!(dst.join("src/sub/z (100%).bin").exists());
        assert!(!dst.join("src/locked.bin").exists());
        drop(cleanup);
        assert!(!tmp.exists(), "the test left {} behind", tmp.display());
    }

    // -- filter debugging & dead anchors ------------------------------------

    #[test]
    fn the_dry_run_asks_which_rules_matched_only_when_there_are_rules() {
        let mut job = Job::new("/s", "/d");
        let has_debug = |j: &Job, m| j.build_argv(m).iter().any(|a| a == "--debug=FILTER");
        assert!(
            !has_debug(&job, Mode::Preview),
            "no rules, nothing to report"
        );

        job.filters = vec![FilterRule::exclude("private")];
        assert!(has_debug(&job, Mode::Preview));
        // Never on the real run: its lines would land in the transfer log.
        assert!(!has_debug(&job, Mode::Sync));

        // A push hides paths locally, so it can report. A pull cannot: the
        // sender is remote, stays silent, and would make every rule look dead.
        job.remote = Some(Remote::Dest("nas:/srv".into()));
        assert!(has_debug(&job, Mode::Preview));
        job.remote = Some(Remote::Source("nas:/srv/photos".into()));
        assert!(!has_debug(&job, Mode::Preview));
    }

    fn top_of(names: &[&str]) -> TransferTop {
        TransferTop::Names(names.iter().map(|n| n.to_string()).collect())
    }

    #[test]
    fn a_full_disk_path_is_dead_and_the_fix_is_relative_to_the_transfer() {
        let top = top_of(&["Photos"]);
        let dead = |p: &str| FilterRule::exclude(p).dead_anchor(&top);

        // What actually happened: a pasted absolute path, silently ignored.
        assert_eq!(
            dead("/home/me/Pictures/Photos/private"),
            Some(DeadAnchor {
                suggestion: Some("/Photos/private".into())
            })
        );
        // The trailing slash ("directories only") survives the rewrite.
        assert_eq!(
            dead("/home/me/Photos/private/")
                .unwrap()
                .suggestion
                .as_deref(),
            Some("/Photos/private/")
        );
        // Dead, but nothing in it names a source: no guess is offered.
        assert_eq!(dead("/private"), Some(DeadAnchor { suggestion: None }));
    }

    #[test]
    fn rules_that_can_match_are_left_alone() {
        let top = top_of(&["Photos", "notes.txt"]);
        for live in [
            "private", // unanchored: matches at any depth
            "private/",
            "Photos/private",
            "/Photos/private", // anchored to a real top-level name
            "/notes.txt",
            "/*/private", // a wildcard could be anything
            "/",
        ] {
            assert_eq!(FilterRule::exclude(live).dead_anchor(&top), None, "{live}");
        }
        // With no sources chosen there is nothing to judge a rule against, and
        // a preset applied before picking folders must not light up.
        assert_eq!(FilterRule::exclude("/x").dead_anchor(&top_of(&[])), None);
    }

    #[test]
    fn copy_contents_moves_the_anchor_inside_the_folder() {
        let tmp = std::env::temp_dir().join(format!("foresight-anchor-{}", std::process::id()));
        let photos = tmp.join("Photos");
        std::fs::create_dir_all(photos.join("private")).unwrap();
        let sources = [Source {
            path: photos.clone(),
            is_dir: true,
        }];

        // Folder itself: its name is the top.
        let nested = TransferTop::new(&sources, None, false);
        assert_eq!(nested, top_of(&["Photos"]));
        // Contents: its children are, and the very same rule flips.
        let inside = TransferTop::new(&sources, None, true);
        let rule = FilterRule::exclude("/Photos/private");
        assert_eq!(rule.dead_anchor(&nested), None);
        assert_eq!(
            rule.dead_anchor(&inside).unwrap().suggestion.as_deref(),
            Some("/private")
        );
        assert_eq!(FilterRule::exclude("/private").dead_anchor(&inside), None);
        assert!(FilterRule::exclude("/private")
            .dead_anchor(&nested)
            .is_some());

        // Several sources are never "contents of", whatever the switch says.
        let two = [sources[0].clone(), sources[0].clone()];
        assert!(matches!(
            TransferTop::new(&two, None, true),
            TransferTop::Names(_)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_remote_source_anchors_by_its_typed_path() {
        // No trailing slash: the folder arrives under its name.
        assert_eq!(
            TransferTop::new(&[], Some("/srv/photos"), false),
            top_of(&["photos"])
        );
        // A typed trailing slash means contents, as it does to rsync — and a
        // remote folder cannot be listed, so only the recognisable mistake of
        // repeating its own name is called out.
        let inside = TransferTop::new(&[], Some("/srv/photos/"), false);
        assert_eq!(
            FilterRule::exclude("/srv/photos/raw")
                .dead_anchor(&inside)
                .unwrap()
                .suggestion
                .as_deref(),
            Some("/raw")
        );
        assert_eq!(FilterRule::exclude("/raw").dead_anchor(&inside), None);
    }

    /// The claim the whole feature rests on, checked against the real binary:
    /// a dead-anchored exclude holds nothing back, its suggested fix does, and
    /// the debug lines tell the two apart.
    #[test]
    fn rsync_agrees_about_dead_anchors() {
        let tmp = std::env::temp_dir().join(format!("foresight-deadrule-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let photos = tmp.join("src/Photos");
        std::fs::create_dir_all(photos.join("private")).unwrap();
        std::fs::create_dir_all(tmp.join("dst")).unwrap();
        std::fs::write(photos.join("private/b.jpg"), "b").unwrap();
        std::fs::write(photos.join("top.txt"), "t").unwrap();

        let mut job = Job::new(&photos, tmp.join("dst"));
        let typed = format!("{}/private", photos.display());
        job.filters = vec![FilterRule::exclude(typed)];
        let top = TransferTop::new(&job.sources, None, false);
        let fix = job.filters[0]
            .dead_anchor(&top)
            .unwrap()
            .suggestion
            .unwrap();
        assert_eq!(fix, "/Photos/private");

        let dry_run = |job: &Job| {
            let out = std::process::Command::new("rsync")
                .args(job.build_argv(Mode::Preview))
                .output()
                .expect("rsync runs");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        let before = dry_run(&job);
        assert!(before.contains("Photos/private/b.jpg"), "{before}");
        assert!(!before.contains("because of pattern"), "{before}");

        job.filters = vec![FilterRule::exclude(fix)];
        let after = dry_run(&job);
        assert!(!after.contains("private/b.jpg"), "{after}");
        assert!(
            after.contains("hiding directory Photos/private because of pattern /Photos/private"),
            "{after}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// What a run reports when it ends in a way Foresight did not ask for.
#[cfg(test)]
mod unasked_stop_tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn outcome(script: &str) -> Completion {
        outcome_with(script, &[])
    }

    /// `extra` becomes the script's `$1…`, which `sh` ignores but the argv
    /// the runner is started with carries.
    fn outcome_with(script: &str, extra: &[&str]) -> Completion {
        let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let main_loop = glib::MainLoop::new(Some(&ctx), false);
            let ml = main_loop.clone();
            let comp = completion.clone();
            let _runner = spawn_program(
                OsStr::new("sh"),
                [
                    OsString::from("-c"),
                    OsString::from(script),
                    OsString::from("sh"),
                ]
                .into_iter()
                .chain(extra.iter().map(OsString::from))
                .collect(),
                |_ev| {},
                move |c: Completion| {
                    *comp.borrow_mut() = Some(c);
                    ml.quit();
                },
            )
            .expect("spawn sh");
            main_loop.run();
            drop(_runner);
            settle(&ctx);
        })
        .expect("thread-default context");
        let c = completion.borrow().clone().expect("on_done fired");
        c
    }

    #[test]
    fn a_crash_is_an_error_naming_the_signal() {
        let c = outcome("echo working; kill -SEGV $$");
        assert_eq!(c.severity, Severity::Error, "{c:?}");
        assert!(c.message.contains("SIGSEGV"), "{}", c.message);
        assert!(c.message.contains("incomplete"), "{}", c.message);
    }

    #[test]
    fn an_outside_kill_is_an_error_naming_the_signal() {
        let c = outcome("echo working; kill -KILL $$");
        assert_eq!(c.severity, Severity::Error, "{c:?}");
        assert!(c.message.contains("SIGKILL"), "{}", c.message);
    }

    #[test]
    fn an_outside_term_is_an_error() {
        let c = outcome("kill -TERM $$");
        assert_eq!(c.severity, Severity::Error, "{c:?}");
        assert!(c.message.contains("SIGTERM"), "{}", c.message);
    }

    /// A dry run writes nothing, so it must not say the destination may be
    /// incomplete; a transfer still must.
    #[test]
    fn the_apps_own_preview_is_a_dry_run_and_its_sync_is_not() {
        let job = Job {
            sources: vec![Source {
                path: PathBuf::from("/data/src"),
                is_dir: true,
            }],
            dest: PathBuf::from("/data/dst"),
            delete: true,
            ..Default::default()
        };
        assert!(asks_for_dry_run(&job.build_argv(Mode::Preview)));
        assert!(!asks_for_dry_run(&job.build_argv(Mode::Sync)));
    }

    #[test]
    fn a_dash_n_after_a_double_dash_is_not_a_dry_run() {
        let c = outcome_with("kill -KILL $$", &["--", "-n"]);
        assert!(
            c.message.contains("destination may be incomplete"),
            "{}",
            c.message
        );
    }

    #[test]
    fn an_outside_kill_of_a_dry_run_does_not_blame_the_destination() {
        for extra in [["-n"], ["--dry-run"]] {
            for script in ["kill -KILL $$", "exit 20"] {
                let c = outcome_with(script, &extra);
                assert_eq!(c.severity, Severity::Error, "{c:?}");
                assert!(!c.message.contains("destination"), "{}", c.message);
                assert!(c.message.contains("Nothing was changed"), "{}", c.message);
            }
        }
        for script in ["kill -KILL $$", "exit 20"] {
            let c = outcome_with(script, &["-a"]);
            assert!(
                c.message.contains("destination may be incomplete"),
                "{}",
                c.message
            );
        }
    }

    /// rsync's own answer to SIGTERM, SIGINT or SIGHUP; when Foresight did not
    /// send it, somebody else did.
    #[test]
    fn exit_20_nobody_asked_for_is_an_error() {
        let c = outcome("exit 20");
        assert_eq!(c.severity, Severity::Error, "{c:?}");
        assert_eq!(c.code, Some(20));
        assert!(c.message.contains("stopped"), "{}", c.message);
    }

    /// Foresight's own stop is still a cancel, whether the child dies of the
    /// signal or answers it with exit 20 as rsync does.
    #[test]
    fn a_stop_foresight_asked_for_stays_a_cancel() {
        for script in [
            "sleep 30",
            "trap 'exit 20' TERM; while :; do sleep 0.1; done",
        ] {
            let completion: Rc<RefCell<Option<Completion>>> = Rc::new(RefCell::new(None));
            let ctx = glib::MainContext::new();
            ctx.with_thread_default(|| {
                let main_loop = glib::MainLoop::new(Some(&ctx), false);
                let ml = main_loop.clone();
                let comp = completion.clone();
                let runner = spawn_program(
                    OsStr::new("sh"),
                    vec![OsString::from("-c"), OsString::from(script)],
                    |_ev| {},
                    move |c: Completion| {
                        *comp.borrow_mut() = Some(c);
                        ml.quit();
                    },
                )
                .expect("spawn sh");
                // Give the shell time to install its trap before it is asked.
                glib::spawn_future_local(async move {
                    glib::timeout_future(Duration::from_millis(300)).await;
                    runner.stop();
                });
                main_loop.run();
                settle(&ctx);
            })
            .expect("thread-default context");
            let c = completion.borrow().clone().expect("on_done fired");
            assert_eq!(c.severity, Severity::Cancelled, "{script}: {c:?}");
        }
    }
}
