//! A destination that is, contains or sits inside a source.
//!
//! rsync does not object: `photos` into `photos/backup` copies the backup into
//! itself, one level deeper on every run, and with `--delete` the same overlap
//! removes files from the source. So the job is refused before any rsync
//! exists. Only local folders can overlap; a remote side is never compared.
//!
//! ## Portal handles
//!
//! In the Flatpak every picked folder is a document-portal handle,
//! `/run/user/<uid>/doc/<doc-id>/<name>[/more]`, and two folders picked
//! separately get different doc ids — so their handle paths never share a
//! prefix even when one folder holds the other. The comparison is therefore
//! made on host paths, which the portal gives out for documents the app holds:
//! `org.freedesktop.portal.Documents.GetHostPaths(as doc_ids) -> a{say}`.
//! Outside the sandbox paths are real and are canonicalised instead.
//!
//! If the portal cannot say (it errors, or does not know the document) the
//! check cannot apply to that path and the run is not blocked: refusing a job
//! because of a failed lookup would stop every sandboxed sync on a portal
//! hiccup, to guard against a mistake the user has to make on purpose.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::job::Job;

/// How long the portal gets to answer. It is a local bus peer and answers in
/// milliseconds; the limit only keeps a wedged portal from leaving Start
/// looking dead.
const PORTAL_TIMEOUT_MS: i32 = 3000;

/// Which way two folders overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The destination is the source itself.
    Same,
    /// The destination is inside the source: the copy would feed itself.
    DestInsideSource,
    /// The source is inside the destination.
    SourceInsideDest,
}

/// One overlap, with the two folders as the user knows them: by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlap {
    pub kind: Kind,
    pub source_name: String,
    pub dest_name: String,
}

impl Overlap {
    /// What the refusal tells the user. Names, never the opaque handle path.
    pub fn explanation(&self) -> String {
        let (s, d) = (&self.source_name, &self.dest_name);
        match self.kind {
            Kind::Same => format!(
                "The destination “{d}” is the folder you are copying (“{s}”): Foresight \
                 would copy it onto itself. Pick a destination outside the folders you copy."
            ),
            Kind::DestInsideSource => format!(
                "The destination “{d}” is inside the source “{s}”: Foresight would copy the \
                 backup into itself. Pick a destination outside the folders you copy."
            ),
            Kind::SourceInsideDest => format!(
                "The source “{s}” is inside the destination “{d}”: Foresight would copy the \
                 destination into itself. Pick a destination outside the folders you copy."
            ),
        }
    }
}

/// Split a portal handle into its document id and what follows it
/// (`<name>[/more]`). `None` for any path that is not under
/// `/run/user/<uid>/doc/<doc-id>/`.
pub fn parse_handle(path: &Path) -> Option<(String, PathBuf)> {
    let mut comps = path.components();
    let want = |c: Option<Component>, s: &str| matches!(c, Some(Component::Normal(n)) if n == s);
    if !matches!(comps.next(), Some(Component::RootDir)) || !want(comps.next(), "run") {
        return None;
    }
    if !want(comps.next(), "user") {
        return None;
    }
    match comps.next() {
        Some(Component::Normal(uid))
            if !uid.is_empty() && uid.as_bytes().iter().all(u8::is_ascii_digit) => {}
        _ => return None,
    }
    if !want(comps.next(), "doc") {
        return None;
    }
    let Some(Component::Normal(id)) = comps.next() else {
        return None;
    };
    // The portal also keeps `by-app/<app-id>/<doc-id>/…` here; that is not a
    // document id, and an id never has a dot in it.
    let id = id.to_str()?;
    if id == "by-app" || id.is_empty() {
        return None;
    }
    Some((id.to_owned(), comps.as_path().to_path_buf()))
}

/// Remove `.` and resolve `..` by name alone, for a path that cannot be
/// canonicalised (it is not there from here, or it is a host path seen from
/// inside the sandbox).
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A path as the host sees it. `hosts` maps doc ids to the host path of the
/// document, as `GetHostPaths` returns them. `None` when the path is a handle
/// the portal did not resolve.
pub fn host_path(path: &Path, hosts: &HashMap<String, PathBuf>) -> Option<PathBuf> {
    let Some((id, rest)) = parse_handle(path) else {
        return Some(std::fs::canonicalize(path).unwrap_or_else(|_| lexical(path)));
    };
    let root = hosts.get(&id)?;
    // For a folder the handle is `<doc-id>/<name>/…` and the document's host
    // path ends in that same name; for a file likewise. So the leading name is
    // already part of `root` and is not added twice.
    let mut rest = rest.components().peekable();
    if let (Some(Component::Normal(first)), Some(last)) = (rest.peek(), root.file_name()) {
        if *first == last {
            rest.next();
        }
    }
    let mut out = root.clone();
    out.extend(rest.map(|c| c.as_os_str().to_owned()));
    Some(lexical(&out))
}

/// Like [`host_path`], for a source rsync does not follow. A source operand
/// without a trailing `/` is copied as itself, so a link is copied as the link
/// and what it points to is never walked: only where the link lies counts. A
/// handle is already given by where the document lies, so it is left alone.
fn host_path_unfollowed(path: &Path, hosts: &HashMap<String, PathBuf>) -> Option<PathBuf> {
    if parse_handle(path).is_none() {
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            // A bare name has an empty parent, which is the current folder.
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            if let Ok(parent) = std::fs::canonicalize(parent) {
                return Some(parent.join(name));
            }
        }
    }
    host_path(path, hosts)
}

/// Whether `inner` is `outer` or below it, by whole components: `/a/b` is not
/// inside `/a/bc`, which a string prefix would say.
fn inside(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer)
}

/// The first overlap between the sources and the destination, all already host
/// paths. Each source is named by its last component for the message.
pub fn find_overlap(sources: &[PathBuf], dest: &Path) -> Option<Overlap> {
    let name = |p: &Path| {
        p.file_name()
            .unwrap_or_else(|| OsStr::new("/"))
            .to_string_lossy()
            .into_owned()
    };
    sources.iter().find_map(|s| {
        let kind = if s == dest {
            Kind::Same
        } else if inside(dest, s) {
            Kind::DestInsideSource
        } else if inside(s, dest) {
            Kind::SourceInsideDest
        } else {
            return None;
        };
        Some(Overlap {
            kind,
            source_name: name(s),
            dest_name: name(dest),
        })
    })
}

/// The portal document ids among the job's local paths. Empty when nothing
/// needs the portal, in which case the check can be made on the spot.
pub fn doc_ids(job: &Job) -> Vec<String> {
    let mut ids: Vec<String> = local_paths(job)
        .filter_map(|p| parse_handle(p).map(|(id, _)| id))
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The paths of the job that live on this machine. A remote job has one side
/// that is not a local path at all, so nothing is compared.
fn local_paths(job: &Job) -> Box<dyn Iterator<Item = &Path> + '_> {
    if job.remote.is_some() {
        Box::new(std::iter::empty())
    } else {
        Box::new(
            job.sources
                .iter()
                .map(|s| s.path.as_path())
                .chain(std::iter::once(job.dest.as_path())),
        )
    }
}

/// Whether options typed into the extra arguments make rsync follow source
/// links (-L/--copy-links, -k/--copy-dirlinks, --copy-unsafe-links), counting
/// only options before a `--`. A short-option cluster is matched by letter, so
/// one that merely carries an `L` or `k` in a value may count too: that only
/// restores the stricter judgement by the link's target, the safe direction.
fn follows_links(extra_args: &[String]) -> bool {
    extra_args.iter().take_while(|a| *a != "--").any(|a| {
        matches!(
            a.as_str(),
            "--copy-links" | "--copy-dirlinks" | "--copy-unsafe-links"
        ) || (a.starts_with('-') && !a.starts_with("--") && a[1..].contains(['L', 'k']))
    })
}

/// The overlap in this job, given what the portal said about its handles.
pub fn check(job: &Job, hosts: &HashMap<String, PathBuf>) -> Option<Overlap> {
    if job.remote.is_some() {
        return None;
    }
    // rsync follows a source link for "the contents of" a lone folder
    // (`Job::source_args` gives it a trailing `/`), and whenever the extra
    // arguments ask it to follow links; otherwise an operand is copied as
    // itself, a link as the link.
    let follows = follows_links(&job.extra_args) || (job.sync_contents && job.is_single_dir());
    let sources: Vec<PathBuf> = job
        .sources
        .iter()
        .filter_map(|s| {
            if follows {
                host_path(&s.path, hosts)
            } else {
                host_path_unfollowed(&s.path, hosts)
            }
        })
        .collect();
    let dest = host_path(&job.dest, hosts)?;
    find_overlap(&sources, &dest)
}

/// Ask the portal where documents really are. Any failure gives an empty map,
/// which [`check`] reads as "cannot tell". Asynchronous, so a slow portal never
/// freezes the window.
pub async fn host_paths(ids: Vec<String>) -> HashMap<String, PathBuf> {
    ask_portal(ids).await.unwrap_or_default()
}

async fn ask_portal(ids: Vec<String>) -> Result<HashMap<String, PathBuf>, glib::Error> {
    let bus = gio::bus_get_future(gio::BusType::Session).await?;
    let reply = bus
        .call_future(
            Some("org.freedesktop.portal.Documents"),
            "/org/freedesktop/portal/documents",
            "org.freedesktop.portal.Documents",
            "GetHostPaths",
            Some(&(ids,).to_variant()),
            Some(glib::VariantTy::new("(a{say})").expect("a valid type string")),
            gio::DBusCallFlags::NONE,
            PORTAL_TIMEOUT_MS,
        )
        .await?;
    decode_reply(&reply).ok_or_else(|| {
        glib::Error::new(
            gio::IOErrorEnum::InvalidData,
            "unexpected GetHostPaths reply",
        )
    })
}

/// `(a{say})` into doc id → host path. Byte strings come NUL-terminated.
fn decode_reply(reply: &glib::Variant) -> Option<HashMap<String, PathBuf>> {
    let (map,): (HashMap<String, Vec<u8>>,) = reply.get()?;
    Some(
        map.into_iter()
            .map(|(id, bytes)| {
                let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                (id, PathBuf::from(OsStr::from_bytes(&bytes[..end])))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::Source;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn job(sources: &[&str], dest: &str) -> Job {
        Job {
            sources: sources
                .iter()
                .map(|s| Source {
                    path: p(s),
                    is_dir: true,
                })
                .collect(),
            dest: p(dest),
            ..Job::default()
        }
    }

    #[test]
    fn a_handle_gives_its_doc_id_and_the_rest() {
        assert_eq!(
            parse_handle(Path::new("/run/user/1000/doc/ab12cd34/photos/2024")),
            Some(("ab12cd34".into(), p("photos/2024")))
        );
        assert_eq!(
            parse_handle(Path::new("/run/user/1000/doc/ab12cd34")),
            Some(("ab12cd34".into(), p("")))
        );
    }

    #[test]
    fn ordinary_paths_are_not_handles() {
        for s in [
            "/home/me/photos",
            "/run/user/1000/gvfs/x",
            "/run/user/me/doc/ab/x",
            "/run/user/1000/doc",
            "/run/user/1000/doc/by-app/org.x.App/ab/x",
            "run/user/1000/doc/ab/x",
        ] {
            assert_eq!(parse_handle(Path::new(s)), None, "{s}");
        }
    }

    #[test]
    fn overlap_is_by_component_not_by_string() {
        assert_eq!(find_overlap(&[p("/a/b")], Path::new("/a/bc")), None);
        assert_eq!(find_overlap(&[p("/a/bc")], Path::new("/a/b")), None);
        assert_eq!(find_overlap(&[p("/a/b")], Path::new("/c")), None);
    }

    #[test]
    fn the_three_overlaps_are_told_apart() {
        let kind = |s: &str, d: &str| find_overlap(&[p(s)], Path::new(d)).map(|o| o.kind);
        assert_eq!(kind("/a/b", "/a/b"), Some(Kind::Same));
        assert_eq!(kind("/a/b", "/a/b/backup"), Some(Kind::DestInsideSource));
        assert_eq!(kind("/a/b/c", "/a/b"), Some(Kind::SourceInsideDest));
    }

    #[test]
    fn any_of_several_sources_can_overlap() {
        let o = find_overlap(
            &[p("/x/one"), p("/a/photos")],
            Path::new("/a/photos/backup"),
        );
        assert_eq!(
            o,
            Some(Overlap {
                kind: Kind::DestInsideSource,
                source_name: "photos".into(),
                dest_name: "backup".into(),
            })
        );
    }

    #[test]
    fn the_message_names_both_folders() {
        let text = find_overlap(&[p("/a/photos")], Path::new("/a/photos/backup"))
            .unwrap()
            .explanation();
        assert!(
            text.contains("“backup”") && text.contains("“photos”"),
            "{text}"
        );
        assert!(!text.contains("/a/"), "{text}");
    }

    #[test]
    fn two_handles_with_different_ids_overlap_through_their_host_paths() {
        let hosts = HashMap::from([
            ("id1".to_string(), p("/home/me/photos")),
            ("id2".to_string(), p("/home/me/photos/backup")),
        ]);
        let j = job(
            &["/run/user/1000/doc/id1/photos"],
            "/run/user/1000/doc/id2/backup",
        );
        assert_eq!(doc_ids(&j), ["id1", "id2"]);
        let o = check(&j, &hosts).expect("overlap");
        assert_eq!(o.kind, Kind::DestInsideSource);
        assert_eq!(
            (o.source_name.as_str(), o.dest_name.as_str()),
            ("photos", "backup")
        );
    }

    #[test]
    fn a_path_below_a_handle_is_added_to_its_host_path() {
        let hosts = HashMap::from([("id1".to_string(), p("/home/me/photos"))]);
        assert_eq!(
            host_path(Path::new("/run/user/1000/doc/id1/photos/2024/x"), &hosts),
            Some(p("/home/me/photos/2024/x"))
        );
        // A document whose handle carries no leading name.
        assert_eq!(
            host_path(Path::new("/run/user/1000/doc/id1/2024"), &hosts),
            Some(p("/home/me/photos/2024"))
        );
    }

    #[test]
    fn an_unresolved_handle_cannot_be_checked_and_blocks_nothing() {
        let j = job(
            &["/run/user/1000/doc/id1/photos"],
            "/run/user/1000/doc/id2/backup",
        );
        assert_eq!(check(&j, &HashMap::new()), None);
    }

    #[test]
    fn the_portal_reply_decodes_to_host_paths() {
        let reply = (HashMap::from([(
            "id1".to_string(),
            b"/home/me/photos\0".to_vec(),
        )]),)
            .to_variant();
        assert_eq!(reply.type_().as_str(), "(a{say})");
        assert_eq!(
            decode_reply(&reply),
            Some(HashMap::from([("id1".to_string(), p("/home/me/photos"))]))
        );
    }

    #[test]
    fn a_remote_job_is_never_compared() {
        let mut j = job(&["/a/photos"], "/a/photos/backup");
        assert!(check(&j, &HashMap::new()).is_some());
        j.remote = Some(crate::job::Remote::Dest("me@host:/a/photos/backup".into()));
        assert_eq!(check(&j, &HashMap::new()), None);
        assert!(doc_ids(&j).is_empty());
    }

    #[test]
    fn real_paths_are_canonicalised_so_a_link_does_not_hide_the_overlap() {
        let dir = std::env::temp_dir().join(format!("fs14-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("photos/backup")).unwrap();
        std::os::unix::fs::symlink(dir.join("photos"), dir.join("alias")).unwrap();
        let j = job(
            &[dir.join("photos").to_str().unwrap()],
            dir.join("alias/backup").to_str().unwrap(),
        );
        let o = check(&j, &HashMap::new()).expect("overlap through the link");
        assert_eq!(o.kind, Kind::DestInsideSource);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tree with `photos/backup`, and links to `photos` and to `photos/backup`
    /// placed outside it.
    fn linked_tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("r2b-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data/photos/backup")).unwrap();
        std::fs::create_dir_all(dir.join("links")).unwrap();
        std::os::unix::fs::symlink(dir.join("data/photos"), dir.join("links/photos-link")).unwrap();
        dir
    }

    #[test]
    fn a_source_link_that_is_copied_as_a_link_is_judged_where_it_lies() {
        // Without "Sync folder contents" rsync -a copies `photos-link` as the
        // link itself, so a destination inside what it points to is no overlap.
        let dir = linked_tree("off");
        let j = job(
            &[dir.join("links/photos-link").to_str().unwrap()],
            dir.join("data/photos/backup").to_str().unwrap(),
        );
        assert_eq!(check(&j, &HashMap::new()), None);
        // Two sources are always copied as they are, links included.
        let mut two = j.clone();
        two.sources.push(Source {
            path: dir.join("data/other"),
            is_dir: true,
        });
        assert_eq!(check(&two, &HashMap::new()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extra_arguments_that_follow_links_judge_the_link_by_its_target() {
        // rsync -L, -k and --copy-unsafe-links walk a source link's target
        // even without "Sync folder contents" (measured with rsync 3.5.2), so
        // the overlap round 1 refused must still be refused.
        let dir = linked_tree("extra");
        for opts in [
            vec!["-L"],
            vec!["--copy-links"],
            vec!["-k"],
            vec!["--copy-dirlinks"],
            vec!["--copy-unsafe-links"],
            vec!["-aL"],
        ] {
            let mut j = job(
                &[dir.join("links/photos-link").to_str().unwrap()],
                dir.join("data/photos/backup").to_str().unwrap(),
            );
            j.extra_args = opts.iter().map(|s| s.to_string()).collect();
            assert!(
                check(&j, &HashMap::new()).is_some(),
                "{opts:?} was let through"
            );
        }
        // After a `--` those are file names, not options.
        let mut j = job(
            &[dir.join("links/photos-link").to_str().unwrap()],
            dir.join("data/photos/backup").to_str().unwrap(),
        );
        j.extra_args = vec!["--".into(), "-L".into()];
        assert_eq!(check(&j, &HashMap::new()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_source_link_that_is_followed_is_judged_by_its_target() {
        // With "Sync folder contents" the operand is `photos-link/` and rsync
        // walks the target.
        let dir = linked_tree("on");
        let mut j = job(
            &[dir.join("links/photos-link").to_str().unwrap()],
            dir.join("data/photos/backup").to_str().unwrap(),
        );
        j.sync_contents = true;
        let o = check(&j, &HashMap::new()).expect("overlap through the followed link");
        assert_eq!(o.kind, Kind::DestInsideSource);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_source_link_is_still_an_overlap_where_the_link_itself_lies() {
        // The link sits inside the destination: the copy would put it there.
        let dir = linked_tree("in");
        let j = job(
            &[dir.join("links/photos-link").to_str().unwrap()],
            dir.join("links").to_str().unwrap(),
        );
        let o = check(&j, &HashMap::new()).expect("link inside the destination");
        assert_eq!(o.kind, Kind::SourceInsideDest);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
