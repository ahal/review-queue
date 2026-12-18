//! Platform differences in starting the commands rq runs for targets and `token_cmd`.

use std::process::Command;

/// A command running the configured command line `line` in the platform's shell.
#[cfg(unix)]
pub fn command_line(line: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", line]);
    cmd
}

#[cfg(windows)]
pub fn command_line(line: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("cmd");
    // `/S` strips exactly the outer quotes, so `line` reaches cmd as written.
    cmd.args(["/S", "/C"]).raw_arg(format!("\"{line}\""));
    cmd
}

/// Keeps a background child from receiving rq's Ctrl-C or dying with rq's terminal.
#[cfg(unix)]
pub fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(windows)]
pub fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(all(test, windows))]
mod tests {
    use super::command_line;

    #[test]
    fn expands_variables_and_keeps_quotes() {
        let out = command_line(r#"echo "%RQ_TEST%" "b""#)
            .env("RQ_TEST", "a & b")
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            r#""a & b" "b""#
        );
    }
}
