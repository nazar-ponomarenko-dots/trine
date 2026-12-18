#![cfg(not(feature = "lts"))]

//! Proves trine can link the shared C core (`colo-core`) through FFI.
//! The C core owns the behaviour; this test only checks the ABI boundary.

use colo_core_sys::{ColoWorkspace, line_hash, read_text, write_text};

#[test]
fn trine_links_colo_core_workspace() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "alpha\nbeta\n").unwrap();
    let workspace = ColoWorkspace::open(dir.path()).unwrap();
    let out = workspace.read("note.txt").unwrap();
    assert_eq!(out, "read note.txt lines=1-2/2\n1\talpha\n2\tbeta");
    let written = workspace.write("out/new.txt", "from colo-core").unwrap();
    assert_eq!(written, "write out/new.txt: created, 1 lines");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out/new.txt")).unwrap(),
        "from colo-core\n"
    );
}

#[test]
fn trine_core_does_exact_io_and_hashline_hashing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exact.txt");
    // No newline normalization: bytes in, bytes out.
    write_text(&path, "one\ntwo").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo");
    assert_eq!(read_text(&path).unwrap(), "one\ntwo");
    write_text(&path, "trailing\n").unwrap();
    assert_eq!(read_text(&path).unwrap(), "trailing\n");

    let missing = dir.path().join("missing.txt");
    assert_eq!(
        read_text(&missing).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );

    // Hashline anchors: stable, two chars, trailing whitespace ignored,
    // empty lines seeded by their line number.
    let hash = line_hash("let x = 1", 3);
    assert_eq!(hash.chars().count(), 2);
    assert_eq!(hash, line_hash("let x = 1   ", 3));
    assert_ne!(line_hash("", 1), line_hash("", 2));
    assert_ne!(line_hash("let x = 1", 3), line_hash("let x = 2", 3));
}
