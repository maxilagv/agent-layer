//! Process-level CLI behaviour that must never surface as a panic (exit 101).
use std::process::{Command, Stdio};

fn layeragent() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_layeragent"));
    let home = std::env::temp_dir().join("layeragent-cli-arguments-test");
    command
        .env("LAYERAGENT_HOME", home)
        .env_remove("RUST_BACKTRACE");
    command
}

#[cfg(unix)]
#[test]
fn non_utf8_arguments_are_usage_errors_not_panics() -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let invalid = std::ffi::OsStr::from_bytes(b"caf\xe9");
    for args in [
        vec![invalid],
        vec![std::ffi::OsStr::new("run"), invalid],
        vec![std::ffi::OsStr::new("__rea_inspect"), invalid],
    ] {
        let output = layeragent().args(&args).stdin(Stdio::null()).output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(101), "{args:?}: {stderr}");
        assert!(!output.status.success(), "{args:?}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    }
    Ok(())
}

#[test]
fn a_closed_stdout_ends_output_without_a_panic() -> std::io::Result<()> {
    for args in [vec!["completions", "bash"], vec!["--help"]] {
        let (reader, writer) = std::io::pipe()?;
        drop(reader);
        let output = layeragent()
            .args(&args)
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()?
            .wait_with_output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(101), "{args:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    }
    Ok(())
}
