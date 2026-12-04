#![cfg(all(feature = "cli", feature = "stdlib"))]

mod common;

use std::process::Output;

use common::run_vrl;

#[track_caller]
fn assert_success(output: &Output, stdout: &str, stderr_message: Option<&str>) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "vrl exited with {}:\n{stderr}",
        output.status
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), stdout);

    match stderr_message {
        Some(message) => assert!(stderr.contains(message), "{stderr}"),
        None => assert!(stderr.is_empty(), "{stderr}"),
    }
}

#[test]
fn prints_the_result_for_each_json_line_from_stdin() {
    let input = concat!(
        "{\"payload\":[null,true,2,-3,1.25,\"ready\"]}\n",
        "{\"payload\":{\"status\":\"done\"}}\n",
    );

    let output = run_vrl(&[".payload"], input);

    assert_success(
        &output,
        "[null, true, 2, -3, 1.25, \"ready\"]\n{ \"status\": \"done\" }\n",
        None,
    );
}

#[test]
fn runs_a_program_from_a_file_and_prints_the_modified_events() {
    let output = run_vrl(
        &[
            "--program",
            "tests/data/cli/mark_processed.txt",
            "--input",
            "tests/data/cli/events.jsonl",
            "--print-object",
        ],
        "",
    );

    assert_success(
        &output,
        "{ \"id\": 1, \"processed\": true }\n{ \"id\": 2, \"processed\": true }\n",
        None,
    );
}

#[test]
fn runs_against_an_empty_object_when_stdin_is_empty() {
    let output = run_vrl(&["."], "");

    assert_success(&output, "{  }\n", None);
}

#[test]
fn interprets_a_timestamp_in_the_requested_timezone() {
    let program = r#"parse_timestamp!("2026-01-15 12:00:00", format: "%Y-%m-%d %H:%M:%S")"#;
    let output = run_vrl(&["--timezone", "Asia/Kolkata", program], "");

    assert_success(&output, "t'2026-01-15T06:30:00Z'\n", None);
}

#[test]
fn reports_fatal_batch_errors() {
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["--timezone", "Not/A_Real_Zone", "."],
            "",
            "unable to parse timezone: Not/A_Real_Zone",
        ),
        (&["."], "{\n", "input error:"),
        (
            &["--program", "tests/data/cli/does-not-exist.vrl"],
            "",
            "io error:",
        ),
        (&["missing_variable"], "", "undefined variable"),
    ];

    for &(args, input, expected_error) in cases {
        let output = run_vrl(args, input);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(exitcode::SOFTWARE),
            "{args:?}: {stderr}"
        );
        assert!(
            output.stdout.is_empty(),
            "{args:?}: stdout was {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains(expected_error),
            "{args:?}: expected {expected_error:?} in {stderr:?}"
        );
    }
}

#[test]
fn prints_compiler_warnings_only_when_requested() {
    let program = "unused = 1; true";

    let output = run_vrl(&[program], "");
    assert_success(&output, "true\n", None);

    let output = run_vrl(&["--print-warnings", program], "");
    assert_success(&output, "true\n", Some("unused variable"));
}

#[test]
fn reports_an_event_error_and_continues_with_the_next_event() {
    let input = "{\"count\":false}\n{\"count\":5}\n";
    let output = run_vrl(&["int!(.count)"], input);

    assert_success(&output, "5\n", Some("expected integer, got boolean"));
}
