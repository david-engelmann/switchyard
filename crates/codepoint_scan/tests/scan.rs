//! Integration pins for the workspace codepoint_scan binary.
//!
//! Moved from root tests/setup.rs in slice SY-S5 as a recorded
//! mechanical consequence of isolating codepoint_scan into its own
//! unpublished workspace crate under amended Obligation S2 and
//! Obligation SY-35, where CARGO_BIN_EXE_codepoint_scan resolves on
//! the crate that declares the binary target.

use std::path::{Path, PathBuf};
use std::process::Command;

struct ScanOutput {
    status: i32,
    stdout: String,
    stderr: String,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("switchyard-scan-test-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn scan_tree(root: &Path) -> ScanOutput {
    let output = Command::new(env!("CARGO_BIN_EXE_codepoint_scan"))
        .arg(root)
        .output()
        .unwrap();
    ScanOutput {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn scan_tree_with_extra(root: &Path, extra: &str) -> ScanOutput {
    let output = Command::new(env!("CARGO_BIN_EXE_codepoint_scan"))
        .arg(root)
        .arg(extra)
        .output()
        .unwrap();
    ScanOutput {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

// Audit finding SY-A56: the scanner refuses an argument standing
// after the scan root. Before the fix the extra argument was
// dropped silently and the scan answered for the root alone, so
// the first pin below failed on the missing refusal and the
// second on the count report the old code printed instead.

#[test]
fn codepoint_scan_refuses_an_argument_after_the_root() {
    let dir = temp_dir("extra-argument");
    std::fs::write(dir.join("clean.md"), "clean").unwrap();
    let result = scan_tree_with_extra(&dir, "second-root");
    assert_eq!(result.status, 2, "{}", result.stdout);
    assert!(
        result.stderr.contains("at most one argument"),
        "{}",
        result.stderr
    );
    assert_eq!(result.stderr.lines().count(), 1, "{}", result.stderr);
    assert!(result.stdout.is_empty(), "{}", result.stdout);
}

#[test]
fn codepoint_scan_refuses_an_extra_argument_before_scanning() {
    let dir = temp_dir("extra-argument-dirty");
    std::fs::write(dir.join("note.md"), "a\u{2014}b").unwrap();
    let result = scan_tree_with_extra(&dir, "second-root");
    assert_eq!(result.status, 2, "{}", result.stdout);
    assert!(result.stdout.is_empty(), "{}", result.stdout);
}

#[test]
fn codepoint_scan_reports_zero_for_repo_tree() {
    let root = repo_root();
    assert!(root.join("AGENTS.md").is_file());
    assert!(root.join("CONTRACT.md").is_file());
    let result = scan_tree(&root);
    assert_eq!(result.status, 0, "{}", result.stdout);
    assert!(result.stdout.contains("em dash U+2014 count 0"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_with_no_argument_scans_the_current_directory() {
    // The scanner's module doc names the scan root defaulting
    // to the current directory among the port's deliberate
    // differences from the setup scanner, and the workflow scan
    // step names no root and relies on that default over the
    // checkout tree. Every other drive of the scanner in this
    // suite names its root, so the default stands pinned here.
    // A scanner defaulting to any fixed tree reports zero
    // counts over the staged tree at exit 0, and one refusing
    // with no argument exits 2, and this pin fails on both.
    let dir = temp_dir("no-argument");
    std::fs::write(dir.join("note.md"), "a\u{2014}b").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codepoint_scan"))
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        stdout.lines().any(|line| line == "em dash U+2014 count 1"),
        "{stdout}"
    );
}

#[test]
fn codepoint_scan_counts_an_em_dash() {
    let dir = temp_dir("em-dash");
    std::fs::write(dir.join("note.md"), "a\u{2014}b").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1);
    assert!(result.stdout.contains("em dash U+2014 count 1"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
    assert!(result.stdout.contains("note.md"));
}

#[test]
fn codepoint_scan_scans_a_root_whose_name_is_not_unicode() {
    use std::os::unix::ffi::OsStringExt;
    let parent = temp_dir("nonunicode");
    let dir = parent.join(std::ffi::OsString::from_vec(vec![b'r', 0xff, b'o', b't']));
    // Recorded correction under SY-26 for macOS gate parity: APFS
    // rejects directory creation on raw 0xff non-UTF-8 byte names
    // with EILSEQ (or PermissionDenied under seatbelt). Where the
    // filesystem creates the directory (Linux), the scan counts the
    // dash inside it at exit 1 as before; where APFS refuses the
    // mkdir, passing the non-UTF-8 path still proves args_os avoids
    // an exit 101 panic and refuses cleanly as a missing root at
    // exit 2. Notice codepoint_scan itself stays dependency-free so
    // raw_os_error 92 (macOS EILSEQ) and 84 (Linux EILSEQ) are checked
    // directly alongside PermissionDenied.
    match std::fs::create_dir_all(&dir) {
        Ok(()) => {
            std::fs::write(dir.join("note.md"), "a\u{2014}b").unwrap();
            let result = scan_tree(&dir);
            assert_eq!(result.status, 1, "{}", result.stderr);
            assert!(result.stdout.contains("em dash U+2014 count 1"));
        }
        Err(err)
            if err.kind() == std::io::ErrorKind::PermissionDenied
                || matches!(err.raw_os_error(), Some(92 | 84)) =>
        {
            let result = scan_tree(&dir);
            assert_eq!(result.status, 2, "{}", result.stderr);
            assert!(result.stderr.contains("scan error"), "{}", result.stderr);
        }
        Err(err) => panic!("unexpected create_dir_all failure: {err}"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn codepoint_scan_counts_a_dash_in_a_file_whose_name_is_not_unicode() {
    // SY-P61: the scanner's module doc states that every file in
    // the tree is scanned, whatever its name, and the walk takes
    // each entry by its file type alone. The standing non Unicode
    // pin stages the scan root's own name, which travels the
    // argument path, and every file name staged inside a tree was
    // clean ASCII, so a walk that took entry names through a
    // String conversion would skip such a file while the root pin
    // still passed. This pin stages the byte built name inside a
    // clean root, in the form the root pin beside it uses. The pin
    // is gated to Linux because a raw 0xFF byte file name cannot
    // be staged on macOS, where the filesystem refuses it.
    use std::os::unix::ffi::OsStringExt;
    let dir = temp_dir("nonunicode-file");
    let name = std::ffi::OsString::from_vec(vec![b'n', 0xff, b't', b'e', b'.', b'm', b'd']);
    std::fs::write(dir.join(name), "a\u{2014}b").unwrap();
    std::fs::write(dir.join("clean.md"), "clean").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1, "{}", result.stderr);
    assert!(result.stdout.contains("em dash U+2014 count 1"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_counts_an_en_dash() {
    let dir = temp_dir("en-dash");
    std::fs::write(dir.join("note.md"), "a\u{2013}b").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1);
    assert!(result.stdout.contains("en dash U+2013 count 1"));
    assert!(result.stdout.contains("em dash U+2014 count 0"));
}

#[test]
fn codepoint_scan_scans_a_root_under_an_excluded_ancestor() {
    let dir = temp_dir("excluded-ancestor").join("venv").join("tree");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("note.md"), "a\u{2014}b").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1);
    assert!(result.stdout.contains("em dash U+2014 count 1"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_skips_excluded_dirs_below_the_root() {
    let dir = temp_dir("excluded-dirs");
    let cache = dir.join("build");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("note.md"), "a\u{2014}b").unwrap();
    std::fs::write(dir.join("clean.md"), "clean").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 0);
    assert!(result.stdout.contains("em dash U+2014 count 0"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_reports_per_file_counts_over_two_dash_files() {
    // SY-P60: every standing pin stages at most one file carrying
    // a dash and asserts the totals with a name containment, so a
    // scanner printing its running totals in its hit lines, or the
    // two counts exchanged there, or one that stopped after the
    // first dash file, passed every pin. This pin stages two files
    // with distinct counts of both dashes and asserts both hit
    // lines whole with their per file counts beside the totals, so
    // each of those wrong forms fails it.
    let dir = temp_dir("two-dash-files");
    std::fs::write(
        dir.join("first.md"),
        "one \u{2014} two \u{2014} three \u{2013} four",
    )
    .unwrap();
    std::fs::write(
        dir.join("second.md"),
        "one \u{2013} two \u{2013} three \u{2013} four \u{2014} five",
    )
    .unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1, "{}", result.stdout);
    let first_line = format!("{}: em dash 2, en dash 1", dir.join("first.md").display());
    let second_line = format!("{}: em dash 1, en dash 3", dir.join("second.md").display());
    assert!(
        result.stdout.lines().any(|line| line == first_line),
        "{}",
        result.stdout
    );
    assert!(
        result.stdout.lines().any(|line| line == second_line),
        "{}",
        result.stdout
    );
    assert!(result.stdout.contains("em dash U+2014 count 3"));
    assert!(result.stdout.contains("en dash U+2013 count 4"));
}

#[test]
fn codepoint_scan_skips_the_remaining_excluded_dirs_below_the_root() {
    // SY-P34: the excluded dirs pin above stages build alone, and
    // the repo tree pin discriminates target and .git only through
    // a decode failure, so the five names staged here stood in no
    // tree any pin scanned. A wrong form of the exclusion list
    // that dropped or misspelled any of the five counts the dash
    // staged under it and fails this pin at its exit assertion,
    // and the clean file at the root holds the drive honest.
    let dir = temp_dir("excluded-dirs-remaining");
    std::fs::write(dir.join("clean.md"), "clean").unwrap();
    for name in [
        "__pycache__",
        ".pytest_cache",
        ".venv",
        "node_modules",
        "dist",
    ] {
        let excluded = dir.join(name);
        std::fs::create_dir_all(&excluded).unwrap();
        std::fs::write(excluded.join("note.md"), "a\u{2014}b").unwrap();
    }
    let result = scan_tree(&dir);
    assert_eq!(result.status, 0, "{}", result.stdout);
    assert!(result.stdout.contains("em dash U+2014 count 0"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_fails_loudly_on_undecodable_input() {
    let dir = temp_dir("undecodable");
    std::fs::write(dir.join("note.md"), b"\xff\xfe not utf-8").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 2);
    assert!(result.stderr.contains("note.md"));
}

#[test]
fn codepoint_scan_refuses_a_root_that_does_not_stand() {
    // The scanner's module doc names a scan root that does not
    // stand as a scan error at exit 2, one of its four deliberate
    // differences from the setup scanner, which exited 0 with
    // zero counts there. The pin drives the built scanner at a
    // root that is never created, so it fails on any form that
    // falls back to a default root and reports zero counts, and
    // on any form that panics on the missing root at exit 101.
    let dir = temp_dir("missing-root").join("no-such-root");
    let result = scan_tree(&dir);
    assert_eq!(result.status, 2);
    let root = dir.display().to_string();
    assert!(
        result
            .stderr
            .lines()
            .any(|line| line.contains("scan error") && line.contains(&root)),
        "{}",
        result.stderr
    );
}

#[test]
fn codepoint_scan_counts_a_dash_in_a_file_with_no_suffix() {
    let dir = temp_dir("no-suffix");
    std::fs::write(dir.join("LICENSE"), "a\u{2014}b").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1);
    assert!(result.stdout.contains("em dash U+2014 count 1"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_counts_a_dash_in_an_uppercase_suffix_file() {
    let dir = temp_dir("upper-suffix");
    std::fs::write(dir.join("UPPER.MD"), "a\u{2014}b").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1);
    assert!(result.stdout.contains("em dash U+2014 count 1"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_skips_a_file_with_an_uppercase_binary_suffix() {
    let dir = temp_dir("upper-binary");
    std::fs::write(dir.join("FAKE.PNG"), "a\u{2014}b").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 0);
    assert!(result.stdout.contains("em dash U+2014 count 0"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_skips_an_excluded_dir_below_the_first_level() {
    // SY-P102: the excluded directory name test stands applied at
    // every level of the walk, and the standing pin stages its
    // build directory directly below the root alone, a shape that
    // cannot discriminate a form that tested names among the
    // root's own entries and never below them. This pin stages the
    // dash file two levels down, inside a build directory below an
    // ordinary directory, so that wrong form counts the dash and
    // answers exit 1 here.
    let dir = temp_dir("excluded-dirs-deep");
    let nested = dir.join("ordinary").join("build");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("note.md"), "a\u{2014}b").unwrap();
    std::fs::write(dir.join("clean.md"), "clean").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 0, "{}", result.stdout);
    assert!(result.stdout.contains("em dash U+2014 count 0"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
}

#[test]
fn codepoint_scan_fails_loudly_on_a_file_it_cannot_read() {
    // SY-P101: the scanner's read failure seat stood exercised by
    // no pin, every file every scanner pin stages being a readable
    // regular file, so the seat's refusal could fall silent or
    // vanish into a skip with every gate standing green. A symlink
    // whose target does not stand reaches the seat deterministically
    // on any platform and under any user, where a permission
    // staging's answer turns on that user. The pin fails for a real
    // reason on each plausible wrong form, a walk that skipped a
    // file it could not read answering exit 0 over the clean file,
    // a walk that treated every symlink as a directory answering
    // exit 0 without reading the link, and a panic answering 101.
    let dir = temp_dir("unreadable-file");
    std::fs::write(dir.join("clean.md"), "clean").unwrap();
    let link = dir.join("broken.md");
    std::os::unix::fs::symlink(dir.join("no-such-target"), &link).unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 2, "{}", result.stdout);
    assert!(result.stdout.is_empty(), "{}", result.stdout);
    let link_path = link.display().to_string();
    assert!(
        result
            .stderr
            .lines()
            .any(|line| line.contains("scan error") && line.contains(&link_path)),
        "{}",
        result.stderr
    );
}

#[test]
fn codepoint_scan_counts_dash_files_below_the_root() {
    // SY-P81: the walk's descent into a plain subdirectory stood
    // pinned only in the skip direction, every dash bearing file
    // a pin staged standing at its drive's scan root, so a walk
    // that never recursed counted each staged tree exactly as the
    // pins expect and passed every pin. This pin stages a dash
    // file one level down and a second two levels down and asserts
    // both hit lines naming the nested paths, so it fails on a
    // walk that reads only its root and on one that descends only
    // one level.
    let dir = temp_dir("descent");
    let sub = dir.join("sub");
    let deep = sub.join("deep");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(sub.join("note.md"), "a\u{2014}b").unwrap();
    std::fs::write(deep.join("note.md"), "a\u{2014}b").unwrap();
    let result = scan_tree(&dir);
    assert_eq!(result.status, 1, "{}", result.stdout);
    assert!(result.stdout.contains("em dash U+2014 count 2"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
    let sub_line = format!("{}: em dash 1, en dash 0", sub.join("note.md").display());
    let deep_line = format!("{}: em dash 1, en dash 0", deep.join("note.md").display());
    assert!(
        result.stdout.lines().any(|line| line == sub_line),
        "{}",
        result.stdout
    );
    assert!(
        result.stdout.lines().any(|line| line == deep_line),
        "{}",
        result.stdout
    );
}

#[cfg(unix)]
#[test]
fn codepoint_scan_does_not_follow_a_directory_symlink() {
    // SY-P80: the module doc states the walk follows no directory
    // symlink, and no pin staged a linked directory, so a walk
    // rewritten to judge directories by the followed path's type
    // would read and count a dash file standing outside the staged
    // tree and pass every pin. This pin links an outside directory
    // holding a dash file into the scan root beside a clean file
    // and holds both counts at zero, and the counted control drive
    // of the outside directory itself proves the dash stands there
    // to be counted by any walk that reaches it.
    let base = temp_dir("directory-symlink");
    let root = base.join("tree");
    let outside = base.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(root.join("clean.md"), "clean").unwrap();
    std::fs::write(outside.join("note.md"), "a\u{2014}b").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
    let result = scan_tree(&root);
    assert_eq!(result.status, 0, "{}", result.stdout);
    assert!(result.stdout.contains("em dash U+2014 count 0"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
    let control_result = scan_tree(&outside);
    assert_eq!(control_result.status, 1, "{}", control_result.stdout);
    assert!(control_result.stdout.contains("em dash U+2014 count 1"));
}

#[test]
fn codepoint_scan_skips_a_dash_under_every_binary_suffix() {
    // SY-P79: the binary suffix list stands guarded at one of its
    // thirteen names, the uppercase form of png in the pin above,
    // and the other twelve stood in no staged tree, so a wrong
    // form of the list that dropped or misspelled any of them
    // scanned the file staged under it and passed every pin. This
    // pin stages a dash under each of the thirteen in lowercase
    // form, the list's own form, and the counted control under a
    // suffix the list does not name proves the same dash counts
    // where no suffix shields it, so the pin fails for a real
    // reason on each name it stages.
    let dir = temp_dir("binary-suffixes");
    for suffix in [
        "png", "jpg", "jpeg", "gif", "ico", "webp", "pdf", "zip", "gz", "tar", "whl", "so", "dylib",
    ] {
        std::fs::write(dir.join(format!("dash.{suffix}")), "a\u{2014}b").unwrap();
    }
    let result = scan_tree(&dir);
    assert_eq!(result.status, 0, "{}", result.stdout);
    assert!(result.stdout.contains("em dash U+2014 count 0"));
    assert!(result.stdout.contains("en dash U+2013 count 0"));
    let control = temp_dir("binary-suffix-control");
    std::fs::write(control.join("dash.txt"), "a\u{2014}b").unwrap();
    let control_result = scan_tree(&control);
    assert_eq!(control_result.status, 1, "{}", control_result.stdout);
    assert!(control_result.stdout.contains("em dash U+2014 count 1"));
}

#[test]
fn codepoint_scan_reports_a_failed_output_write_at_exit_2() {
    use std::io::Write;
    use std::process::Stdio;
    // Recorded correction under SY-26 for macOS gate parity: remove
    // the Linux-only cfg gate so Linux and macOS run the exact same
    // test count, driving /dev/full where present (Linux ENOSPC) and
    // falling back to a closed pipe where /dev/full is absent (macOS
    // ENOENT or seatbelt EPERM).
    // SY-P33: the /dev/full staging is proven through the handle it
    // opens before the drive, in the form mayfly's MF-P1 repair
    // landed. A host whose /dev/full stands as a regular file takes
    // the probe write below, and on such a host the pin stands down
    // with the reason printed rather than failing at its exit
    // assertion over staging it never proved. On a host whose
    // /dev/full is the failing device the probe fails at the kernel
    // and nothing stands written, and the pin drives at full
    // strength exactly as before.
    let broken_stdout = match std::fs::OpenOptions::new().write(true).open("/dev/full") {
        Ok(mut full) => match full.write_all(b"probe") {
            Ok(()) => {
                eprintln!("/dev/full on this host takes a write, so it is not the failing device");
                return;
            }
            Err(_) => Stdio::from(full),
        },
        Err(exc)
            if exc.kind() == std::io::ErrorKind::NotFound
                || exc.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            Stdio::from(writer)
        }
        Err(exc) => panic!("unexpected /dev/full open failure: {exc}"),
    };
    let output = Command::new(env!("CARGO_BIN_EXE_codepoint_scan"))
        .arg(repo_root())
        .stdout(broken_stdout)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot write the scan output"), "{stderr}");
}

#[test]
fn codepoint_scan_reports_a_closed_pipe_output_write_at_exit_2() {
    use std::process::Stdio;
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = Command::new(env!("CARGO_BIN_EXE_codepoint_scan"))
        .arg(repo_root())
        .stdout(Stdio::from(writer))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot write the scan output"), "{stderr}");
}
