mod common;
use common::*;

use std::fs;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn reconnects_a_killed_sink_without_stalling_the_others() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("reconnect");
    fs::create_dir_all(&dir).unwrap();
    let ingest = free_port();
    let urls: Vec<String> = (0..3)
        .map(|index| {
            let port = free_port();
            format!("rtmp://127.0.0.1:{port}/live/out{index}")
        })
        .collect();
    let files = ["sink0.flv", "sink1.flv", "sink2.flv"];
    for file in files {
        let _ = fs::remove_file(dir.join(file));
    }
    let _ = fs::remove_file(dir.join("sink2-restarted.flv"));
    let mut sinks: Vec<Proc> = urls
        .iter()
        .zip(files)
        .map(|(url, file)| spawn_listening_sink(&dir, file, url, "90"))
        .collect();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &urls);
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "32");

    let out0 = dir.join(files[0]);
    let out1 = dir.join(files[1]);
    let out2 = dir.join(files[2]);
    wait_len(&out0, 20_000, Duration::from_secs(20));
    wait_len(&out1, 20_000, Duration::from_secs(5));
    wait_len(&out2, 20_000, Duration::from_secs(5));

    let before0 = file_len(&out0);
    let before1 = file_len(&out1);
    sinks[2].stop();
    assert!(
        wait_until(
            || file_len(&out0) > before0 && file_len(&out1) > before1,
            Duration::from_secs(5),
        ),
        "surviving sinks stalled after sink 2 died\n{}",
        bot.stderr()
    );
    let mid0 = file_len(&out0);
    let mid1 = file_len(&out1);
    assert!(
        wait_until(
            || file_len(&out0) > mid0 && file_len(&out1) > mid1,
            Duration::from_secs(5),
        ),
        "surviving sinks stalled while sink 2 stayed down\n{}",
        bot.stderr()
    );
    let later0 = file_len(&out0);
    let later1 = file_len(&out1);
    wait_status(
        &base,
        |snap| dest(snap, "dest-3")["state"] == "backoff",
        Duration::from_secs(5),
    );
    assert!(
        mid0 > before0 && later0 > mid0,
        "sink 0 stalled while sink 2 was down ({before0} -> {mid0} -> {later0})\n{}",
        bot.stderr()
    );
    assert!(
        mid1 > before1 && later1 > mid1,
        "sink 1 stalled while sink 2 was down ({before1} -> {mid1} -> {later1})\n{}",
        bot.stderr()
    );

    let restarted = dir.join("sink2-restarted.flv");
    let mut sink2 = spawn_listening_sink(&dir, "sink2-restarted.flv", &urls[2], "60");
    wait_len(&restarted, 20_000, Duration::from_secs(20));
    assert!(
        file_len(&out0) > later0 && file_len(&out1) > later1,
        "surviving sinks stalled after sink 2 restarted\n{}",
        bot.stderr()
    );

    let publish_status = publisher.wait_timeout(Duration::from_secs(50));
    stop_bot(&mut bot);
    let sink0_status = sinks[0].wait_timeout(Duration::from_secs(20));
    let sink1_status = sinks[1].wait_timeout(Duration::from_secs(20));
    let sink2_status = sink2.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nsink2:\n{}",
        bot.stderr(),
        publisher.stderr(),
        sink2.stderr()
    );
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(
        sink0_status.success(),
        "sink 0 failed\n{}\n{context}",
        sinks[0].stderr()
    );
    assert!(
        sink1_status.success(),
        "sink 1 failed\n{}\n{context}",
        sinks[1].stderr()
    );
    assert!(sink2_status.success(), "restarted sink failed\n{context}");
    assert_playable(&out0, &context);
    assert_playable(&out1, &context);
    assert_playable(&restarted, &context);
    assert_timestamps_continuous(&out0);
    assert_timestamps_continuous(&out1);
}

#[test]
fn a_paused_reader_resumes_on_a_keyframe_without_reconnect() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stall");
    fs::create_dir_all(&dir).unwrap();
    let ingest = free_port();
    let slow_upstream = free_port();
    let fast_port = free_port();
    let slow_file = dir.join("slow.flv");
    let fast_file = dir.join("fast.flv");
    let _ = fs::remove_file(&slow_file);
    let _ = fs::remove_file(&fast_file);
    let slow_url = format!("rtmp://127.0.0.1:{slow_upstream}/live/slow");
    let fast_url = format!("rtmp://127.0.0.1:{fast_port}/live/fast");
    let mut slow = spawn_listening_sink(&dir, "slow.flv", &slow_url, "90");
    let mut fast = spawn_listening_sink(&dir, "fast.flv", &fast_url, "90");
    let mut proxy = spawn_pause_proxy(slow_upstream);
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(
        &dir,
        &listen,
        &[
            format!("rtmp://127.0.0.1:{}/live/slow", proxy.port),
            fast_url,
        ],
    );
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    // Fat enough that an 8s pause overflows the kernel send buffer.
    let mut publisher = spawn_fat_publisher(&dir, &publish_url, "28");
    assert!(
        wait_until(|| file_len(&slow_file) >= 20_000, Duration::from_secs(15)),
        "slow file stayed at {} bytes forwarded {}\n{}",
        file_len(&slow_file),
        proxy.forwarded.load(std::sync::atomic::Ordering::Relaxed),
        bot.stderr()
    );
    wait_len(&fast_file, 20_000, Duration::from_secs(5));
    proxy
        .pause
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let fast_during = file_len(&fast_file);
    // Hold the pause for 8s so the socket window fills. A shorter pause does not reach the stall path.
    thread::sleep(Duration::from_secs(8));
    let fast_later = file_len(&fast_file);
    assert!(
        fast_later > fast_during + 20_000,
        "fast sink stalled while the other reader was paused ({fast_during} -> {fast_later})\n{}",
        bot.stderr()
    );
    let keys_before = video_keyframes(&slow_file);
    proxy
        .pause
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        wait_until(
            || video_keyframes(&slow_file) > keys_before,
            Duration::from_secs(2),
        ),
        "slow sink did not get a keyframe within one GOP\n{}",
        bot.stderr()
    );
    let live = wait_status(
        &base,
        |snap| dest(snap, "dest-1")["state"] == "live",
        Duration::from_secs(5),
    );
    assert!(
        dest(&live, "dest-1")["last_error"].is_null(),
        "stalled destination reconnected\n{live}"
    );
    let context = format!("streambot:\n{}\nstatus:\n{live}", bot.stderr());
    proxy.stop();
    let publish_status = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let slow_status = slow.wait_timeout(Duration::from_secs(20));
    let fast_status = fast.wait_timeout(Duration::from_secs(20));
    assert!(publish_status.success(), "publish failed\n{context}");
    assert!(
        slow_status.success(),
        "slow sink failed\n{}\n{context}",
        slow.stderr()
    );
    assert!(
        fast_status.success(),
        "fast sink failed\n{}\n{context}",
        fast.stderr()
    );
    assert_playable(&slow_file, &context);
    assert_playable(&fast_file, &context);
    assert_timestamps_continuous(&fast_file);
}

#[test]
fn pause_proxy_drop_returns_when_nothing_connected() {
    let proxy = spawn_pause_proxy(9);
    let started = Instant::now();
    drop(proxy);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "dropping a pause proxy with no client took {elapsed:?}"
    );
}

#[test]
fn a_missing_name_is_reported_without_waiting_for_a_keyframe() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dns-fast");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("sink.flv"));
    let ingest = free_port();
    let sink_port = free_port();
    let good = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let bad = "rtmp://streambot-missing.invalid:1935/live/missing".to_string();
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &good, "30");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[bad, good]);
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "6");
    let mut publishing_at = None;
    let mut reported = None;
    let _ = wait_until(
        || {
            let resp = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
            let Ok(snap) = serde_json::from_str::<serde_json::Value>(&resp.body) else {
                return false;
            };
            if snap["ingest"]["publishing"] == true && publishing_at.is_none() {
                publishing_at = Some(Instant::now());
            }
            let error = dest(&snap, "dest-1")["last_error"].as_str().unwrap_or("");
            if error.contains("Can't find streambot-") {
                reported = Some(Instant::now());
                return true;
            }
            false
        },
        Duration::from_secs(8),
    );
    let _ = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    let began = publishing_at.expect("publish did not start");
    let ended = reported.expect("no resolve error");
    let elapsed = ended.saturating_duration_since(began);
    // Lookup used to run only after the first keyframe, about 1s later.
    assert!(
        elapsed < Duration::from_millis(400),
        "resolve took {elapsed:?}"
    );
    assert_playable(&dir.join("sink.flv"), &bot.stderr());
}

#[test]
fn a_blackhole_hits_backoff_at_the_connect_timeout() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("blackhole");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("sink.flv"));
    let ingest = free_port();
    let sink_port = free_port();
    let good = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let bad = "rtmp://192.0.2.1:1935/live/blackhole".to_string();
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &good, "30");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[bad, good]);
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "14");
    let mut connecting = None;
    let mut timed_out = None;
    let _ = wait_until(
        || {
            let resp = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
            let Ok(snap) = serde_json::from_str::<serde_json::Value>(&resp.body) else {
                return false;
            };
            let row = dest(&snap, "dest-1");
            if connecting.is_none() && row["state"] == "connecting" {
                connecting = Some(Instant::now());
            }
            let error = row["last_error"].as_str().unwrap_or("");
            if error.contains("didn't answer") {
                timed_out = Some(Instant::now());
                return true;
            }
            false
        },
        Duration::from_secs(20),
    );
    let _ = publisher.wait_timeout(Duration::from_secs(25));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    let began = connecting.expect("destination never connected");
    let ended = timed_out.expect("no timeout");
    let waited = ended.saturating_duration_since(began);
    assert!(
        waited < Duration::from_millis(10_600) && waited > Duration::from_secs(8),
        "blackhole backoff at {waited:?}, want about 10s"
    );
}

#[test]
fn a_source_without_a_keyframe_errors_then_recovers() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("no-keyframe");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("sink.flv");
    let key = "nokey-out-key-91aa04e7c3b218d0";
    let ingest = free_port();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/{key}");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "90");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let base = dashboard_base(&mut bot);
    let added = add_dest(
        &base,
        "out",
        &format!("rtmp://127.0.0.1:{sink_port}/live"),
        key,
    );
    assert_eq!(added.status, 201, "{}", added.body);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut audio = spawn_audio_publisher(&dir, &publish_url, "40");
    wait_status(&base, publishing, Duration::from_secs(15));
    let armed = Instant::now();
    let erred = wait_status(
        &base,
        |snap| {
            dest(snap, "out")["last_error"]
                .as_str()
                .unwrap_or("")
                .contains("No keyframe from the source in 10s. Set OBS keyframe interval to 2s.")
        },
        Duration::from_secs(16),
    );
    let waited = armed.elapsed();
    assert!(
        waited > Duration::from_secs(8) && waited < Duration::from_secs(14),
        "keyframe error at {waited:?}\n{erred}\n{}",
        bot.stderr()
    );
    audio.stop();
    // The keyframe wait dials in parallel, so this one-accept sink has already
    // taken that connection and exited. Start it again for the real publish.
    let _ = sink.wait_timeout(Duration::from_secs(5));
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "60");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
    let live = wait_status(
        &base,
        |snap| publishing(snap) && dest(snap, "out")["state"] == "live",
        Duration::from_secs(20),
    );
    wait_len(&file, 8_000, Duration::from_secs(20));
    let publish_status = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nsink:\n{}\nstatus:\n{live}",
        bot.stderr(),
        publisher.stderr(),
        sink.stderr()
    );
    assert_no_keys(&context, &[key]);
    assert!(
        publish_status.success(),
        "recovered publish failed\n{context}"
    );
    assert!(sink_status.success(), "sink failed\n{context}");
    assert_playable(&file, &context);
}

#[test]
fn a_silent_tls_handshake_errors_and_the_other_destination_stays_live() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("tls-silent");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("good.flv");
    let silent = SilentAccept::spawn();
    let ingest = free_port();
    let sink_port = free_port();
    let good_key = "tls-good-key-4c91e0aa77b31f58";
    let silent_key = "tls-silent-key-91aa04e7c3b218d0";
    let good_url = format!("rtmp://127.0.0.1:{sink_port}/live");
    let sink_url = format!("{good_url}/{good_key}");
    let mut sink = spawn_listening_sink(&dir, "good.flv", &sink_url, "60");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let base = dashboard_base(&mut bot);
    let added = add_dest(&base, "good", &good_url, good_key);
    assert_eq!(added.status, 201, "{}", added.body);
    let tls_url = format!("rtmps://127.0.0.1:{}/live", silent.port);
    let added = add_dest(&base, "silent", &tls_url, silent_key);
    assert_eq!(added.status, 201, "{}", added.body);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "18");
    wait_status(&base, publishing, Duration::from_secs(15));
    let armed = Instant::now();
    let erred = wait_status(
        &base,
        |snap| {
            dest(snap, "silent")["last_error"]
                .as_str()
                .unwrap_or("")
                .contains("didn't answer")
        },
        Duration::from_secs(20),
    );
    let waited = armed.elapsed();
    assert!(
        waited > Duration::from_secs(8) && waited < Duration::from_secs(16),
        "tls handshake error at {waited:?}\n{erred}\n{}",
        bot.stderr()
    );
    let live = wait_status(
        &base,
        |snap| dest(snap, "good")["state"] == "live",
        Duration::from_secs(10),
    );
    wait_len(&file, 8_000, Duration::from_secs(15));
    let publish_status = publisher.wait_timeout(Duration::from_secs(25));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nsink:\n{}\nstatus:\n{live}",
        bot.stderr(),
        publisher.stderr(),
        sink.stderr()
    );
    assert_no_keys(&context, &[good_key, silent_key]);
    assert!(publish_status.success(), "publish failed\n{context}");
    assert!(sink_status.success(), "good sink failed\n{context}");
    assert_playable(&file, &context);
    assert_ne!(
        dest(&erred, "good")["state"],
        "backoff",
        "the live destination backed off\n{erred}"
    );
    assert!(
        dest(&live, "good")["last_error"].is_null(),
        "the live destination backed off\n{live}"
    );
}

#[test]
fn a_sink_that_stops_reading_hits_the_write_deadline() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("write-stall");
    fs::create_dir_all(&dir).unwrap();
    let slow_file = dir.join("slow.flv");
    let fast_file = dir.join("fast.flv");
    let _ = fs::remove_file(&slow_file);
    let _ = fs::remove_file(&fast_file);
    let ingest = free_port();
    let slow_upstream = free_port();
    let fast_port = free_port();
    let slow_url = format!("rtmp://127.0.0.1:{slow_upstream}/live/slow");
    let fast_url = format!("rtmp://127.0.0.1:{fast_port}/live/fast");
    let mut slow = spawn_listening_sink(&dir, "slow.flv", &slow_url, "90");
    let mut fast = spawn_listening_sink(&dir, "fast.flv", &fast_url, "90");
    let mut proxy = spawn_pause_proxy(slow_upstream);
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(
        &dir,
        &listen,
        &[
            format!("rtmp://127.0.0.1:{}/live/slow", proxy.port),
            fast_url,
        ],
    );
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_fat_publisher(&dir, &publish_url, "45");
    wait_len(&slow_file, 20_000, Duration::from_secs(15));
    wait_len(&fast_file, 20_000, Duration::from_secs(5));
    let fast_during = file_len(&fast_file);
    proxy
        .pause
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let paused = Instant::now();
    let mut fired = None;
    let timed_out = wait_until(
        || {
            let resp = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
            let Ok(snap) = serde_json::from_str::<serde_json::Value>(&resp.body) else {
                return false;
            };
            let error = dest(&snap, "dest-1")["last_error"].as_str().unwrap_or("");
            if error.contains("write timed out") {
                fired = Some(Instant::now());
                return true;
            }
            false
        },
        Duration::from_secs(30),
    );
    let elapsed = fired
        .unwrap_or_else(Instant::now)
        .saturating_duration_since(paused);
    let fast_later = file_len(&fast_file);
    assert!(timed_out, "write deadline did not fire\n{}", bot.stderr());
    assert!(
        elapsed > Duration::from_secs(8) && elapsed < Duration::from_secs(28),
        "write deadline at {elapsed:?}, want about 15s after the reader stopped\n{}",
        bot.stderr()
    );
    assert!(
        fast_later > fast_during + 20_000,
        "fast sink stopped ({fast_during} -> {fast_later})\n{}",
        bot.stderr()
    );
    proxy.stop();
    // The publish is 45s and the stall above already used part of it. Wait
    // long enough for ffmpeg to exit on its own; a shorter wait kills it.
    let publish_status = publisher.wait_timeout(Duration::from_secs(50));
    stop_bot(&mut bot);
    let _ = slow.wait_timeout(Duration::from_secs(15));
    let fast_status = fast.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "publish exit {publish_status}\npublish:\n{}\nstreambot:\n{}",
        publisher.stderr(),
        bot.stderr()
    );
    assert!(publish_status.success(), "publish failed\n{context}");
    assert!(
        fast_status.success(),
        "fast sink failed\n{}\n{context}",
        fast.stderr()
    );
    assert_playable(&fast_file, &context);
}

#[test]
fn sigterm_stops_relays_and_frees_the_port() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("sigterm");
    fs::create_dir_all(&dir).unwrap();
    let key0 = "sigterm-key-one-c31a90";
    let key1 = "sigterm-key-two-c31a91";
    let port0 = free_port();
    let port1 = free_port();
    let ingest = free_port();
    let url0 = format!("rtmp://127.0.0.1:{port0}/live/{key0}");
    let url1 = format!("rtmp://127.0.0.1:{port1}/live/{key1}");
    let mut sink0 = spawn_listening_sink(&dir, "sig0.flv", &url0, "40");
    let mut sink1 = spawn_listening_sink(&dir, "sig1.flv", &url1, "40");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[url0, url1]);
    let _base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "25");
    wait_len(&dir.join("sig0.flv"), 8_000, Duration::from_secs(20));
    wait_len(&dir.join("sig1.flv"), 8_000, Duration::from_secs(20));
    bot.signal(libc::SIGTERM);
    let status = bot.wait_timeout(Duration::from_secs(5));
    assert!(status.success(), "sigterm exit {status}\n{}", bot.stderr());
    let rebound = Instant::now();
    let mut listener = None;
    let mut bind_err = None;
    let bound = wait_until(
        || match std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, ingest)) {
            Ok(bound) => {
                listener = Some(bound);
                true
            }
            Err(err) if err.kind() == ErrorKind::AddrInUse => false,
            Err(err) => {
                bind_err = Some(err);
                true
            }
        },
        Duration::from_millis(200),
    );
    if let Some(err) = bind_err {
        panic!(
            "ingest port {ingest} not reusable after {:?}: {err}",
            rebound.elapsed()
        );
    }
    assert!(
        bound,
        "ingest port {ingest} not reusable after {:?}",
        rebound.elapsed()
    );
    drop(listener);
    assert!(
        exited_within(&mut sink0, Duration::from_secs(5)),
        "sink 0 stayed open\n{}",
        sink0.stderr()
    );
    assert!(
        exited_within(&mut sink1, Duration::from_secs(5)),
        "sink 1 stayed open\n{}",
        sink1.stderr()
    );
    publisher.stop();
}

#[test]
fn a_panicked_destination_retries_and_the_other_stays_playable() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dest-panic");
    fs::create_dir_all(&dir).unwrap();
    let key0 = "panic-key-one-d44b10";
    let key1 = "panic-key-two-d44b11";
    let port0 = free_port();
    let port1 = free_port();
    let ingest = free_port();
    let url0 = format!("rtmp://127.0.0.1:{port0}/live/{key0}");
    let url1 = format!("rtmp://127.0.0.1:{port1}/live/{key1}");
    let mut sink0 = spawn_listening_sink(&dir, "panic0.flv", &url0, "40");
    let mut sink1 = spawn_listening_sink(&dir, "panic1.flv", &url1, "40");
    let listen = format!("127.0.0.1:{ingest}");
    let data = dir.join("data");
    let mut bot = spawn_saved(
        &dir,
        &listen,
        &data,
        &[url0, url1],
        &[("SB_TEST_PANIC_DEST", "dest-1")],
    );
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "30");
    let failed = wait_status(
        &base,
        |snap| {
            let row = dest(snap, "dest-1");
            let error = row["last_error"].as_str().unwrap_or("");
            error.contains("panicked") && row["state"] != "live"
        },
        Duration::from_secs(20),
    );
    assert_no_keys(&failed.to_string(), &[key0, key1]);
    let other_during = file_len(&dir.join("panic1.flv"));
    let recovered = wait_status(
        &base,
        |snap| {
            let row = dest(snap, "dest-1");
            row["state"] == "live"
                && row["bitrate"].as_u64().unwrap_or(0) > 0
                && dest(snap, "dest-2")["state"] == "live"
        },
        Duration::from_secs(20),
    );
    assert_no_keys(&recovered.to_string(), &[key0, key1]);
    wait_len(
        &dir.join("panic1.flv"),
        other_during + 8_000,
        Duration::from_secs(15),
    );
    wait_len(&dir.join("panic0.flv"), 8_000, Duration::from_secs(15));
    let _ = publisher.wait_timeout(Duration::from_secs(40));
    stop_bot(&mut bot);
    let _ = sink0.wait_timeout(Duration::from_secs(15));
    let _ = sink1.wait_timeout(Duration::from_secs(15));
    let context = format!("streambot:\n{}", bot.stderr());
    assert_playable(&dir.join("panic1.flv"), &context);
    assert_playable(&dir.join("panic0.flv"), &context);
}
