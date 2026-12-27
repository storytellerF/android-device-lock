use crate::{
    DEFAULT_LOCK,
    adb::{self, Device},
    lease::quote,
};
use anyhow::{Result, ensure};
use chrono::Utc;
use serde_json::{Value, json};

fn read_command(path: &str) -> String {
    let dir = quote(path);
    let file = quote(&format!("{path}/lock.json"));
    let parent = quote(
        path.rsplit_once('/')
            .map(|p| p.0)
            .filter(|s| !s.is_empty())
            .unwrap_or("/"),
    );
    format!(
        "if [ -d {dir} ]; then printf 'present\\n'; cat {file} 2>/dev/null; \
        elif [ -e {dir} ]; then printf 'invalid\\n'; \
        elif [ -d {parent} ] && [ -x {parent} ]; then printf 'absent\\n'; \
        else printf 'unknown\\n'; fi"
    )
}

// The panel deliberately has a narrower schema than the mutation controller.
// Only copy display fields; never expose tokens, full paths or raw ADB errors.
fn parse(output: &str, now: f64) -> Value {
    let (header, body) = output.split_once('\n').unwrap_or((output, ""));
    match header.trim() {
        "absent" => return json!({"state":"free","detail":"No lock directory at observation time"}),
        "present" => (),
        _ => {
            return json!({"state":"unknown","detail":"Lock path is inaccessible or has an unexpected type"});
        }
    }
    let data: Value = serde_json::from_str(body).unwrap_or_default();
    let Some(expiry) = data["expires_at_epoch"]
        .as_u64()
        .filter(|&v| v <= 253402300799)
    else {
        return json!({"state":"unknown","detail":"Lock exists but metadata is incomplete or unreadable; treat the device as occupied"});
    };
    let field = |key: &str, len| {
        data[key]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(len)
            .collect::<String>()
    };
    let project = data["project_dir"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect::<String>();
    json!({"state":if expiry as f64<=now {"expired"} else {"held"}, "expiresAt":expiry,
        "remainingSeconds":(expiry as f64 - now) as u64, "host":field("host",200), "pid":data["pid"].as_i64(),
        "task":field("test_name",300), "project":project,"acquiredAt":field("acquired_at_utc",80)})
}

async fn inspect(device: Device, command: &str) -> (Device, Result<String>) {
    let result = if device.connection == "device" {
        adb::text(Some(&device.serial), &["shell", command]).await
    } else {
        Err(anyhow::anyhow!(
            "Device is not online; lock ownership is unknown"
        ))
    };
    (device, result)
}

pub async fn snapshot() -> Result<Value> {
    let path = std::env::var("ANDROID_DEVICE_LOCK_PATH")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_LOCK.into());
    ensure!(
        path.starts_with('/') && !path.contains(['\r', '\n']) && path.chars().count() <= 1024,
        "ANDROID_DEVICE_LOCK_PATH must be an absolute Android path"
    );
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    let command = read_command(path);
    let mut warnings = vec![];
    let (adb, found) = adb::collect(&mut warnings, |d| inspect(d, &command)).await;
    // Sample the clock once after all probes, including slow/offline devices.
    let observed = Utc::now();
    let now = observed.timestamp_millis() as f64 / 1000.;
    let devices: Vec<_> = found
        .into_iter()
        .map(|(device, result)| {
            let mut item = json!(device);
            item["lock"] = match result {
                Ok(data) => parse(&data, now),
                Err(e) => json!({"state":"unavailable","detail":e.to_string()}),
            };
            item
        })
        .collect();
    Ok(
        json!({"observedAt":observed.to_rfc3339(),"adb":adb,"devices":devices,"lockPath":path,
        "warnings":warnings,"clockNote":"Lease expiry uses this host's clock. No waiting queue is recorded by the lock helper."}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_never_means_free() {
        assert_eq!(parse("absent\n", 100.)["state"], "free");
        for raw in [
            "present\n",
            "present\n{}",
            "present\nnot-json",
            "present\n[]",
            "unknown\n",
            "invalid\n",
            "present\n{\"expires_at_epoch\":true}",
        ] {
            assert_eq!(parse(raw, 100.)["state"], "unknown", "{raw}");
        }
    }

    #[test]
    fn remaining_time_is_measured_at_batch_completion() {
        let now = 120.;
        for (expiry, state, remaining) in
            [(105, "expired", 0), (120, "expired", 0), (130, "held", 10)]
        {
            let data = parse(&format!("present\n{{\"expires_at_epoch\":{expiry}}}"), now);
            assert_eq!(data["state"], state);
            assert_eq!(data["remainingSeconds"], remaining);
        }
    }

    #[test]
    fn quoted_remote_paths_are_read_literally() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("space '; printf injected; '");
        fs::create_dir(&path).unwrap();
        let file = path.join("lock.json");
        let raw = r#"{"expires_at_epoch":200}"#;
        fs::write(&file, raw).unwrap();
        let command = read_command(path.file_name().unwrap().to_str().unwrap());
        #[cfg(windows)]
        let mut shell = adb::git_bash().unwrap();
        #[cfg(not(windows))]
        let mut shell = std::process::Command::new("bash");
        let result = shell
            .args(["-c", &command])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(result.status.success());
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            format!("present\n{raw}")
        );
        assert_eq!(fs::read_to_string(file).unwrap(), raw);
    }
}
