//! rsync-events — parse rsync 3.4.x / 3.5.x output into structured events.
//!
//! The pure, UI-free core of a GTK4/libadwaita rsync frontend. No GTK
//! dependencies here, ever: this crate must stay testable on any host.
//!
//! The app must invoke the *bundled* rsync with this exact reporting contract:
//!
//! ```text
//! rsync -a --info=progress2 --out-format='%i %n%L' SRC DST   # real run
//! rsync -a -n -i --delete SRC DST                            # dry-run preview
//! ```
//!
//! A preview that carries filter rules also gets `--debug=FILTER`, whose
//! `[sender] hiding …` lines become [`Event::Filter`] — the evidence of which
//! rules matched anything. They are extra lines, never a change to the two
//! formats above.
//!
//! rsync does not put `rsync:` in front of everything that went wrong. A
//! handful of lines arrive bare — `IO error encountered -- skipping file
//! deletion` is the one that matters most, because it is the only statement
//! that `--delete` stopped deleting — and they are collected as errors
//! ([`Message::is_error`]) alongside the prefixed ones, so they reach whatever
//! the app shows when a run did not finish cleanly. The list is short and
//! closed; see `UNPREFIXED_ERROR_RE` in the source for what is on it, what was
//! left off, and why. Captured in `tests/fixtures/dry_run_io_error.txt`.
//!
//! Whether `SRC` carries a trailing `/` is the app's choice and does not affect
//! this contract — it only shifts where the paths in [`ItemizedChange`] are
//! rooted (`SRC` yields `dir/file`, `SRC/` yields `file`). The event *format* is
//! identical either way.
//!
//! The app may prepend optional user flags (`-v`, `--bwlimit`, `--exclude`,
//! `--remove-source-files`, free-form extra args) *before* these reporting
//! flags. Those change which files move, how fast, or how chatty rsync is —
//! never the `%i %n%L` / `--info=progress2` output *format*. `-v` only adds
//! extra informational lines (file list, names, stats trailer); those don't
//! match the itemize or progress patterns, so they fall through to
//! [`Message`] events. The reporting flags are always emitted last so user
//! input can't override the contract. See `foresight::job::Job::build_argv`.
//!
//! The locale rsync runs in is part of the contract, as its version is: the
//! app must start it with **`LC_ALL=C.UTF-8`** set for the child (see
//! `foresight::job::spawn_rsync`, and "The locale is pinned" below for what
//! that decides). The patterns here are written for that locale and no other.
//!
//! Pinning the bundled rsync version pins these formats; this crate is tested
//! against transcripts captured from rsync 3.4.4, plus a filter-debug one and
//! a non-ASCII one and one that ends in an error from 3.5.0, the version now
//! bundled (see `tests/fixtures/`
//! at the workspace root). The 3.4.4 → 3.5.0 bump changed none of these formats: a fresh 3.5.0
//! capture differs only in timestamps, byte counts and temp paths. A Python reference implementation with identical
//! semantics lives in `reference/rsync_events.py`.
//!
//! Typical wiring (gtk-rs): read stdout chunks from `gio::Subprocess` on the
//! main context, push each chunk **as the bytes it arrived as** through
//! [`StreamParser::feed_bytes`], dispatch the returned events to your widgets,
//! and call [`StreamParser::finish`] at EOF.
//!
//! # Bytes in, text out
//!
//! The caller does not decode. A read boundary can fall anywhere, including
//! inside a multibyte character, and the two halves of `ñ` are each invalid on
//! their own: decoding per read turns them into two U+FFFD and the path shown
//! is no longer the path on disk. So the parser takes bytes, finds the line
//! terminators in the bytes — `\n` and `\r` are single bytes that cannot occur
//! inside a UTF-8 multibyte sequence — and decodes each *completed line* once,
//! whole. Where the reads fell cannot change what comes out.
//!
//! # The locale is pinned
//!
//! rsync reads two locale categories, and both change what it prints.
//! Measured on 3.5.0, on the host build and on the bundled one inside the
//! sandbox, with the two invocations above, and again on a 3.5.2 build:
//!
//! | rsync's locale | a name | a progress line (3.5.0) | (3.5.2) |
//! |---|---|---|---|
//! | `C.UTF-8`, `en_US.UTF-8` | `año ñ.txt` | `3,500,001  74%    1.09GB/s` | `3,500,001B 100%   2.07MB/s` |
//! | `de_DE.UTF-8`, `fr_FR.UTF-8` | `año ñ.txt` | `3.500.001  74%    1,09GB/s` | `3.500.001B 100%   2,07MB/s` |
//! | `C`, `POSIX`, or one that is not installed | `a\#303\#261o \#303\#261.txt` | `3,500,001  74%    1.09GB/s` | `3,500,001B 100%   2.07MB/s` |
//!
//! 3.5.2 labels the byte count with `B` and prints a rate to three
//! significant digits (`400MB/s`, `2.00KB/s`, `0B/s`). The patterns take the
//! `B` as optional, so either version's lines parse.
//!
//! - `LC_CTYPE` decides which bytes of a name are text and which are escaped.
//!   A locale that is named in the environment but not installed is the C
//!   locale, silently — which is what a sandbox has for every language whose
//!   runtime extension is absent.
//! - `LC_NUMERIC` decides the separators: where the decimal point is a comma,
//!   the thousands are separated by `.`. The progress pattern reads `,` in the
//!   byte count, so `3.500.001` is not a progress line to it.
//! - Nothing else moves. The itemize flags, `xfr#`, `to-chk`/`ir-chk`, the
//!   `--debug=FILTER` lines, rsync's own messages and the errno text inside
//!   them (`Permission denied (13)`) are the same in every locale tried,
//!   `LANGUAGE` and a translated libc notwithstanding: rsync has no message
//!   catalogue and does not set `LC_MESSAGES`.
//!
//! So the app runs rsync under `LC_ALL=C.UTF-8` whatever it was launched in: a
//! UTF-8 codeset, the C conventions for everything else, and a locale that is
//! built into the runtime rather than installed per language. Where `C.UTF-8`
//! cannot be loaded it is `en_US.UTF-8`, which prints the same; where neither
//! can, the numbers are pinned (`LC_NUMERIC=C`) and the codeset is left as the
//! user has it, so names are then escaped or not as that locale decides.
//!
//! For a remote job the rsync that prints is still the local one, in both
//! directions: a pull's names cross the wire as bytes and are itemized here,
//! under the pinned locale, whatever the locale of the far end (measured
//! against an sshd whose sessions ran under `C` and under `de_DE.UTF-8`). What
//! the far end does write itself is its error messages, and in those a name
//! arrives with every byte above 0x7f escaped — `opendir "…/cerrado
//! \#303\#261" failed: Permission denied (13)` — under either of those far
//! locales and whatever the locale here.
//!
//! # What is in the bytes
//!
//! What rsync puts in those bytes, measured on 3.5.0 (host build and the
//! bundled one, inside the sandbox) with the two invocations above, which do
//! not pass `-8`/`--8-bit-output`:
//!
//! - **In a UTF-8 locale** a name that is valid UTF-8 is written as its raw
//!   bytes (`año ñ.txt`, `日本語.txt`, `emoji 😀.txt`), in the path and in the
//!   `%L` symlink target alike. This is the case the per-line decode exists for.
//! - **Bytes that are not valid in the locale are escaped by rsync itself** as
//!   `\#ooo` (three octal digits): a Latin-1 `\xe9` arrives as the six ASCII
//!   characters `\#351`. In the C/POSIX locale that is *every* byte above 0x7f,
//!   so `ñ` arrives as `\#303\#261` and the stream is pure ASCII.
//! - Control characters in a name are escaped the same way, in every locale
//!   and with `-8` too: a newline is `\#012`, a carriage return `\#015`, BEL
//!   `\#007` — so a name cannot forge a line terminator. Tab is written raw.
//! - A literal backslash is written raw unless it is followed by `#` and three
//!   digits, in which case it becomes `\#134`.
//!
//! The escapes are passed through untouched: [`ItemizedChange::path`] is the
//! text rsync printed, which is the name on disk only when rsync had nothing to
//! escape. Un-escaping is not attempted here, and is not for the app to do
//! either. With the locale pinned to UTF-8 what is still escaped is what has
//! no text form — bytes that are not valid UTF-8, control characters — and
//! `\#351` is the honest rendering of such a name: it says which byte is
//! there, where any character put in its place would be a guess.
//!
//! It follows that with these invocations rsync does not itself emit invalid
//! UTF-8 for a file name. Invalid bytes can still reach the parser — `-8` in
//! the free-form extra arguments writes names raw, and a remote job's stream
//! carries whatever ssh and the far end's shell print — so a line that does
//! not decode is decoded lossily (each invalid sequence becomes U+FFFD) and
//! still yields its event. It is never dropped, and it does not disturb the
//! lines around it.
//!
//! # One line, two events
//!
//! A progress update is not always followed by a terminator. The app reads
//! rsync's stdout and stderr as one stream, and rsync keeps the two apart in a
//! way that stream cannot show. Measured on 3.5.0 and read in its source
//! (`progress.c`, `log.c`, `cleanup.c`):
//!
//! - A progress update is written to stdout as `\r` + the text, with no
//!   terminator, and flushed. rsync notes that a newline is owed
//!   (`output_needs_newline`) and pays it before the next thing it prints —
//!   **to whichever stream that next thing goes to**.
//! - Mid-run this works out in the merged stream. An itemized line goes to
//!   stdout and so does its newline; a per-file `rsync: … failed: …` goes to
//!   stderr and so does *its* newline, and stderr is not buffered. Both arrive
//!   as `…to-chk=2/8)\n` and then the line.
//! - At the end of the run it does not. `_exit_cleanup` pays the newline to
//!   stdout, which is a pipe and therefore fully buffered, and does not flush;
//!   the summary is then written to stderr at once. What arrives is
//!   `…to-chk=0/8)rsync error: some files/attrs were not transferred … (code 23) …\n`
//!   and the owed `\n` after it, when stdout is flushed at exit. Every run
//!   that ends with a non-zero code after showing progress does this: 15 runs
//!   of 15 here. A run that is stopped does it after a mid-file update, which
//!   ends in two spaces: `…  0:00:03  rsync error: received SIGINT, SIGTERM,
//!   or SIGHUP (code 20) …`.
//! - It is not particular to the merged stream. Read separately, stderr is
//!   whole and *stdout* has the glued line: the newline owed before a per-file
//!   error went to stderr, so the next itemized line follows the update
//!   directly (`…to-chk=2/8)cd+++++++++ locked/`).
//!
//! So a line that is nothing as a whole is looked at once more: if it
//! **begins with a complete progress update**, in the exact form rsync prints
//! — count, percentage, rate, `h:mm:ss`, then either the `(xfr#N, to-chk=R/T)`
//! trailer and the spaces rsync pads it with, or the two spaces that end a
//! mid-file update — that update is one event, and the text after it is
//! classified as the line of its own that it was meant to be. `rsync error: …`
//! is then at the start of its line and is collected as the error it is.
//!
//! Nothing else about classification changes. The error patterns stay anchored
//! to the start of a line; a line that merely contains `rsync error:` is what
//! it was before. A line that parses whole is never split — an itemized line
//! is recognised by its flags before any of this is tried, whatever its path
//! contains. Captured in `tests/fixtures/progress2_glued_error.raw`.
//!
//! What this cannot see: text that lands after a progress update and is cut
//! short of being a line of its own, or stderr text that arrives in the middle
//! of a line on stdout. Neither was observed — rsync writes whole lines to
//! stderr, and flushes stdout at the end of each of its own — but a remote
//! job's stream also carries what ssh prints, which is not rsync's to order.
//! And the spaces between an update and the text glued to it are all taken as
//! rsync's padding, there being no telling them from an indent: a glued line
//! that began with spaces of its own is classified without them.

#![forbid(unsafe_code)]

use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Event types
// ---------------------------------------------------------------------------

/// UI-level grouping for the dry-run preview list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Updated,
    /// Metadata-only change (perms/owner/times/…).
    Attrs,
    Deleted,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    Device,
    Special,
    Unknown,
}

impl FileKind {
    fn from_char(c: char) -> Self {
        match c {
            'f' => Self::File,
            'd' => Self::Directory,
            'L' => Self::Symlink,
            'D' => Self::Device,
            'S' => Self::Special,
            _ => Self::Unknown,
        }
    }
}

/// Attribute names for itemize positions 2..=10 in the `YXcstpoguax` string.
const ATTR_NAMES: [&str; 9] = [
    "checksum", "size", "mtime", "perms", "owner", "group", "atime", "acl", "xattr",
];

/// One `%i %n%L` line, e.g. `>f.s....... readme.txt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemizedChange {
    /// The 11-char `YXcstpoguax` field, or `*deleting` for deletions.
    pub raw_flags: String,
    pub path: String,
    /// From `%L`: the `name -> target` arrow on symlinks.
    pub link_target: Option<String>,
    pub deleted: bool,
}

impl ItemizedChange {
    pub fn file_kind(&self) -> FileKind {
        if self.deleted {
            // rsync doesn't say what kind of thing it deletes
            return FileKind::Unknown;
        }
        self.raw_flags
            .chars()
            .nth(1)
            .map(FileKind::from_char)
            .unwrap_or(FileKind::Unknown)
    }

    pub fn is_new(&self) -> bool {
        !self.deleted && self.raw_flags.len() >= 3 && self.raw_flags[2..].starts_with('+')
    }

    /// Which attributes differ (empty for creations and deletions).
    pub fn changed_attrs(&self) -> BTreeSet<&'static str> {
        let mut out = BTreeSet::new();
        if self.deleted || self.is_new() {
            return out;
        }
        for (i, ch) in self.raw_flags.chars().enumerate().skip(2).take(9) {
            if !matches!(ch, '.' | '+' | ' ') {
                out.insert(ATTR_NAMES[i - 2]);
            }
        }
        out
    }

    pub fn kind(&self) -> ChangeKind {
        if self.deleted {
            return ChangeKind::Deleted;
        }
        if self.is_new() {
            return ChangeKind::Created;
        }
        let attrs = self.changed_attrs();
        if attrs.is_empty() {
            return ChangeKind::Unchanged;
        }
        // content changed if checksum or size differ; otherwise metadata-only
        if attrs.contains("checksum") || attrs.contains("size") {
            ChangeKind::Updated
        } else {
            ChangeKind::Attrs
        }
    }
}

/// One `--info=progress2` update. NOTE: these arrive terminated by `\r`,
/// not `\n` — [`StreamParser`] handles that framing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub bytes_done: u64,
    pub percent: u8,
    /// e.g. `"247.96MB/s"` — display as-is.
    pub rate_human: String,
    /// e.g. `"0:00:12"`.
    pub elapsed: String,
    /// From `(xfr#N, …)`.
    pub xfr_index: Option<u32>,
    /// `"to-chk"` or `"ir-chk"` (still scanning).
    pub check_phase: Option<String>,
    pub check_remaining: Option<u64>,
    pub check_total: Option<u64>,
}

impl Progress {
    /// True while incremental recursion is still enumerating files —
    /// totals are still growing; show a "scanning…" state.
    pub fn scanning(&self) -> bool {
        self.check_phase.as_deref() == Some("ir-chk")
    }
}

/// The `--stats` summary block plus the sent/received trailer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub files_total: Option<u64>,
    pub files_created: Option<u64>,
    pub files_deleted: Option<u64>,
    pub files_transferred: Option<u64>,
    pub total_size: Option<u64>,
    pub transferred_size: Option<u64>,
    pub bytes_sent: Option<u64>,
    pub bytes_received: Option<u64>,
    pub speedup: Option<f64>,
}

/// Anything we don't structure: rsync warnings/errors, verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub text: String,
    pub is_error: bool,
}

/// What a filter rule did to one path, as `--debug=FILTER` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterAction {
    /// An exclude kept the sender from seeing the path — it will not transfer.
    Hiding,
    /// An include let the sender see it.
    Showing,
    /// An exclude shielded a destination path from `--delete`.
    Protecting,
    /// An include exposed a destination path to `--delete`.
    Risking,
}

impl FilterAction {
    /// Whether the rule behind this was an exclude (as opposed to an include).
    pub fn is_exclude(self) -> bool {
        matches!(self, Self::Hiding | Self::Protecting)
    }
}

/// One `--debug=FILTER` line: a rule matched a path.
///
/// rsync stops at the first rule that matches a path, so these lines are the
/// only evidence of which rules *did* anything — and a rule that never appears
/// matched nothing, which is the whole reason to collect them. `pattern` is
/// the rule exactly as it was given on the command line (rsync echoes it
/// verbatim, leading `/` and trailing `/` included), so it can be compared
/// with the argv that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterMatch {
    pub action: FilterAction,
    pub is_dir: bool,
    pub path: String,
    pub pattern: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Change(ItemizedChange),
    Progress(Progress),
    Message(Message),
    Filter(FilterMatch),
}

// ---------------------------------------------------------------------------
// Line parsers
// ---------------------------------------------------------------------------

static ITEMIZE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^(?P<flags>[<>ch.*][fdLDS+?][.+cstTpoguaxbn?+ ]{9}) (?P<path>.*?)(?: -> (?P<target>.*))?$",
    )
    .unwrap()
});

// `T` sits in the time column when rsync sets the modification time to the
// transfer time (an updated file under --no-times); it is a change like `t`.
//
// `*deleting` is padded to the 11-column flag field and followed by the one
// space every itemized line has: always three spaces, then the name exactly as
// rsync wrote it. Matching `\s+` instead ate a name's own leading spaces, so
// the deletion confirmation listed a file that does not exist.
//
// Any other spacing (an --out-format typed into the extra arguments shifts it)
// is still a deletion: the name may lose leading spaces, but a deletion that
// is not counted as one would let a mirror run with nothing to confirm.
static DELETING_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\*deleting(?:   (?P<path>.+)|\s+(?P<loose>.+))$").unwrap());

static PROGRESS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\s*(?P<bytes>[\d,]+)B?\s+(?P<pct>\d+)%\s+(?P<rate>[\d.,]+\S+/s)\s+(?P<elapsed>[\d:]+)(?:\s+\(xfr#(?P<xfr>\d+),\s+(?P<phase>to-chk|ir-chk)=(?P<rem>\d+)/(?P<tot>\d+)\))?\s*$",
    )
    .unwrap()
});

/// A complete progress update at the start of a line that goes on — see
/// "One line, two events" in the crate docs for how such a line comes about.
///
/// Stricter than [`PROGRESS_RE`] on purpose, because here the pattern has to
/// say where the update *ends*, and text of any kind follows it:
///
/// - the elapsed time is `h:mm:ss` exactly (rsync's `%4u:%02u:%02u`), not
///   "digits and colons", so it cannot run on into a remainder that starts
///   with a digit;
/// - what closes the update is one of the two things rsync closes it with:
///   the `(xfr#N, to-chk=R/T)` trailer, or the two spaces that end an update
///   printed mid-file. An update that ends in neither is not split.
///
/// The spaces after it are taken with it: rsync pads the trailer to the width
/// of the longest one it has printed, and they are spaces, never tabs.
/// Digits are ASCII and blanks are spaces, as rsync writes them — `\d` and
/// `\s` would admit more, and not the same more in Rust as in Python.
static GLUED_PROGRESS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^ *[0-9,]+B? +[0-9]+% +[0-9.,]+[^ ]+/s +[0-9]+:[0-9]{2}:[0-9]{2}(?: +\(xfr#[0-9]+, +(?:to-chk|ir-chk)=[0-9]+/[0-9]+\) *|  +)",
    )
    .unwrap()
});

/// `[sender] hiding directory Photos/private because of pattern private`.
///
/// `path` is greedy so the split lands on the *last* " because of pattern ":
/// a path may contain anything, and of the two a pattern holding that phrase
/// is the less likely.
static FILTER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\[(?:sender|generator|receiver|server|client)\] (?P<action>hiding|showing|protecting|risking) (?P<kind>file|directory) (?P<path>.*) because of pattern (?P<pattern>.*)$",
    )
    .unwrap()
});

static ERROR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^rsync(:| error:)").unwrap());

/// ssh's own diagnostics, which share the stream for a remote transfer.
///
/// These carry the *reason* a remote job failed. rsync only ever says
/// "unexplained error (code 255)" — the useful line ("Permission denied",
/// "Host key verification failed", "REMOTE HOST IDENTIFICATION HAS CHANGED")
/// comes from ssh and does not start with `rsync:`. Without this they reached
/// the activity log but never the collected-errors list behind the result
/// banner, so a failed remote sync reported that something went wrong and not
/// one word about what.
///
/// Deliberately a short list of known-fatal lines rather than anything
/// resembling "looks scary": ssh's routine chatter (`Warning: Permanently
/// added …`, the `@@@@` banner rule that decorates the host-key warning) is
/// *not* an error, and promoting it would put noise in front of the real cause.
static SSH_ERROR_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?x)
        ^(
            Host\ key\ verification\ failed
            # Distinguishes a CHANGED key from a merely unknown one — the
            # difference between first contact and someone may be in the
            # middle — so it must not be dropped as noise.
          | Host\ key\ for\ .+\ has\ changed
          | No\ .+\ host\ key\ is\ known\ for
          | Permission\ denied
          | ssh:
          | Connection\ closed\ by
          | Connection\ timed\ out
          | kex_exchange_identification:
          | Bad\ configuration\ option:
        )
        # Unanchored on purpose: ssh prints this padded inside its @-banner,
        # as `@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @`.
        # Anchoring it — which is the obvious thing to write — silently misses
        # the single loudest line ssh has.
        | WARNING:\ REMOTE\ HOST\ IDENTIFICATION\ HAS\ CHANGED
        # `user@host: Permission denied (publickey).` — the reason a key-based
        # login was refused, which is the single most likely remote failure.
        | :\ Permission\ denied\ \(
        ",
    )
    .unwrap()
});

/// rsync's own lines that report a failure and do *not* start with `rsync:`.
///
/// [`ERROR_RE`] is rsync's error prefix and nothing else. But the prefix is
/// added by one function in rsync (`rsyserr`, which appends the errno text);
/// what rsync prints through plain `rprintf` arrives bare, whatever its log
/// level. The summary line then says "see previous errors" about lines this
/// crate had classified as chatter. Each line below was read in the source of
/// rsync 3.5.0 and, except where a test says otherwise, produced with it:
///
/// - `IO error encountered -- skipping file deletion` (`delete_in_dir`,
///   generator.c, logged as mere FINFO). With `--delete`, once any part of the
///   source could not be read rsync stops deleting, because it can no longer
///   tell "gone from the source" from "could not be looked at". It is said
///   once per run and nowhere else: the mirror did not mirror. Deletions made
///   *before* the error was met have still happened — the line means "not all
///   of them", not "none".
/// - `Deletions stopped due to --max-delete limit (N skipped)`
///   (`generate_files`, FWARNING). The same consequence by another road, and
///   the only line that carries the count. Exit 25 repeats it in the summary
///   only when nothing worse happened; beside an exit 23 this is all there is.
/// - `ERROR: …` — rsync's second error marker. Every use of it in 3.5.0 is at
///   error level (FERROR / FERROR_XFER). Seen here as `ERROR: Skipping sender
///   remove of destination file: …`, where `--remove-source-files` left a file
///   in the source, and as `ERROR: destination must be a directory when
///   copying more than 1 file`. `WARNING: …` is deliberately not its twin:
///   rsync uses that for things it goes on to retry.
/// - `symlink has no referent: …` (`make_file`, flist.c, FERROR_XFER) and
///   `could not make way for …` (`delete_item`, delete.c, FERROR_XFER): the
///   *cause* of an exit 23 that has no other. The first also sets the I/O
///   error flag, so it is what stands behind a skipped deletion.
/// - `refusing to follow a symlink owned by an untrusted user; …` (new in
///   3.5.1, `secure_relative_open`, syscall.c, FERROR): a path component is a
///   symlink owned by someone other than root or the user, and the open fails
///   with ELOOP. Read in the 3.5.2 source, not produced: it needs a symlink
///   owned by another account.
///
/// Held to the bar [`SSH_ERROR_RE`] sets: lines known to mean something went
/// wrong, not lines that look as if they might. What is left off on purpose,
/// each of it asserted in the tests:
///
/// - `skipping non-regular file`, `skipping directory`, `cannot delete
///   non-empty directory`: all FINFO, all printed by runs that exit 0 (a
///   symlink under `--no-links`; a destination directory still holding
///   excluded files). Routine.
/// - `file has vanished: …` and `rsync warning: some files vanished …`: rsync
///   itself calls this "not an error, only a warning", deletion carries on,
///   and the exit code (24) already says all of it. A source in use loses
///   files mid-run as a matter of course; one "error" per file would bury
///   whatever else happened.
/// - `WARNING: … failed verification -- update discarded (will try again).`:
///   rsync retries, and says `ERROR:` if the retry fails too.
static UNPREFIXED_ERROR_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?x)
        ^(
            IO\ error\ encountered\ --\ skipping\ file\ deletion
          | Deletions\ stopped\ due\ to\ --max-delete\ limit
          | ERROR:\x20
          | symlink\ has\ no\ referent:
          | could\ not\ make\ way\ for\x20
          | refusing\ to\ follow\ a\ symlink\ owned\ by\ an\ untrusted\ user
        )
        ",
    )
    .unwrap()
});

fn parse_u64(s: &str) -> u64 {
    s.replace(',', "").parse().unwrap_or(0)
}

pub fn parse_itemize_line(line: &str) -> Option<ItemizedChange> {
    if let Some(c) = DELETING_RE.captures(line) {
        return Some(ItemizedChange {
            raw_flags: "*deleting".into(),
            path: c
                .name("path")
                .or_else(|| c.name("loose"))
                .map_or_else(String::new, |m| m.as_str().to_string()),
            link_target: None,
            deleted: true,
        });
    }
    ITEMIZE_RE.captures(line).map(|c| ItemizedChange {
        raw_flags: c["flags"].to_string(),
        path: c["path"].to_string(),
        link_target: c.name("target").map(|m| m.as_str().to_string()),
        deleted: false,
    })
}

pub fn parse_filter_line(line: &str) -> Option<FilterMatch> {
    FILTER_RE.captures(line).map(|c| FilterMatch {
        action: match &c["action"] {
            "hiding" => FilterAction::Hiding,
            "showing" => FilterAction::Showing,
            "protecting" => FilterAction::Protecting,
            _ => FilterAction::Risking,
        },
        is_dir: &c["kind"] == "directory",
        path: c["path"].to_string(),
        pattern: c["pattern"].to_string(),
    })
}

pub fn parse_progress_line(line: &str) -> Option<Progress> {
    PROGRESS_RE.captures(line).map(|c| Progress {
        bytes_done: parse_u64(&c["bytes"]),
        percent: c["pct"].parse().unwrap_or(0),
        rate_human: c["rate"].to_string(),
        elapsed: c["elapsed"].to_string(),
        xfr_index: c.name("xfr").and_then(|m| m.as_str().parse().ok()),
        check_phase: c.name("phase").map(|m| m.as_str().to_string()),
        check_remaining: c.name("rem").map(|m| parse_u64(m.as_str())),
        check_total: c.name("tot").map(|m| parse_u64(m.as_str())),
    })
}

/// Split a line that **begins** with a complete progress update and goes on:
/// the update, and the text that follows it.
///
/// `None` unless both are there — a line that is a progress update and nothing
/// more is [`parse_progress_line`]'s, and one that only resembles the start of
/// an update is not split at all.
fn split_glued_progress(line: &str) -> Option<(Progress, &str)> {
    let end = GLUED_PROGRESS_RE.find(line)?.end();
    let (update, rest) = line.split_at(end);
    if rest.trim().is_empty() {
        return None;
    }
    Some((parse_progress_line(update)?, rest))
}

pub fn parse_stats_block(text: &str) -> Stats {
    static PATS: Lazy<Vec<(&str, Regex)>> = Lazy::new(|| {
        vec![
            (
                "files_total",
                Regex::new(r"^Number of files: ([\d,]+)").unwrap(),
            ),
            (
                "files_created",
                Regex::new(r"^Number of created files: ([\d,]+)").unwrap(),
            ),
            (
                "files_deleted",
                Regex::new(r"^Number of deleted files: ([\d,]+)").unwrap(),
            ),
            (
                "files_transferred",
                Regex::new(r"^Number of regular files transferred: ([\d,]+)").unwrap(),
            ),
            (
                "total_size",
                Regex::new(r"^Total file size: ([\d,]+) bytes").unwrap(),
            ),
            (
                "transferred_size",
                Regex::new(r"^Total transferred file size: ([\d,]+) bytes").unwrap(),
            ),
            (
                "bytes_sent",
                Regex::new(r"^(?:Total bytes sent|sent) ([\d,]+) bytes").unwrap(),
            ),
            (
                "bytes_received",
                Regex::new(r"received ([\d,]+) bytes").unwrap(),
            ),
        ]
    });
    static SPEEDUP_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"speedup is ([\d.]+)").unwrap());

    let mut st = Stats::default();
    for raw in text.lines() {
        let line = raw.trim();
        for (key, rx) in PATS.iter() {
            // Each pattern is matched (searched, not anchored) against the
            // trimmed line; the sent/received trailer lines are not at column 0.
            if let Some(c) = rx.captures(line) {
                let v = parse_u64(&c[1]);
                let slot = match *key {
                    "files_total" => &mut st.files_total,
                    "files_created" => &mut st.files_created,
                    "files_deleted" => &mut st.files_deleted,
                    "files_transferred" => &mut st.files_transferred,
                    "total_size" => &mut st.total_size,
                    "transferred_size" => &mut st.transferred_size,
                    "bytes_sent" => &mut st.bytes_sent,
                    "bytes_received" => &mut st.bytes_received,
                    _ => unreachable!(),
                };
                if slot.is_none() {
                    *slot = Some(v);
                }
            }
        }
        if let Some(c) = SPEEDUP_RE.captures(line) {
            st.speedup = c[1].parse().ok();
        }
    }
    st
}

// ---------------------------------------------------------------------------
// Streaming parser — feed it raw stdout chunks from gio::Subprocess
// ---------------------------------------------------------------------------

/// Incremental parser: handles the fact that progress updates end in `\r`
/// while everything else ends in `\n`, and that chunk boundaries can fall
/// anywhere — including mid-line, mid-number and mid-character.
///
/// It buffers **bytes** and decodes a line only once the line is complete; see
/// "Bytes in, text out" in the crate docs for why, and for what rsync writes.
///
/// There are two ways in and one implementation. [`feed_bytes`] is the parser;
/// [`feed`] hands it the bytes of a `&str`. `feed` was kept, rather than
/// changed to take bytes, because text that is already a `&str` — a test's
/// literal, a line built with `format!` — was decoded by nobody and has no
/// boundary problem to cause, and because every caller that existed passes
/// exactly that. What reads from a process uses `feed_bytes` and does no
/// decoding of its own.
///
/// [`feed_bytes`]: StreamParser::feed_bytes
/// [`feed`]: StreamParser::feed
#[derive(Debug, Default)]
pub struct StreamParser {
    /// The bytes of the line that has not ended yet. Never contains a
    /// terminator once a `feed` has returned.
    buf: Vec<u8>,
}

impl StreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push a chunk of stdout exactly as it was read; returns every event
    /// completed by it.
    ///
    /// The chunk may end anywhere, inside a multibyte character included. The
    /// events returned over a whole stream are the same however the stream was
    /// cut into chunks.
    pub fn feed_bytes(&mut self, chunk: &[u8]) -> Vec<Event> {
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        while let Some(len) = self.buf[start..]
            .iter()
            .position(|b| matches!(b, b'\n' | b'\r'))
        {
            let end = start + len;
            Self::parse_line(&String::from_utf8_lossy(&self.buf[start..end]), &mut events);
            start = end + 1; // past the terminator
        }
        self.buf.drain(..start);
        events
    }

    /// [`feed_bytes`](Self::feed_bytes) for text that is already text.
    ///
    /// Not for process output: decoding a read in order to call this is the
    /// mistake `feed_bytes` exists to prevent.
    pub fn feed(&mut self, chunk: &str) -> Vec<Event> {
        self.feed_bytes(chunk.as_bytes())
    }

    /// Call after EOF to flush a final unterminated line.
    ///
    /// A stream cut short inside a character ends in an incomplete sequence,
    /// which decodes to a single U+FFFD like any other invalid one.
    pub fn finish(&mut self) -> Vec<Event> {
        let rest = std::mem::take(&mut self.buf);
        let mut events = Vec::new();
        Self::parse_line(&String::from_utf8_lossy(&rest), &mut events);
        events
    }

    /// The events of one line: none for a blank one, one for nearly every
    /// other, and two for a progress update with a line glued to it.
    fn parse_line(line: &str, events: &mut Vec<Event>) {
        if line.trim().is_empty() {
            return;
        }
        if let Some(ev) = Self::parse_structured(line) {
            events.push(ev);
            return;
        }
        // Only now, and only for a line that is nothing as a whole: whatever
        // parsed before this was added parses the same way still.
        if let Some((progress, rest)) = split_glued_progress(line) {
            events.push(Event::Progress(progress));
            events.push(Self::parse_structured(rest).unwrap_or_else(|| Self::message(rest)));
            return;
        }
        events.push(Self::message(line));
    }

    /// A line that is, whole, one of the formats this crate structures.
    fn parse_structured(line: &str) -> Option<Event> {
        if let Some(p) = parse_progress_line(line) {
            return Some(Event::Progress(p));
        }
        if let Some(c) = parse_itemize_line(line) {
            return Some(Event::Change(c));
        }
        parse_filter_line(line).map(Event::Filter)
    }

    fn message(line: &str) -> Event {
        Event::Message(Message {
            text: line.trim_end().to_string(),
            // A remote job's stream carries ssh's stderr as well as rsync's,
            // and for those failures ssh is the one that says why. And not
            // every failure rsync reports carries its prefix.
            is_error: ERROR_RE.is_match(line)
                || UNPREFIXED_ERROR_RE.is_match(line)
                || SSH_ERROR_RE.is_match(line),
        })
    }
}

// ---------------------------------------------------------------------------
// Exit-code translation for the UI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Success,
    /// Exit 23/24/25 — finished with errors: part of the run did not happen.
    /// Normal life for big syncs:
    /// show a warning banner with the collected error Messages attached,
    /// never a failure wall.
    Partial,
    Cancelled,
    Error,
}

/// Map an rsync exit code to a severity and a human-readable message.
pub fn classify_exit(code: i32) -> (Severity, String) {
    use Severity::*;
    let (sev, msg) = match code {
        0 => (Success, "Sync completed."),
        1 => (
            Error,
            "Syntax or usage error — the app built a bad command line.",
        ),
        2 => (Error, "Protocol incompatibility between rsync versions."),
        3 => (
            Error,
            "File selection error — a source or destination is invalid.",
        ),
        5 => (Error, "Error starting the client-server protocol."),
        10 => (
            Error,
            "Socket I/O error — check the network or remote host.",
        ),
        11 => (Error, "File I/O error — check disk space and permissions."),
        12 => (Error, "Protocol data stream error."),
        13 => (Error, "Diagnostics error."),
        14 => (Error, "IPC error."),
        20 => (Cancelled, "Sync was interrupted."),
        23 => (
            Partial,
            "Finished with errors: some files could not be transferred.",
        ),
        24 => (
            Partial,
            "Finished with errors: some source files vanished mid-sync.",
        ),
        25 => (Partial, "Stopped early: --max-delete limit reached."),
        30 => (Error, "Timeout waiting for data."),
        35 => (Error, "Timeout waiting for the remote to connect."),
        255 => (
            Error,
            "The remote shell (ssh) failed — check host and keys.",
        ),
        other => return (Error, format!("rsync exited with code {other}.")),
    };
    (sev, msg.to_string())
}

#[cfg(test)]
mod classify_exit_tests {
    use super::*;

    /// The table that decides how a run's end is presented: a toast, a
    /// warning banner, or the failure dialog. A code moving between those is
    /// a change in what the user is told, so every row is pinned.
    #[test]
    fn every_documented_exit_code_lands_in_its_severity() {
        use Severity::*;
        let expected = [
            (0, Success),
            (1, Error),
            (2, Error),
            (3, Error),
            (5, Error),
            (10, Error),
            (11, Error),
            (12, Error),
            (13, Error),
            (14, Error),
            (20, Cancelled),
            (23, Partial),
            (24, Partial),
            (25, Partial),
            (30, Error),
            (35, Error),
            (255, Error),
        ];
        for (code, severity) in expected {
            let (got, message) = classify_exit(code);
            assert_eq!(got, severity, "exit {code}");
            assert!(!message.is_empty(), "exit {code} has no message");
            assert!(
                !message.contains("exited with code"),
                "exit {code} fell through to the fallback: {message}"
            );
        }
    }

    /// A partial run did not necessarily reach the end (a drive may have
    /// died under it), so its sentence must never claim it completed.
    #[test]
    fn a_partial_run_never_says_completed() {
        for code in -1..=300 {
            let (severity, message) = classify_exit(code);
            if severity == Severity::Partial {
                assert!(!message.contains("Completed"), "exit {code}: {message}");
            }
        }
    }

    /// Only 23, 24 and 25 are Partial: anything else that is not success or
    /// an interrupt must reach the failure dialog, never a quiet banner.
    #[test]
    fn only_the_three_partial_codes_are_partial() {
        for code in -1..=300 {
            let partial = classify_exit(code).0 == Severity::Partial;
            assert_eq!(partial, matches!(code, 23..=25), "exit {code}");
        }
    }

    /// A code the table does not know is an error that names the code, so the
    /// user has something to search for.
    #[test]
    fn an_unknown_code_is_an_error_that_names_it() {
        for code in [4, 6, 21, 22, 26, 99, 124, 254, -1] {
            let (severity, message) = classify_exit(code);
            assert_eq!(severity, Severity::Error, "exit {code}");
            assert_eq!(message, format!("rsync exited with code {code}."));
        }
    }
}

#[cfg(test)]
mod ssh_error_tests {
    use super::*;

    /// Through the public streaming API, exactly as the app consumes it.
    fn is_error(line: &str) -> bool {
        let mut parser = StreamParser::new();
        match parser.feed(&format!("{line}\n")).into_iter().next() {
            Some(Event::Message(m)) => m.is_error,
            other => panic!("{line:?} did not parse as a Message: {other:?}"),
        }
    }

    /// Lines captured **verbatim** from ssh during remote-sync verification —
    /// copied out of a real failing transfer, not transcribed from memory.
    /// Each is the only statement of why a transfer failed; rsync itself
    /// reports nothing better than "unexplained error (code 255)".
    #[test]
    fn ssh_failure_lines_are_collected_as_errors() {
        for line in [
            // Refused key auth (the most likely remote failure of all).
            "definitive_group@127.0.0.1: Permission denied (password,keyboard-interactive).",
            "user@nas.local: Permission denied (publickey).",
            "Permission denied, please try again.",
            // First contact with strict checking on.
            "No ED25519 host key is known for [127.0.0.1]:2222 and you have requested strict checking.",
            // A CHANGED key. Note the padding and the surrounding @ — ssh
            // prints this inside a banner, so an anchored pattern misses it.
            "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @",
            "Host key for [127.0.0.1]:2222 has changed and you have requested strict checking.",
            "Host key verification failed.",
            // Never reached the host at all.
            "ssh: connect to host nas.local port 22: Connection refused",
            "ssh: Could not resolve hostname nope.invalid: Name or service not known",
            "Connection closed by 127.0.0.1 port 2222",
            "kex_exchange_identification: read: Connection reset by peer",
        ] {
            assert!(is_error(line), "should be collected as an error: {line:?}");
        }
    }

    /// A changed host key must be distinguishable from an unknown one in what
    /// the user is shown: the first means "possible man in the middle", the
    /// second means "you have not been here before".
    #[test]
    fn a_changed_host_key_says_so_and_not_merely_that_it_failed() {
        let changed =
            "Host key for [127.0.0.1]:2222 has changed and you have requested strict checking.";
        assert!(is_error(changed));
        assert!(is_error(
            "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @"
        ));
    }

    /// ssh is chatty on success too. Promoting its routine lines would bury the
    /// real cause under noise the next time something actually breaks.
    #[test]
    fn routine_ssh_chatter_is_not_an_error() {
        for line in [
            "Warning: Permanently added '[127.0.0.1]:2222' (ED25519) to the list of known hosts.",
            "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@",
            "Authenticated to 127.0.0.1 ([127.0.0.1]:2222) using \"publickey\".",
            "debug1: Reading configuration data /etc/ssh/ssh_config",
        ] {
            assert!(!is_error(line), "should NOT be an error: {line:?}");
        }
    }

    /// The pre-existing rsync classification must be untouched by the addition.
    #[test]
    fn rsync_lines_still_classify_as_before() {
        assert!(is_error(
            "rsync: [sender] link_stat \"/nope\" failed: No such file"
        ));
        assert!(is_error(
            "rsync error: some files could not be transferred (code 23)"
        ));
        assert!(!is_error("sending incremental file list"));
        assert!(!is_error("total size is 1,234  speedup is 5.67"));
    }
}

#[cfg(test)]
mod unprefixed_error_tests {
    use super::*;

    /// Through the public streaming API, exactly as the app consumes it.
    fn is_error(line: &str) -> bool {
        let mut parser = StreamParser::new();
        match parser.feed(&format!("{line}\n")).into_iter().next() {
            Some(Event::Message(m)) => m.is_error,
            other => panic!("{line:?} did not parse as a Message: {other:?}"),
        }
    }

    /// Lines copied out of real rsync 3.5.0 runs (paths shortened). None of
    /// them starts with `rsync:`, and each is the only statement of what it
    /// reports.
    #[test]
    fn failures_rsync_does_not_prefix_are_collected_as_errors() {
        for line in [
            // --delete, part of the source unreadable.
            "IO error encountered -- skipping file deletion",
            // --delete --max-delete=1, three files to delete.
            "Deletions stopped due to --max-delete limit (2 skipped)",
            // --remove-source-files with the source as its own destination.
            "ERROR: Skipping sender remove of destination file: a",
            // Two sources, and a destination that is a file.
            "ERROR: destination must be a directory when copying more than 1 file",
            // --copy-links and a dangling symlink; sets the I/O error flag.
            "symlink has no referent: \"/x/src/dangling\"",
            // A file where the destination has a non-empty directory.
            "could not make way for new regular file: x",
            // 3.5.1+: a path through a symlink another account owns.
            "refusing to follow a symlink owned by an untrusted user; use --insecure-links locally or \"insecure links = yes\" in a daemon module ONLY if every path component is trusted",
        ] {
            assert!(is_error(line), "should be collected as an error: {line:?}");
        }
    }

    /// What rsync prints on runs that went well, or prints about something the
    /// exit code already reports. The first four were captured from runs that
    /// exited 0.
    #[test]
    fn routine_rsync_notices_are_not_errors() {
        for line in [
            // --no-links / --no-D: exit 0.
            "skipping non-regular file \"link\"",
            "skipping non-regular file \"fifo\"",
            // --no-r: exit 0.
            "skipping directory sub",
            // --delete with an exclude protecting a file inside: exit 0.
            "cannot delete non-empty directory: gone",
            // Exit 24, which classify_exit reports as Partial in its own words.
            "file has vanished: \"/x/src/z_late.txt\"",
            "directory has vanished: \"/x/src/sub\"",
            "rsync warning: some files vanished before they could be transferred (code 24) at main.c(1394) [sender=3.5.0-g483b5efc]",
            // From rsync's source, not from a run: it goes on to retry.
            "WARNING: a.bin failed verification -- update discarded (will try again).",
            // -v on a healthy run.
            "sending incremental file list",
            "sent 125 bytes  received 33 bytes  316.00 bytes/sec",
            "total size is 2  speedup is 0.01 (DRY RUN)",
        ] {
            assert!(!is_error(line), "should NOT be an error: {line:?}");
        }
    }

    /// The list is anchored: the words turning up inside some other line — a
    /// file name echoed by `-v`, say — promote nothing.
    #[test]
    fn the_words_inside_another_line_promote_nothing() {
        for line in [
            "notes/IO error encountered -- skipping file deletion.txt",
            "building file list ... ERROR: not really",
            " ERROR: indented",
            "ERROR:no space",
        ] {
            assert!(!is_error(line), "should NOT be an error: {line:?}");
        }
    }

    /// Every classification that existed before is as it was.
    #[test]
    fn earlier_classifications_are_unchanged() {
        for line in [
            "rsync: [sender] opendir \"/x/src/locked\" failed: Permission denied (13)",
            "rsync error: some files/attrs were not transferred (see previous errors) (code 23) at main.c(1394) [sender=3.5.0]",
            "rsync error: the --max-delete limit stopped deletions (code 25) at main.c(1394) [sender=3.5.0-g483b5efc]",
            "user@nas.local: Permission denied (publickey).",
            "Host key verification failed.",
            "ssh: connect to host nas.local port 22: Connection refused",
        ] {
            assert!(is_error(line), "should still be an error: {line:?}");
        }
        for line in [
            "Warning: Permanently added '[127.0.0.1]:2222' (ED25519) to the list of known hosts.",
            "rsync warning: some files vanished before they could be transferred (code 24)",
            "exit=23",
        ] {
            assert!(!is_error(line), "should still not be an error: {line:?}");
        }
    }
}
