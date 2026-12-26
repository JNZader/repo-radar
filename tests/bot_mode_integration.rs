use std::io::Write;
use std::process::{Command, Stdio};

use tempfile::TempDir;

fn write_min_config(dir: &TempDir) -> std::path::PathBuf {
    let config = dir.path().join("config.toml");
    let data_dir = dir.path().join("data");
    let kb = dir.path().join("kb.sqlite");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(
        &config,
        format!(
            r#"
[general]
data_dir = "{}"
log_level = "info"

[filter]
min_stars = 0
exclude_forks = false
exclude_archived = false

[reporter]
output_dir = "{}"
format = "markdown"

[kb]
db_path = "{}"

[[own_projects]]
name = "biogas-platform"
description = "Biogas monitoring platform"
topics = ["iot", "biogas"]
languages = ["Python"]
url = "https://gitlab.com/example/biogas-platform"
weight = 1.2
"#,
            data_dir.display(),
            dir.path().join("output").display(),
            kb.display()
        ),
    )
    .unwrap();
    config
}

#[test]
fn scan_json_stdout_empty_payload_and_logs_on_stderr() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);

    let output = Command::new(env!("CARGO_BIN_EXE_repo-radar"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--only-new",
            "--min-score",
            "0.9",
            "--format",
            "json",
            "--stdout",
        ])
        .env_remove("REPO_RADAR_GITHUB_TOKEN")
        .env_remove("REPO_RADAR_GITHUB_USERNAME")
        .env("PATH", "/usr/local/cargo/bin:/usr/bin:/bin")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("stdout must be valid JSON ({e}): {stdout}");
    });
    assert_eq!(json["count"], 0);
    assert!(json["items"].as_array().unwrap().is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Scan complete") || stderr.contains("config loaded") || !stderr.is_empty(),
        "progress/logs should land on stderr, got: {stderr}"
    );
}

#[test]
fn ingest_pipeline_json_and_only_new_delta() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let input = tmp.path().join("urls.txt");
    std::fs::write(
        &input,
        "https://github.com/rust-lang/rust\nhttps://github.com/tokio-rs/tokio\n",
    )
    .unwrap();

    let first = Command::new(env!("CARGO_BIN_EXE_repo-radar"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "x-social",
            "--input",
            input.to_str().unwrap(),
            "--format",
            "json",
            "--stdout",
            "--only-new",
        ])
        .env_remove("REPO_RADAR_GITHUB_TOKEN")
        .env_remove("REPO_RADAR_GITHUB_USERNAME")
        .env("PATH", "/usr/local/cargo/bin:/usr/bin:/bin")
        .output()
        .unwrap();

    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&first.stdout).trim()).unwrap();
    assert!(
        json["count"].as_u64().unwrap() >= 1,
        "first ingest should yield items: {json}"
    );

    let second = Command::new(env!("CARGO_BIN_EXE_repo-radar"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "x-social",
            "--input",
            input.to_str().unwrap(),
            "--format",
            "json",
            "--stdout",
            "--only-new",
        ])
        .env_remove("REPO_RADAR_GITHUB_TOKEN")
        .env_remove("REPO_RADAR_GITHUB_USERNAME")
        .env("PATH", "/usr/local/cargo/bin:/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(second.status.success());
    let json2: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&second.stdout).trim()).unwrap();
    assert_eq!(json2["count"], 0);
    assert!(json2["items"].as_array().unwrap().is_empty());
}

#[test]
fn feedback_ignore_suppresses_later_ingest_output() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);

    let fb = Command::new(env!("CARGO_BIN_EXE_repo-radar"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "feedback",
            "https://github.com/rust-lang/rust",
            "--ignore",
            "--note",
            "recurring noise",
        ])
        .output()
        .unwrap();
    assert!(
        fb.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fb.stderr)
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_repo-radar"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "manual",
            "--input",
            "-",
            "--format",
            "json",
            "--stdout",
        ])
        .env_remove("REPO_RADAR_GITHUB_TOKEN")
        .env_remove("REPO_RADAR_GITHUB_USERNAME")
        .env("PATH", "/usr/local/cargo/bin:/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"https://github.com/rust-lang/rust\nhttps://github.com/tokio-rs/tokio\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    let items = json["items"].as_array().unwrap();
    assert!(
        items.iter().all(|item| {
            item["analysis"]["candidate"]["repo_name"]
                .as_str()
                .unwrap_or("")
                != "rust"
        }),
        "ignored repo must be suppressed: {json}"
    );
}

#[test]
fn config_init_template_mentions_own_projects() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let output = Command::new(env!("CARGO_BIN_EXE_repo-radar"))
        .args(["--config", config.to_str().unwrap(), "config", "init"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let content = std::fs::read_to_string(&config).unwrap();
    assert!(content.contains("[[own_projects]]"));
    assert!(content.contains("huggingface"));
}
