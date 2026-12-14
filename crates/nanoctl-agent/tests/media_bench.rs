#![cfg(feature = "media")]

use std::process::Command;

#[test]
fn small_fixed_run_reports_bitrate_for_one_second_of_video() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("clip.h264");
    let output = Command::new(env!("CARGO_BIN_EXE_nanoctl"))
        .arg("--config")
        .arg(dir.path().join("agent.toml"))
        .args(["media-bench", "--encoder", "software", "--json"])
        .args([
            "--width", "128", "--height", "96", "--fps", "30", "--frames", "30",
        ])
        .arg("--bitstream-out")
        .arg(&stream)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["generated_frames"], 30);
    let bytes = stream.metadata().unwrap().len();
    assert!(bytes > 0);
    assert_eq!(report["encoded_bytes"], bytes);
    let kbps = report["average_bitrate_kbps"].as_f64().unwrap();
    assert!((kbps - bytes as f64 * 0.008).abs() < 1e-6);
}
