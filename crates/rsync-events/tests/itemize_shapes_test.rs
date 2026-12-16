//! Line shapes rsync 3.5.2 prints that the itemize parser must take as they are.
//! Every input below was captured from the pinned rsync, not written from the
//! documentation. reference/rsync_events_selfcheck.py checks the same cases
//! against the Python spec; change both or neither.

use rsync_events::parse_itemize_line;

/// `T` in the time column: the modification time is set to the transfer time,
/// which is what rsync reports for an updated file under `--no-times`. It is a
/// change like any other and must reach the Preview.
#[test]
fn a_capital_t_in_the_time_column_is_a_change() {
    let c = parse_itemize_line(">f..T...... f.txt").expect("an itemized change");
    assert_eq!(c.raw_flags, ">f..T......");
    assert_eq!(c.path, "f.txt");
    assert!(!c.deleted);
}

/// The lowercase form still parses as before.
#[test]
fn a_lowercase_t_in_the_time_column_is_a_change() {
    let c = parse_itemize_line(">f.st...... f.txt").expect("an itemized change");
    assert_eq!(c.path, "f.txt");
}

/// rsync pads `*deleting` to the 11-column flag field and writes one space
/// before the name: always three spaces, then the name exactly as it is. A name
/// that starts with spaces keeps them, or the deletion confirmation lists a
/// file that does not exist.
#[test]
fn a_deleted_name_keeps_its_leading_spaces() {
    for (line, name) in [
        ("*deleting   plain.txt", "plain.txt"),
        ("*deleting   olddir/", "olddir/"),
        ("*deleting    one.txt", " one.txt"),
        ("*deleting     two.txt", "  two.txt"),
    ] {
        let c = parse_itemize_line(line).expect("a deletion");
        assert!(c.deleted, "{line:?}");
        assert_eq!(c.path, name, "{line:?}");
    }
}

/// A deletion printed with other spacing (an `--out-format=%i%n` typed into the
/// extra arguments gives two spaces and no separator) is still a deletion, so
/// a mirror never runs with nothing to confirm because a line went unread.
#[test]
fn a_deletion_with_other_spacing_still_counts() {
    let c = parse_itemize_line("*deleting  odd.txt").expect("a deletion");
    assert!(c.deleted);
    assert_eq!(c.path, "odd.txt");
}
