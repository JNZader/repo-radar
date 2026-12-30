use std::io::Write;
use std::process::{Command, Stdio};

use tempfile::TempDir;

fn isolated_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_repo-radar"));
    cmd.env_remove("REPO_RADAR_GITHUB_TOKEN")
        .env_remove("REPO_RADAR_GITHUB_USERNAME")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/tmp/repo-radar-test-home");
    cmd
}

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

    let output = isolated_cmd()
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
        stderr.contains("Scan complete"),
        "progress/logs should land on stderr, got: {stderr}"
    );
    assert!(
        !stdout.contains("Scan complete"),
        "stdout must stay machine-readable JSON: {stdout}"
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

    let first = isolated_cmd()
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

    let second = isolated_cmd()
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

    let fb = isolated_cmd()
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

    let mut child = isolated_cmd()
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
        items.iter().any(|item| {
            item["analysis"]["candidate"]["repo_name"]
                .as_str()
                .unwrap_or("")
                == "tokio"
        }),
        "non-ignored repo must remain: {json}"
    );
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
    let output = isolated_cmd()
        .args(["--config", config.to_str().unwrap(), "config", "init"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let content = std::fs::read_to_string(&config).unwrap();
    assert!(content.contains("[[own_projects]]"));
    assert!(content.contains("huggingface"));
}

#[test]
fn scan_stdout_missing_config_exits_nonzero() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("missing.toml");
    let output = isolated_cmd()
        .args([
            "--config",
            missing.to_str().unwrap(),
            "scan",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty()
            || serde_json::from_slice::<serde_json::Value>(&output.stdout).is_err()
    );
}

#[test]
fn ingest_default_stdout_is_json_without_tracing() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let input = tmp.path().join("urls.txt");
    std::fs::write(&input, "https://github.com/rust-lang/rust\n").unwrap();
    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "x-social",
            "--input",
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert!(!json["items"].as_array().unwrap().is_empty());
}

#[test]
fn scan_accumulate_stdout_keeps_json_clean() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--accumulate",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout must be JSON ({e}): {stdout}"));
    assert!(json["items"].is_array());
    assert!(!stdout.contains("KB accumulation"));
}

#[test]
fn scan_dry_run_stdout_json_has_no_ansi() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--dry-run",
            "--stdout",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains('\u{1b}'),
        "dry-run JSON stdout must not contain ANSI codes: {stdout:?}"
    );
    let json: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout must be valid JSON ({e}): {stdout}"));
    assert_eq!(json["dry_run"], true);
    assert!(json["config"].is_object());
}

#[test]
fn ingest_json_array_skips_invalid_items_and_keeps_valid() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let input = tmp.path().join("items.json");
    std::fs::write(
        &input,
        r#"[
            {"title":"missing url"},
            {"url":"not-a-url"},
            {"url":"https://github.com/tokio-rs/tokio","title":"Tokio"}
        ]"#,
    )
    .unwrap();

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "manual",
            "--input",
            input.to_str().unwrap(),
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("missing url") || stderr.contains("invalid url"),
        "invalid JSON items must warn on stderr: {stderr}"
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(json["count"], 1);
    assert_eq!(
        json["items"][0]["analysis"]["candidate"]["repo_name"],
        "tokio"
    );
}

#[test]
fn feedback_ignore_is_case_insensitive_for_huggingface_urls() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);

    let fb = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "feedback",
            "https://huggingface.co/datasets/openai/gsm8k",
            "--ignore",
        ])
        .output()
        .unwrap();
    assert!(
        fb.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fb.stderr)
    );

    let input = tmp.path().join("hf.txt");
    std::fs::write(
        &input,
        "https://huggingface.co/datasets/OpenAI/gsm8k\nhttps://huggingface.co/datasets/squad\n",
    )
    .unwrap();

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "huggingface",
            "--input",
            input.to_str().unwrap(),
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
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
            let url = item["analysis"]["candidate"]["entry"]["repo_url"]
                .as_str()
                .unwrap_or("");
            !url.to_ascii_lowercase().contains("gsm8k")
        }),
        "ignored HF dataset must be suppressed across casing: {json}"
    );
    assert!(
        items.iter().any(|item| {
            item["analysis"]["candidate"]["entry"]["repo_url"]
                .as_str()
                .unwrap_or("")
                .contains("squad")
        }),
        "non-ignored HF dataset must remain: {json}"
    );
}

#[test]
fn scan_accumulate_persists_when_repoforge_missing() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--accumulate",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let warn_count = stderr.matches("repoforge").count();
    assert!(
        warn_count <= 2,
        "missing repoforge should not spam per-repo errors, got {warn_count} mentions: {stderr}"
    );
}

#[test]
fn ingest_max_per_repo_prevents_release_tags_from_filling_top() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let input = tmp.path().join("releases.txt");
    std::fs::write(
        &input,
        "\
https://github.com/astral-sh/uv/releases/tag/0.13.12
https://github.com/astral-sh/uv/releases/tag/0.13.16
https://github.com/astral-sh/uv/releases/tag/0.13.14
https://github.com/tokio-rs/tokio
https://github.com/rust-lang/rust
",
    )
    .unwrap();

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "github-releases",
            "--input",
            input.to_str().unwrap(),
            "--max-per-repo",
            "1",
            "--top",
            "5",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    let items = json["items"].as_array().unwrap();
    let uv_count = items
        .iter()
        .filter(|item| {
            item["analysis"]["candidate"]["entry"]["repo_url"]
                .as_str()
                .unwrap_or("")
                .contains("/astral-sh/uv")
        })
        .count();
    assert_eq!(
        uv_count, 1,
        "multiple uv release tags must not fill --top: {json}"
    );
    assert!(
        items.iter().any(|item| {
            item["analysis"]["candidate"]["repo_name"]
                .as_str()
                .unwrap_or("")
                == "tokio"
        }),
        "other repos must still appear: {json}"
    );
}

#[test]
fn ingest_max_per_source_caps_single_source_top_output() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let input = tmp.path().join("urls.txt");
    std::fs::write(
        &input,
        "\
https://github.com/rust-lang/rust
https://github.com/tokio-rs/tokio
https://github.com/serde-rs/serde
https://github.com/clap-rs/clap
",
    )
    .unwrap();

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "huggingface-models",
            "--input",
            input.to_str().unwrap(),
            "--max-per-source",
            "2",
            "--top",
            "5",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(
        json["count"], 2,
        "a single high-volume source must not fill --top 5 when --max-per-source 2: {json}"
    );
}

#[test]
fn release_tag_only_new_keeps_later_tags() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let first_input = tmp.path().join("v1.txt");
    std::fs::write(
        &first_input,
        "https://github.com/owner/repo/releases/tag/v1.0.0\n",
    )
    .unwrap();

    let first = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "github-releases",
            "--input",
            first_input.to_str().unwrap(),
            "--only-new",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&first.stdout).trim()).unwrap();
    assert_eq!(json["count"], 1, "first release must be emitted: {json}");
    assert!(
        json["items"][0]["analysis"]["candidate"]["entry"]["repo_url"]
            .as_str()
            .unwrap_or("")
            .contains("/releases/tag/v1.0.0"),
        "release tag must be preserved in output: {json}"
    );

    let repeat = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "github-releases",
            "--input",
            first_input.to_str().unwrap(),
            "--only-new",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(repeat.status.success());
    let json_repeat: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&repeat.stdout).trim()).unwrap();
    assert_eq!(
        json_repeat["count"], 0,
        "re-running the same release tag must be suppressed: {json_repeat}"
    );

    let second_input = tmp.path().join("v1.1.txt");
    std::fs::write(
        &second_input,
        "https://github.com/owner/repo/releases/tag/v1.1.0\n",
    )
    .unwrap();
    let second = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "github-releases",
            "--input",
            second_input.to_str().unwrap(),
            "--only-new",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let json_second: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&second.stdout).trim()).unwrap();
    assert_eq!(
        json_second["count"], 1,
        "a newer release of the same repo must still come through: {json_second}"
    );
    assert!(
        json_second["items"][0]["analysis"]["candidate"]["entry"]["repo_url"]
            .as_str()
            .unwrap_or("")
            .contains("/releases/tag/v1.1.0"),
        "newer release tag must be preserved: {json_second}"
    );
}

#[test]
fn skipped_diversity_items_are_not_marked_seen() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let input = tmp.path().join("releases.txt");
    std::fs::write(
        &input,
        "\
https://github.com/owner/repo/releases/tag/v1.0.0
https://github.com/owner/repo/releases/tag/v1.1.0
",
    )
    .unwrap();

    let first = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "github-releases",
            "--input",
            input.to_str().unwrap(),
            "--only-new",
            "--max-per-repo",
            "1",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&first.stdout).trim()).unwrap();
    assert_eq!(json["count"], 1, "cap must emit only one release: {json}");

    let second = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "github-releases",
            "--input",
            input.to_str().unwrap(),
            "--only-new",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let json_second: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&second.stdout).trim()).unwrap();
    assert_eq!(
        json_second["count"], 1,
        "the release skipped only by --max-per-repo must remain unseen: {json_second}"
    );
}

#[test]
fn feedback_ignore_base_repo_suppresses_release_urls() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);

    let fb = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "feedback",
            "https://github.com/owner/repo",
            "--ignore",
        ])
        .output()
        .unwrap();
    assert!(
        fb.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fb.stderr)
    );

    let input = tmp.path().join("releases.txt");
    std::fs::write(
        &input,
        "\
https://github.com/owner/repo/releases/tag/v1.1.0
https://github.com/tokio-rs/tokio
",
    )
    .unwrap();

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "github-releases",
            "--input",
            input.to_str().unwrap(),
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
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
            !item["analysis"]["candidate"]["entry"]["repo_url"]
                .as_str()
                .unwrap_or("")
                .contains("/owner/repo")
        }),
        "repo-level ignore must suppress release URLs: {json}"
    );
    assert!(
        items.iter().any(|item| {
            item["analysis"]["candidate"]["repo_name"]
                .as_str()
                .unwrap_or("")
                == "tokio"
        }),
        "non-ignored repo must remain: {json}"
    );
}

#[test]
fn feedback_rejects_invalid_url() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "feedback",
            "not-a-url",
            "--ignore",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

fn write_sources_config(dir: &TempDir, sources_toml: &str) -> std::path::PathBuf {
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

{sources_toml}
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
fn scan_all_sources_fail_exits_nonzero_and_keeps_stdout_clean() {
    let tmp = TempDir::new().unwrap();
    let config = write_sources_config(
        &tmp,
        r#"
[[sources]]
type = "rss"
url = "http://127.0.0.1:1/a.xml"
name = "broken-a"

[[sources]]
type = "rss"
url = "http://127.0.0.1:1/b.xml"
name = "broken-b"
"#,
    );

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "total source outage must be distinguishable from an empty delta"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty()
            || serde_json::from_str::<serde_json::Value>(stdout.trim())
                .ok()
                .and_then(|v| v.get("items").cloned())
                .is_none(),
        "stdout must stay clean on total outage, got: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("all enabled sources failed") || stderr.contains("source stage failed"),
        "stderr must explain the outage: {stderr}"
    );

    let results_dir = tmp.path().join("data").join("results");
    let saved: Vec<_> = std::fs::read_dir(&results_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(
        saved.len(),
        1,
        "failed scans must still persist a results file"
    );
    let payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(saved[0].path()).unwrap()).unwrap();
    assert!(
        payload["sources_failed"]
            .as_array()
            .is_some_and(|failed| !failed.is_empty()),
        "persisted failure history missing: {payload}"
    );
    assert!(
        payload["sources_ok"]
            .as_array()
            .is_some_and(|ok| ok.is_empty()),
        "failed sources must not be listed as ok: {payload}"
    );
}

#[test]
fn scan_single_rss_failure_records_sources_failed_not_ok() {
    let tmp = TempDir::new().unwrap();
    let config = write_sources_config(
        &tmp,
        r#"
[[sources]]
type = "rss"
url = "http://127.0.0.1:1/only.xml"
name = "only-feed"
"#,
    );

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());

    let results_dir = tmp.path().join("data").join("results");
    let saved: Vec<_> = std::fs::read_dir(&results_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(saved.len(), 1);
    let payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(saved[0].path()).unwrap()).unwrap();
    assert!(
        payload["sources_ok"]
            .as_array()
            .is_some_and(|ok| ok.is_empty()),
        "single failed rss must not be sources_ok: {payload}"
    );
    let failed = payload["sources_failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1, "{payload}");
    assert_eq!(failed[0]["source"].as_str(), Some("rss"));
    assert!(failed[0]["kind"].as_str().is_some_and(|k| !k.is_empty()));
    assert!(failed[0]["error"].as_str().is_some_and(|e| !e.is_empty()));
}

#[test]
fn report_skips_latest_scan_when_every_source_failed() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let results_dir = tmp.path().join("data").join("results");
    std::fs::create_dir_all(&results_dir).unwrap();

    let success = serde_json::json!({
        "meta": {
            "id": "good-scan",
            "scanned_at": "2026-12-30T10:00:00Z",
            "result_count": 1
        },
        "results": [{
            "analysis": {
                "candidate": {
                    "entry": {
                        "title": "kept-repo",
                        "repo_url": "https://github.com/owner/kept-repo",
                        "description": "kept",
                        "published": null,
                        "source_name": "rss"
                    },
                    "stars": 10,
                    "language": "Rust",
                    "topics": [],
                    "fork": false,
                    "archived": false,
                    "owner": "owner",
                    "repo_name": "kept-repo",
                    "category": "Other",
                    "semantic_score": 0.0,
                    "pushed_at": null
                },
                "summary": "kept",
                "key_features": [],
                "tech_stack": [],
                "relevance_score": 0.5
            },
            "matched_repos": [],
            "ideas": [],
            "overall_relevance": 0.5
        }],
        "sources_ok": ["rss"],
        "sources_failed": []
    });
    let failed = serde_json::json!({
        "meta": {
            "id": "failed-scan",
            "scanned_at": "2026-12-30T11:00:00Z",
            "result_count": 0
        },
        "results": [],
        "sources_ok": [],
        "sources_failed": [{
            "source": "rss",
            "error": "failed to fetch feed",
            "kind": "fetch_failed",
            "timestamp": "2026-12-30T11:00:00Z"
        }]
    });
    std::fs::write(
        results_dir.join("good-scan.json"),
        serde_json::to_vec_pretty(&success).unwrap(),
    )
    .unwrap();
    std::fs::write(
        results_dir.join("failed-scan.json"),
        serde_json::to_vec_pretty(&failed).unwrap(),
    )
    .unwrap();

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "report",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report_dir = tmp.path().join("output");
    let reports: Vec<_> = std::fs::read_dir(&report_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert!(!reports.is_empty(), "report should write a json file");
    let body = std::fs::read_to_string(reports[0].path()).unwrap();
    assert!(
        body.contains("kept-repo"),
        "report must use the last successful scan, got: {body}"
    );
    assert!(
        !body.contains("\"results\": []") || body.contains("kept-repo"),
        "report must not collapse to the failed empty scan: {body}"
    );
}

#[test]
fn scan_github_search_only_failure_persists_results_file() {
    let tmp = TempDir::new().unwrap();
    let config = write_sources_config(
        &tmp,
        r#"
[[sources]]
type = "github_search"
queries = ["topic:cli"]
"#,
    );

    let output = isolated_cmd()
        .env("GITHUB_TOKEN", "definitely-not-a-valid-github-token")
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "github_search auth failure must exit non-zero, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let results_dir = tmp.path().join("data").join("results");
    let saved: Vec<_> = std::fs::read_dir(&results_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(saved.len(), 1, "github_search failure must persist history");
    let payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(saved[0].path()).unwrap()).unwrap();
    let failed = payload["sources_failed"].as_array().unwrap();
    assert!(
        failed.iter().any(|item| {
            item["source"]
                .as_str()
                .is_some_and(|name| name.starts_with("github-search"))
        }),
        "expected github-search failure in {payload}"
    );
}

#[test]
fn scan_partial_source_failure_still_succeeds_with_status_metadata() {
    let tmp = TempDir::new().unwrap();
    let config = write_sources_config(
        &tmp,
        r#"
[[sources]]
type = "huggingface"
kinds = ["models"]
limit = 3

[[sources]]
type = "rss"
url = "http://127.0.0.1:1/dead.xml"
name = "dead-feed"
"#,
    );

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert!(
        json["sources_ok"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("huggingface")),
        "successful sources must be listed: {json}"
    );
    assert!(
        json["sources_failed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["source"].as_str() == Some("rss")),
        "failed sources must be listed: {json}"
    );
}

#[test]
fn ingest_no_mark_seen_then_mark_seen_controls_only_new_delta() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let input = tmp.path().join("urls.txt");
    std::fs::write(&input, "https://github.com/tokio-rs/tokio\n").unwrap();

    let first = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "manual",
            "--input",
            input.to_str().unwrap(),
            "--only-new",
            "--no-mark-seen",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&first.stdout).trim()).unwrap();
    assert_eq!(json["count"], 1, "first emit must succeed: {json}");

    let second = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "manual",
            "--input",
            input.to_str().unwrap(),
            "--only-new",
            "--no-mark-seen",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(second.status.success());
    let json_second: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&second.stdout).trim()).unwrap();
    assert_eq!(
        json_second["count"], 1,
        "--no-mark-seen must leave the URL unseen: {json_second}"
    );

    let marked = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "mark-seen",
            "https://github.com/tokio-rs/tokio",
        ])
        .output()
        .unwrap();
    assert!(
        marked.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&marked.stderr)
    );

    let third = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "manual",
            "--input",
            input.to_str().unwrap(),
            "--only-new",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(third.status.success());
    let json_third: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&third.stdout).trim()).unwrap();
    assert_eq!(
        json_third["count"], 0,
        "mark-seen must suppress the URL on the next --only-new run: {json_third}"
    );
}

#[test]
fn mark_seen_accepts_stdin_urls() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let mut child = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "mark-seen",
            "--input",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"https://github.com/rust-lang/rust\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let input = tmp.path().join("urls.txt");
    std::fs::write(&input, "https://github.com/rust-lang/rust\n").unwrap();
    let ingest = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "ingest",
            "--source",
            "manual",
            "--input",
            input.to_str().unwrap(),
            "--only-new",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(ingest.status.success());
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&ingest.stdout).trim()).unwrap();
    assert_eq!(json["count"], 0, "stdin mark-seen must persist: {json}");
}

#[test]
fn concurrent_ingest_mark_seen_does_not_lose_urls() {
    let tmp = TempDir::new().unwrap();
    let config = write_min_config(&tmp);
    let config_a = config.clone();
    let config_b = config.clone();

    let a = std::thread::spawn(move || {
        isolated_cmd()
            .args([
                "--config",
                config_a.to_str().unwrap(),
                "mark-seen",
                "https://github.com/owner/alpha",
            ])
            .output()
            .unwrap()
    });
    let b = std::thread::spawn(move || {
        isolated_cmd()
            .args([
                "--config",
                config_b.to_str().unwrap(),
                "mark-seen",
                "https://github.com/owner/beta",
            ])
            .output()
            .unwrap()
    });
    let out_a = a.join().unwrap();
    let out_b = b.join().unwrap();
    assert!(
        out_a.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        out_b.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    let seen_path = tmp.path().join("data").join("seen.json");
    let content = std::fs::read_to_string(&seen_path).unwrap();
    assert!(
        content.contains("https://github.com/owner/alpha"),
        "alpha must survive concurrent mark-seen: {content}"
    );
    assert!(
        content.contains("https://github.com/owner/beta"),
        "beta must survive concurrent mark-seen: {content}"
    );
}

#[test]
fn scan_cross_source_duplicate_repo_appears_once() {
    let tmp = TempDir::new().unwrap();
    let config = write_sources_config(
        &tmp,
        r#"
[[sources]]
type = "huggingface"
kinds = ["models"]
limit = 3

[[sources]]
type = "huggingface"
kinds = ["models"]
limit = 3
"#,
    );

    let output = isolated_cmd()
        .args([
            "--config",
            config.to_str().unwrap(),
            "scan",
            "--format",
            "json",
            "--stdout",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    let items = json["items"].as_array().unwrap();
    let mut urls: Vec<&str> = items
        .iter()
        .filter_map(|item| item["analysis"]["candidate"]["entry"]["repo_url"].as_str())
        .collect();
    urls.sort();
    let mut unique = urls.clone();
    unique.dedup();
    assert_eq!(
        urls.len(),
        unique.len(),
        "the same repo from two sources must not occupy two slots: {json}"
    );
    assert!(
        json["count"].as_u64().unwrap() >= 1,
        "deduped scan must still emit items: {json}"
    );
}
