use super::{Failure::*, Result};
use crate::cancel;
use std::{
    env,
    path::PathBuf,
    process::{Command, Stdio},
};

pub(super) struct Reply {
    pub success: bool,
    pub text: String,
}

pub(super) trait Device {
    fn invoke(&self, args: &[&str]) -> Result<Reply>;
    fn shell(&self, command: &str) -> Result<Reply> {
        self.invoke(&["shell", command])
    }
    fn now(&self) -> u64 {
        chrono::Utc::now().timestamp() as u64
    }
    fn check_cancel(&self) -> Result<()> {
        match cancel::exit_code() {
            Some(code) => Err(Cancelled(code)),
            None => Ok(()),
        }
    }
}

pub(super) struct Adb {
    executable: PathBuf,
    serial: String,
}

impl Adb {
    pub fn new(serial: &str) -> Result<Self> {
        let path = env::var_os("PATH").unwrap_or_default();
        let executable = env::split_paths(&path)
            .flat_map(|dir| {
                let mut names = vec![dir.join("adb")];
                if cfg!(windows) {
                    names.push(dir.join("adb.exe"));
                }
                names
            })
            .find(|path| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if !path
                        .metadata()
                        .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                    {
                        return false;
                    }
                }
                path.is_file()
            })
            .ok_or_else(|| Fatal("Failed to start ADB: add adb to PATH".into()))?;
        Ok(Self {
            executable,
            serial: serial.into(),
        })
    }

    fn command(&self) -> Result<Command> {
        #[cfg(windows)]
        if self.executable.extension().is_none() {
            let mut cmd = crate::adb::git_bash()
                .map_err(|e| Fatal(format!("Cannot locate Git Bash for the ADB script: {e}")))?;
            cmd.args(["-c", r#"exec "$@""#, "adb"])
                .arg(&self.executable);
            return Ok(cmd);
        }
        Ok(Command::new(&self.executable))
    }
}

impl Device for Adb {
    fn invoke(&self, args: &[&str]) -> Result<Reply> {
        let mut cmd = self.command()?;
        if !self.serial.is_empty() {
            cmd.args(["-s", &self.serial]);
        }
        let output = cmd
            .args(args)
            .env("MSYS_NO_PATHCONV", "1")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|_| Fatal(format!("Failed to start ADB {}", args[0])))?;
        Ok(Reply {
            success: output.status.success(),
            text: String::from_utf8(output.stdout)
                .map_err(|_| Failed("ADB returned invalid UTF-8".into()))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_shebang_preserves_literal_and_empty_arguments() {
        let dir = tempfile::Builder::new()
            .prefix("lease script ")
            .tempdir()
            .unwrap();
        let executable = dir.path().join("adb");
        std::fs::write(
            &executable,
            r#"#!/usr/bin/env bash
[[ $# == 2 && "$1" == 'space quote " $value' && -z "$2" ]] || exit 1
exit 17
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let adb = Adb {
            executable,
            serial: String::new(),
        };
        let mut cmd = adb.command().unwrap();
        #[cfg(windows)]
        assert!(std::path::Path::new(cmd.get_program()).is_absolute());
        let status = cmd.args(["space quote \" $value", ""]).status().unwrap();
        assert_eq!(status.code(), Some(17));
    }
}
