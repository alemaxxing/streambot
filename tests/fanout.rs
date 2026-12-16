mod common;
use common::*;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn relays_ffmpeg_publish_to_a_local_sink() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("relay");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("sink.flv"));

    let ingest = free_port();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "30");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[sink_url]);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "10");

    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nsink:\n{}",
        bot.stderr(),
        publisher.stderr(),
        sink.stderr()
    );
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(sink_status.success(), "ffmpeg sink failed\n{context}");
    assert_playable(&dir.join("sink.flv"), &context);
}

#[test]
fn a_fast_publisher_is_not_forwarded_faster_than_realtime() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("pace");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("pace.flv"));

    let ingest = free_port();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let mut sink = spawn_listening_sink(&dir, "pace.flv", &sink_url, "30");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[sink_url]);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_fast_publisher(&dir, &publish_url, "8");

    let started = Instant::now();
    wait_len(&dir.join("pace.flv"), 8_000, Duration::from_secs(10));
    let mut pts = 0.0;
    let mut wall = 0.0;
    let ahead = wait_until(
        || {
            pts = last_video_pts(&dir.join("pace.flv"));
            wall = started.elapsed().as_secs_f64();
            pts > wall * 1.05 + 0.4
        },
        Duration::from_secs(3).saturating_sub(started.elapsed()),
    );
    let _ = ahead;
    let context = format!(
        "pts {pts:.3} wall {wall:.3}\nstreambot:\n{}\npublish:\n{}\nsink:\n{}",
        bot.stderr(),
        publisher.stderr(),
        sink.stderr()
    );
    assert!(
        !ahead && pts <= wall * 1.05 + 0.4,
        "media time ran ahead of the wall clock\n{context}"
    );
    assert!(pts > 0.5, "sink got no video\n{context}");
    let _ = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    let file = dir.join("pace.flv");
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,codec_type",
            "-of",
            "csv=p=0",
            file.to_str().unwrap(),
        ])
        .output()
        .expect("ffprobe");
    let codecs = String::from_utf8_lossy(&probe.stdout);
    assert!(
        codecs.contains("h264") && codecs.contains("aac"),
        "paced file is missing h264 or aac\n{codecs}\n{context}"
    );
    let video = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_frames",
            "-show_entries",
            "frame=pts_time,pict_type",
            "-of",
            "csv=p=0",
            file.to_str().unwrap(),
        ])
        .output()
        .expect("ffprobe video");
    let mut seen = std::collections::BTreeSet::new();
    let mut last = -1.0;
    let mut count = 0;
    for line in String::from_utf8_lossy(&video.stdout).lines() {
        let field = line.split(',').next().unwrap_or("").trim();
        let Ok(ts) = field.parse::<f64>() else {
            continue;
        };
        assert!(ts + 0.001 >= last, "video pts went backwards at {ts}");
        assert!(
            seen.insert((ts * 1000.0).round() as i64),
            "duplicate video pts {ts}"
        );
        last = ts;
        count += 1;
    }
    assert!(count > 30, "only {count} paced video packets");
}

#[test]
fn relays_ffmpeg_publish_to_three_sinks() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fanout");
    fs::create_dir_all(&dir).unwrap();
    let ingest = free_port();
    let urls: Vec<String> = (0..3)
        .map(|index| {
            let port = free_port();
            format!("rtmp://127.0.0.1:{port}/live/out{index}")
        })
        .collect();
    let files: Vec<String> = (0..3).map(|index| format!("sink{index}.flv")).collect();
    for file in &files {
        let _ = fs::remove_file(dir.join(file));
    }
    let mut sinks: Vec<Proc> = urls
        .iter()
        .zip(&files)
        .map(|(url, file)| spawn_listening_sink(&dir, file, url, "30"))
        .collect();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &urls);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");

    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
    stop_bot(&mut bot);
    let mut sink_status = Vec::new();
    for sink in &mut sinks {
        sink_status.push(sink.wait_timeout(Duration::from_secs(20)));
    }
    let context = format!(
        "streambot:\n{}\npublish:\n{}",
        bot.stderr(),
        publisher.stderr()
    );
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    for (index, status) in sink_status.iter().enumerate() {
        assert!(
            status.success(),
            "sink {index} failed\n{}\n{context}",
            sinks[index].stderr()
        );
        assert_playable(&dir.join(&files[index]), &context);
    }
}

#[test]
fn five_source_restarts_keep_monotonic_timestamps() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("source-restarts");
    fs::create_dir_all(&dir).unwrap();
    let ingest = free_port();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let file = dir.join("restart.flv");
    let _ = fs::remove_file(&file);
    let mut sink = spawn_listening_sink(&dir, "restart.flv", &sink_url, "180");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[sink_url]);
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "2");
    wait_len(&file, 20_000, Duration::from_secs(15));
    for restart in 0..5 {
        publisher.stop();
        wait_status(
            &base,
            |snap| {
                snap["ingest"]["publishing"] == false
                    && dest(snap, "dest-1")["state"] == "waiting_for_source"
            },
            Duration::from_secs(5),
        );
        let mark = file_len(&file);
        publisher = spawn_publisher(&dir, &publish_url, "2");
        let mut saw_backoff = false;
        let grew = wait_until(
            || {
                let resp = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
                if let Ok(snap) = serde_json::from_str::<serde_json::Value>(&resp.body) {
                    if dest(&snap, "dest-1")["state"] == "backoff" {
                        saw_backoff = true;
                    }
                }
                file_len(&file) > mark + 8_000
            },
            Duration::from_secs(15),
        );
        assert!(
            grew && !saw_backoff,
            "restart {restart} did not resume on the held session\n{}",
            bot.stderr()
        );
    }
    let publish_status = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nsink:\n{}",
        bot.stderr(),
        publisher.stderr(),
        sink.stderr()
    );
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(sink_status.success(), "sink failed\n{context}");
    assert_playable(&file, &context);
    assert_timestamps_continuous(&file);
}

#[test]
fn relays_ffmpeg_over_rtmps_and_a_bad_cert_is_a_destination_error() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("rtmps");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (ca, cert, key_pem) = write_test_ca(&dir);
    let key = "rtmps-proof-key-7c31aa04e19b00ee";
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/{key}");
    let mut sink = spawn_listening_sink(&dir, "rtmps.flv", &sink_url, "120");
    let proxy = spawn_tls_proxy(&cert, &key_pem, sink_port);
    let edge = format!("rtmps://127.0.0.1:{}/live", proxy.port);

    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let failed = {
        let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
        let base = dashboard_base(&mut bot);
        let added = http_call(
            "POST",
            &format!("{base}/api/destinations"),
            None,
            Some(
                &serde_json::json!({
                    "name": "edge",
                    "url": edge,
                    "key": key
                })
                .to_string(),
            ),
            &[],
        );
        assert_eq!(added.status, 201, "{}", added.body);
        assert_no_keys(&added.raw, &[key]);
        let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
        let mut publisher = spawn_publisher(&dir, &publish_url, "6");
        let failed = wait_status(
            &base,
            |snap| {
                let row = dest(snap, "edge");
                let error = row["last_error"].as_str().unwrap_or("");
                row["state"] == "backoff" && error.to_ascii_lowercase().contains("tls")
            },
            Duration::from_secs(15),
        );
        let error = dest(&failed, "edge")["last_error"].as_str().unwrap_or("");
        assert!(!error.is_empty(), "{failed}");
        assert_no_keys(&failed.to_string(), &[key]);
        publisher.stop();
        let (stdout, stderr) = bot.finish();
        assert_no_keys(&format!("{stdout}{stderr}"), &[key]);
        assert!(
            !sink.try_exited(),
            "sink accepted a connection before the certificate was trusted\n{}",
            sink.stderr()
        );
        failed
    };

    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(
        &dir,
        &listen,
        &data,
        &[],
        &[("STREAMBOT_TLS_CA", ca.to_str().unwrap())],
    );
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
    let live = wait_status(
        &base,
        |snap| {
            let row = dest(snap, "edge");
            row["state"] == "live" && row["bitrate"].as_u64().unwrap_or(0) > 0
        },
        Duration::from_secs(20),
    );
    assert_no_keys(&live.to_string(), &[key]);
    assert_no_keys(&failed.to_string(), &[key]);
    let publish_status = publisher.wait_timeout(Duration::from_secs(30));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nsink:\n{}\nstatus:\n{live}",
        bot.stderr(),
        publisher.stderr(),
        sink.stderr()
    );
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(sink_status.success(), "ffmpeg sink failed\n{context}");
    assert_playable(&dir.join("rtmps.flv"), &context);
    let (stdout, stderr) = bot.finish();
    assert_no_keys(&format!("{stdout}{stderr}"), &[key]);
}

#[test]
fn a_cli_destination_reports_a_nonzero_bitrate() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli-bitrate");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("sink.flv"));
    let ingest = free_port();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "30");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[sink_url]);
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
    let live = wait_status(
        &base,
        |snap| dest(snap, "dest-1")["bitrate"].as_u64().unwrap_or(0) > 0,
        Duration::from_secs(20),
    );
    let bitrate = dest(&live, "dest-1")["bitrate"].as_u64().unwrap_or(0);
    let _ = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    assert!(bitrate > 0, "cli destination bitrate stayed 0\n{live}");
}
