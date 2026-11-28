//! The app's one route to root on macOS: the `elevated-command` crate, which shows the system
//! administrator prompt (an AppleScript `do shell script … with administrator privileges`) under
//! the name "ScreenExtend" with the bundle's icon. Shared by the legacy audio driver installer and
//! the hosted network's DHCP setup so both prompts look the same.

use std::process::Command as StdCommand;

use elevated_command::Command as ElevatedCommand;

/// Why an elevated run did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevatedError {
    /// The prompt was dismissed, or the prompt machinery itself failed before running anything.
    Cancelled(String),
    /// The script ran as root and exited non-zero; this is its trimmed stderr.
    Failed(String),
}

/// Quote `s` as one POSIX shell word. Safe for any string without a NUL: inside single quotes
/// nothing is special except the closing quote, which is spliced in as `'\''`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Run `shell_cmd` through `/bin/sh -c` as root, behind one administrator prompt.
pub fn run_privileged(shell_cmd: &str) -> Result<(), ElevatedError> {
    // the crate writes `program args…` joined by spaces into a script, so the whole command has
    // to arrive as one already-quoted word
    let mut cmd = StdCommand::new("/bin/sh");
    cmd.arg("-c").arg(shell_quote(shell_cmd));

    let mut elevated = ElevatedCommand::new(cmd);
    elevated.name("ScreenExtend".to_string());
    if let Some(icon) = bundle_icon_bytes() {
        elevated.icon(icon);
    }

    match elevated.output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(ElevatedError::Failed(stderr.trim().to_string()))
        }
        Err(e) => Err(ElevatedError::Cancelled(e.to_string())),
    }
}

fn bundle_icon_bytes() -> Option<Vec<u8>> {
    let exe = std::env::current_exe().ok()?;
    let resources = exe.parent()?.parent()?.join("Resources");
    std::fs::read(resources.join("icon.icns")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_word_is_wrapped() {
        assert_eq!(shell_quote("ap1"), "'ap1'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn single_quotes_and_metacharacters_survive_a_real_shell() {
        let nasty = "it's $(rm -rf /) `x` \"y\" \\ \n; & | * ~";
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf '%s' {}", shell_quote(nasty)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), nasty);
    }

    #[test]
    fn quoting_twice_survives_two_shells() {
        // what `run_privileged` does to an already-quoted script: the outer `sh -c` must hand the
        // inner shell exactly the script that was written
        let inner = format!("printf '%s' {}", shell_quote("a'b c"));
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("/bin/sh -c {}", shell_quote(&inner)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "a'b c");
    }
}
