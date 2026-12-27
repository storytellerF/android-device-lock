//! Bounded, read-only ADB observations. Never include command output in diagnostics.
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    env,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::io::AsyncReadExt;

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DEVICES: usize = 64;

pub fn native_path(value: &str) -> Result<PathBuf> {
    #[cfg(windows)]
    if value.starts_with('/') {
        let result = Command::new("cygpath")
            .args(["-w", value])
            .output()
            .context("Cannot convert Android path to a native Windows path")?;
        ensure!(result.status.success(), "cygpath failed");
        return Ok(String::from_utf8(result.stdout)?.trim_end().into());
    }
    Ok(value.into())
}

#[cfg(windows)]
pub fn git_bash() -> Result<Command> {
    // A bare bash.exe can resolve to the WSL launcher before Git's PATH entry.
    Ok(Command::new(native_path("/usr/bin/bash.exe")?))
}

fn executable() -> Result<PathBuf> {
    if let Ok(path) = env::var("ANDROID_ADB_COMMAND")
        && !path.is_empty()
    {
        return native_path(&path);
    }
    let name = if cfg!(windows) { "adb.exe" } else { "adb" };
    if let Some(path) = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
    {
        return Ok(path);
    }
    let root = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .find_map(|k| env::var(k).ok().filter(|p| !p.is_empty()));
    let path = match root {
        Some(root) => native_path(&root)?,
        None => env::home_dir()
            .context("Home directory not found")?
            .join("android-sdk"),
    }
    .join("platform-tools")
    .join(name);
    ensure!(
        path.is_file(),
        "ADB is unavailable. Set ANDROID_HOME or ANDROID_ADB_COMMAND."
    );
    Ok(path)
}

pub fn valid_serial(serial: &str) -> bool {
    serial.len() <= 256
        && serial
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'[')
        && serial
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:[]%-".contains(&c))
}

pub async fn read(serial: Option<&str>, args: &[&str], limit: u64) -> Result<Vec<u8>> {
    let mut cmd = Command::new(executable()?);
    if let Some(s) = serial {
        ensure!(valid_serial(s), "Invalid ADB serial");
        cmd.args(["-s", s]);
    }
    cmd.args(args);
    tokio::time::timeout(TIMEOUT, capture(cmd, limit))
        .await
        .context("ADB probe timed out")?
}

async fn capture(mut cmd: Command, limit: u64) -> Result<Vec<u8>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .context("ADB could not be started")?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .context("ADB pipe missing")?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > limit {
        bail!("ADB response exceeds the size limit");
    }
    ensure!(
        child.wait().await?.success(),
        "ADB command failed; the device may be disconnected or unauthorized"
    );
    Ok(bytes)
}

pub async fn text(serial: Option<&str>, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&read(serial, args, 512 * 1024).await?).replace("\r\n", "\n"))
}

#[derive(Serialize, Debug)]
pub struct Device {
    pub serial: String,
    pub connection: String,
    pub model: String,
}

fn parse(output: &str, warnings: &mut Vec<String>) -> Vec<Device> {
    let mut result = vec![];
    for line in output.lines().map(str::trim) {
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        let [serial, state, attributes @ ..] = fields.as_slice() else {
            warnings.push("Skipped a malformed ADB device record".into());
            continue;
        };
        if !valid_serial(serial) {
            warnings.push("Skipped an ADB device record with an unsupported serial".into());
            continue;
        }
        let connection: &str = if *state == "no" && attributes.first() == Some(&"permissions") {
            "no permissions"
        } else {
            state
        };
        let model = attributes
            .iter()
            .find_map(|s| s.strip_prefix("model:"))
            .unwrap_or_default()
            .replace('_', " ");
        result.push(Device {
            serial: serial.to_string(),
            connection: connection.into(),
            model: model.chars().take(200).collect(),
        });
    }
    result
}

pub async fn devices(warnings: &mut Vec<String>) -> Result<Vec<Device>> {
    Ok(parse(&text(None, &["devices", "-l"]).await?, warnings))
}

pub async fn collect<T>(
    warnings: &mut Vec<String>,
    inspect: impl Fn(Device) -> T,
) -> (Value, Vec<T::Output>)
where
    T: Future,
{
    let mut found = match devices(warnings).await {
        Ok(list) => list,
        Err(error) => {
            return (
                json!({"state":"unavailable", "detail":error.to_string()}),
                vec![],
            );
        }
    };
    if found.len() > MAX_DEVICES {
        warnings.push(format!("Only the first {MAX_DEVICES} devices are shown"));
        found.truncate(MAX_DEVICES);
    }
    let items = stream::iter(found).map(inspect).buffered(8).collect().await;
    (
        json!({"state":"available","detail":"ADB device list received"}),
        items,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_rows_do_not_hide_valid_devices_or_leak_bad_serials() {
        let mut warnings = vec![];
        let found = parse(
            "List of devices attached\ninvalid-row\n???? no permissions\nemulator-5554 device model:Pixel_Test\n[::1]:5555 offline\n[fe80::1%eth0]:5555 no permissions\n",
            &mut warnings,
        );
        assert_eq!(warnings.len(), 2);
        assert!(!warnings.join("").contains("????"));
        assert_eq!(
            found.iter().map(|d| d.serial.as_str()).collect::<Vec<_>>(),
            ["emulator-5554", "[::1]:5555", "[fe80::1%eth0]:5555"]
        );
        assert_eq!(found[0].model, "Pixel Test");
        assert_eq!(found[2].connection, "no permissions");
    }
}
