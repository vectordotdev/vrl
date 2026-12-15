#![cfg(all(feature = "cli", feature = "stdlib"))]

mod common;

use common::run_vrl;

const BANNER_MARKER: &str = "VECTOR    REMAP    LANGUAGE";

fn run_vrl_repl(input: Option<&str>, args: &[&str]) -> String {
    let input = match input {
        Some(input) => format!("{input}\nexit\n"),
        None => "exit\n".to_owned(),
    };
    let output = run_vrl(args, &input);
    assert!(
        output.status.success(),
        "vrl exited with {}:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("vrl stdout should be UTF-8")
}

#[test]
// abs is just a random stdlib function
fn test_abs_works() {
    let stdout = run_vrl_repl(Some("abs(-1)"), &["-q"]);
    assert_eq!(stdout.replace("$ ", ""), "1\n\n");
}

#[test]
fn nan_arithmetic_error_can_be_coalesced() {
    let stdout = run_vrl_repl(
        Some(r#"(parse_float!("inf") + parse_float!("-inf")) ?? 0"#),
        &["-q"],
    );
    assert_eq!(stdout.replace("$ ", ""), "0\n\n");
}

#[test]
fn test_for_loop_works() {
    let stdout = run_vrl_repl(
        Some("sum = 0; for v in [1, 2, 3] { sum = sum + v }; sum"),
        &["-q"],
    );
    assert_eq!(stdout.replace("$ ", ""), "6\n\n");
}

#[test]
fn quiet_flags_control_the_startup_banner() {
    let cases: &[(&[&str], bool)] = &[(&[], true), (&["--quiet"], false), (&["-q"], false)];

    for &(args, show_banner) in cases {
        let stdout = run_vrl_repl(None, args);
        assert_eq!(
            stdout.contains(BANNER_MARKER),
            show_banner,
            "{args:?}: {stdout}"
        );
    }
}

#[test]
fn navigates_input_events_and_preserves_edits() {
    let stdout = run_vrl_repl(
        Some(".reviewed = true\nnext\nnext\nnext\nprev\nprev"),
        &["--quiet", "--input", "tests/data/cli/events.jsonl"],
    );

    assert_eq!(
        stdout,
        concat!(
            "true\n\n",
            "{ \"id\": 2 }\n\n",
            "null\n\n",
            "null\n\n",
            "{ \"id\": 2 }\n\n",
            "{ \"id\": 1, \"reviewed\": true }\n\n",
        )
    );
}

#[test]
fn keeps_session_variables_after_a_compile_error() {
    let stdout = run_vrl_repl(Some("count = 3\nmissing_variable\ncount"), &["--quiet"]);

    assert!(stdout.contains("undefined variable"), "{stdout}");
    assert!(stdout.ends_with("3\n\n"), "{stdout}");
}

#[test]
fn help_lists_commands_and_reports_unknown_documentation_topics() {
    let stdout = run_vrl_repl(
        Some(concat!(
            "help\n",
            "help functions\n",
            "help docs nonexistent_function\n",
            "help error unknown_code",
        )),
        &["--quiet"],
    );

    assert!(stdout.contains("VRL REPL commands:"), "{stdout}");
    assert!(
        stdout.split_whitespace().any(|word| word == "parse_json"),
        "{stdout}"
    );
    assert!(
        stdout.contains("function name nonexistent_function not recognized"),
        "{stdout}"
    );
    assert!(
        stdout.contains("error code unknown_code not recognized"),
        "{stdout}"
    );
}
