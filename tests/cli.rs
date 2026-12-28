//! Runs the command line tool on the example.

use skrifa::{FontRef, MetadataProvider};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn iconc(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_iconc"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/example"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn builds_the_example() {
    for curves in ["builtin", "fontc"] {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(curves);
        let args = [
            "iconc_example.json",
            "--tt-curves",
            curves,
            "-o",
            dir.to_str().unwrap(),
        ];
        let output = iconc(&args);
        assert!(output.status.success(), "{output:?}");

        let path = dir.join("IconcExample[FILL].ttf");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{}\n", path.display())
        );
        let bytes = fs::read(path).unwrap();
        let font = FontRef::new(&bytes).unwrap();
        assert!(font.charmap().map('\u{E88A}').is_some());
        assert_eq!(font.axes().get(0).unwrap().tag().to_string(), "FILL");
    }
}

#[test]
fn lists_targets() {
    let output = iconc(&["iconc_example.json", "--list"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"iconc-example -> IconcExample[FILL].ttf\n");
}

#[test]
fn reports_errors() {
    let output = iconc(&["missing.json"]);
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.starts_with("error: missing.json: "), "{message}");
}

#[test]
fn accepts_and_validates_parallel_fonts() {
    let bad = iconc(&["iconc_example.json", "--parallel-fonts", "0"]);
    assert!(!bad.status.success());
    let stderr = String::from_utf8(bad.stderr).unwrap();
    assert!(stderr.contains("must be at least 1"), "{stderr}");

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("parallel-1");
    let ok = iconc(&[
        "iconc_example.json",
        "--parallel-fonts",
        "1",
        "-o",
        dir.to_str().unwrap(),
    ]);
    assert!(ok.status.success(), "{ok:?}");
}
