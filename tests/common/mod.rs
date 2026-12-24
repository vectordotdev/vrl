use std::io::Write;
use std::process::{Command, Output, Stdio};

pub fn run_vrl(args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vrl"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        // Rustyline prints prompts for unsupported terminals such as TERM=dumb,
        // even when stdin is a pipe.
        .env_remove("TERM")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn vrl");

    child
        .stdin
        .take()
        .expect("failed to open vrl stdin")
        .write_all(input.as_bytes())
        .expect("failed to write vrl input");

    child.wait_with_output().expect("failed to wait for vrl")
}
