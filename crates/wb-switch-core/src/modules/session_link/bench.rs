//! 可控 B-15 基线：3 个 300 MB 成员，只测摘要扫描本身，不碰真实账号数据。

use std::io::Write;

use super::read_content_summary;
use crate::modules::session_link::ContentState;

#[test]
#[ignore = "写入约 900 MB 临时文件，手动运行"]
fn controlled_summary_scan_timing() {
    let base = std::env::temp_dir().join(format!("wb-b15-bench-{}", std::process::id()));
    std::fs::remove_dir_all(&base).ok();
    std::fs::create_dir_all(&base).expect("create bench dir");
    let members = 3usize;
    let target_bytes = 300u64 * 1024 * 1024;
    let filler = "x".repeat(1000);
    let mut paths = Vec::new();
    for index in 0..members {
        let session_id = format!("bench-member-{index}");
        let path = base.join(format!("{session_id}.jsonl"));
        let file = std::fs::File::create(&path).expect("create bench file");
        let mut writer = std::io::BufWriter::new(file);
        let line = format!(
            "{{\"type\":\"message\",\"sessionId\":\"{session_id}\",\"text\":\"{filler}\"}}\n"
        );
        let mut written = 0u64;
        while written < target_bytes {
            writer.write_all(line.as_bytes()).expect("write bench line");
            written += line.len() as u64;
        }
        writer.flush().expect("flush bench file");
        paths.push((session_id, path));
    }

    let total_started = std::time::Instant::now();
    for (session_id, path) in &paths {
        let started = std::time::Instant::now();
        let state = read_content_summary(path, session_id);
        let elapsed = started.elapsed();
        match state {
            ContentState::Ready(snapshot) => println!(
                "controlled summary: {} {:.1} MB records={} elapsed={:?}",
                session_id,
                std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) as f64 / 1024.0 / 1024.0,
                snapshot.normalized.record_count,
                elapsed
            ),
            ContentState::Unavailable(reason) => {
                println!(
                    "controlled summary: {session_id} unavailable={reason} elapsed={elapsed:?}"
                )
            }
            ContentState::Missing => println!("controlled summary: {session_id} missing"),
        }
    }
    println!(
        "controlled summary total: {} members elapsed={:?}",
        paths.len(),
        total_started.elapsed()
    );
    std::fs::remove_dir_all(&base).ok();
}
