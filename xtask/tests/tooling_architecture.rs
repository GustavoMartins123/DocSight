#[allow(dead_code)]
mod support;
use std::fs;
use std::process::Command;
use support::*;
use xtask::architecture::{audit, find_rust_comment_lines};

fn repository() -> TestResult<Fixture> {
    let fixture = Fixture::new()?;
    let status = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&fixture.root)
        .status()?;
    assert!(status.success());
    Ok(fixture)
}

#[test]
fn clean_rust_checkout_satisfies_the_architecture_gate() -> TestResult {
    let fixture = repository()?;
    fs::write(fixture.root.join("main.rs"), "fn main() {}\n")?;
    assert_eq!(audit(&fixture.root)?["rust_only"], true);
    Ok(())
}

#[test]
fn introduced_scripts_are_detected_even_before_staging() -> TestResult {
    for name in [
        "release.py",
        "other.PY",
        "bytecode.pyc",
        "fallback.pyw",
        "parallel.go",
        "parallel.ts",
        "parallel.js",
    ] {
        let fixture = repository()?;
        fs::write(fixture.root.join(name), b"forbidden implementation")?;
        let report = audit(&fixture.root)?;
        assert_eq!(report["rust_only"], false);
        assert!(
            report["violations"]
                .as_array()
                .ok_or("violations")?
                .iter()
                .any(|value| value == name)
        );
    }
    Ok(())
}

#[test]
fn interpreter_setup_in_ci_is_an_architecture_violation() -> TestResult {
    let fixture = repository()?;
    fs::create_dir_all(fixture.root.join(".github/workflows"))?;
    fs::write(
        fixture.root.join(".github/workflows/test.yml"),
        "steps:\n  - uses: actions/setup-python@v5\n",
    )?;
    assert_eq!(audit(&fixture.root)?["rust_only"], false);
    Ok(())
}

#[test]
fn operational_instructions_cannot_reintroduce_an_interpreter_dependency() -> TestResult {
    let fixture = repository()?;
    fs::write(
        fixture.root.join("README.md"),
        "Run python -m scripts.release\n",
    )?;
    assert_eq!(audit(&fixture.root)?["rust_only"], false);
    Ok(())
}

#[test]
fn validation_gate_does_not_create_new_files() -> TestResult {
    let fixture = repository()?;
    let before = fs::read_dir(&fixture.root)?.count();
    let one = audit(&fixture.root)?;
    assert_eq!(one, audit(&fixture.root)?);
    assert_eq!(before, fs::read_dir(&fixture.root)?.count());
    Ok(())
}

#[test]
fn rust_comment_scanner_rejects_all_comment_forms() -> TestResult {
    for (source, expected) in [
        ("// line\nfn main() {}\n", vec![1]),
        ("/// doc\nfn f() {}\n", vec![1]),
        ("//! inner\nfn f() {}\n", vec![1]),
        ("fn f() {} // trailing\n", vec![1]),
        ("/* block */\nfn f() {}\n", vec![1]),
        ("/** doc */\nfn f() {}\n", vec![1]),
        ("/*! inner */\nfn f() {}\n", vec![1]),
        (
            "fn f() {\n    let x = /* nested /* inner */ */ 1;\n}\n",
            vec![2],
        ),
        (
            "fn f() {\n    let s = \"escaped \\\\\"; // real\n}\n",
            vec![2],
        ),
        ("fn f() {\n    let s = r#\"ok\"#; // real\n}\n", vec![2]),
        ("fn f() {\n    let c = '\\''; // real\n}\n", vec![2]),
        (
            "fn f() {\n    let a = 1; // one\n    let b = 2;\n    /* two */\n}\n",
            vec![2, 4],
        ),
        ("fn f() {} // trailing eof", vec![1]),
    ] {
        assert_eq!(find_rust_comment_lines(source), expected, "{source:?}");
    }
    let fixture = repository()?;
    fs::write(fixture.root.join("commented.rs"), "fn f() {}\n// bad\n")?;
    let report = audit(&fixture.root)?;
    assert_eq!(report["rust_only"], false);
    assert!(
        report["violations"]
            .as_array()
            .ok_or("violations")?
            .iter()
            .any(|value| value == "commented.rs:2 (contains Rust comment)")
    );
    Ok(())
}

#[test]
fn rust_comment_scanner_ignores_strings_chars_and_lifetimes() -> TestResult {
    let source = concat!(
        "fn sample<'a, 'b>(left: &'a str, right: &'b str) -> &'a str {\n",
        "    let _url = \"https://example.com/a//b /* not */\";\n",
        "    let _bytes = b\"http://example.com\";\n",
        "    let _cstr = c\"http://example.com\";\n",
        "    let _raw = r\"http://raw/*not*/\";\n",
        "    let _raw_h = r#\"<x xmlns=\"http://schemas.example/v1\"/> // not /* comment */\"#;\n",
        "    let _braw = br##\"http://x \"# not end\"##;\n",
        "    let _craw = cr#\"/* ok */ // ok\"#;\n",
        "    let _esc = \"quote \\\" // still string\";\n",
        "    let _slash = '/';\n",
        "    let _quote = '\"';\n",
        "    let _bslash = '\\'';\n",
        "    let _backslash = '\\\\';\n",
        "    let _bs = b'/';\n",
        "    let _bq = b'\"';\n",
        "    let _u = 'é';\n",
        "    let _hex = '\\x2f';\n",
        "    let _uni = '\\u{2f}';\n",
        "    let _ = right;\n",
        "    let _ = r#\"ends with slash \\\"#;\n",
        "    let _ident = \"a\";\n",
        "    left\n",
        "}\n",
        "fn r#match() {}\n",
        "fn after_raw() {\n",
        "    let _ = format!(\"{}\", r#\"a\n// inside multiline raw\n/* block */\"#);\n",
        "    let _ = \"line1\n// inside multiline string\";\n",
        "}\n",
    );
    assert!(find_rust_comment_lines(source).is_empty());
    let fixture = repository()?;
    fs::write(fixture.root.join("clean.rs"), source)?;
    assert_eq!(audit(&fixture.root)?["rust_only"], true);
    Ok(())
}

#[test]
fn unstaged_deleted_tracked_files_do_not_break_the_audit() -> TestResult {
    let fixture = repository()?;
    let before = audit(&fixture.root)?["files_checked"]
        .as_u64()
        .ok_or("files_checked")?;
    let removed = fixture.root.join("removed.rs");
    fs::write(&removed, "fn removed() {}\n")?;
    let status = Command::new("git")
        .args(["add", "removed.rs"])
        .current_dir(&fixture.root)
        .status()?;
    assert!(status.success());
    fs::remove_file(&removed)?;
    let report = audit(&fixture.root)?;
    assert_eq!(report["rust_only"], true);
    assert_eq!(report["files_checked"], before);
    Ok(())
}
