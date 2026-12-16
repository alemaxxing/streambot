mod common;
use common::*;

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[test]
fn reserved_ports_stay_held_until_release() {
    let first = free_port();
    let second = free_port();
    assert_ne!(first, second);
    assert!(
        TcpListener::bind((Ipv4Addr::LOCALHOST, first)).is_err(),
        "reserved port {first} accepted another bind"
    );
    assert!(
        port_is_listening(first),
        "reserved port {first} was not listening"
    );
    release_port(first);
    release_port(second);
    let _ = wait_until(|| !port_is_listening(first), Duration::from_secs(1));
    assert!(
        !port_is_listening(first),
        "released port {first} still listening"
    );
}

#[test]
fn non_loopback_ingest_without_a_key_refuses_to_start() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ingest-key-required");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&data).unwrap();
    let bin = env!("CARGO_BIN_EXE_streambot");
    let data_arg = data.display().to_string();
    let mut bot = Proc::spawn(
        bin,
        &[
            "--data-dir",
            &data_arg,
            "--listen",
            "0.0.0.0:1935",
            "--http",
            "127.0.0.1:0",
        ],
        &dir,
    );
    let status = bot.wait_timeout(Duration::from_secs(5));
    let _ = wait_until(
        || bot.stderr().contains("STREAMBOT_INGEST_KEY"),
        Duration::from_secs(2),
    );
    let err = bot.stderr();
    assert_eq!(status.code(), Some(2), "{err}");
    assert!(
        err.contains("refusing to bind ingest on 0.0.0.0:1935: a non-loopback address requires --ingest-key or STREAMBOT_INGEST_KEY"),
        "{err}"
    );
}

#[test]
fn default_loopback_ingest_relays_without_a_key() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("default-ingest");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("sink.flv"));
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&data).unwrap();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "30");
    {
        let _hold = bind_lock();
        let listener = bind_local(1935);
        lock_reservations().insert(1935, listener);
    }
    let data_arg = data.display().to_string();
    let bin = env!("CARGO_BIN_EXE_streambot");
    let mut bot = spawn_bound(1935, || {
        Proc::spawn(
            bin,
            &[
                "--data-dir",
                &data_arg,
                "--http",
                "127.0.0.1:0",
                "--dest",
                &sink_url,
            ],
            &dir,
        )
    });
    let locals = tcp_locals(1935);
    assert!(
        locals.iter().any(|local| local.starts_with("0100007F:")),
        "default ingest was not on 127.0.0.1:1935: {locals:?}\n{}",
        bot.stderr()
    );
    assert!(
        locals.iter().all(|local| !local.starts_with("00000000:")),
        "default ingest listened on every interface: {locals:?}"
    );
    let mut publisher = spawn_publisher(&dir, "rtmp://127.0.0.1:1935/live/cam", "6");
    let publish_status = publisher.wait_timeout(Duration::from_secs(30));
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
fn ingest_key_rejects_the_wrong_name_and_hides_it_from_the_log() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ingest-key");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("sink.flv"));
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&data).unwrap();
    let right = "ingest-ok-4c8e1a77b0d39f22";
    let wrong = "ingest-bad-91ab06de55c34810";
    let app = "zbapp77c0ffee";
    let ingest = free_port();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "60");
    let listen = format!("0.0.0.0:{ingest}");
    let data_arg = data.display().to_string();
    let bin = env!("CARGO_BIN_EXE_streambot");
    let mut bot = spawn_bound(ingest, || {
        Proc::spawn_env(
            bin,
            &[
                "--data-dir",
                &data_arg,
                "--listen",
                &listen,
                "--http",
                "127.0.0.1:0",
                "--ingest-key",
                right,
                "--dest",
                &sink_url,
            ],
            &dir,
            &[("RUST_LOG", "trace")],
        )
    });
    let wrong_url = format!("rtmp://127.0.0.1:{ingest}/{app}/{wrong}");
    let mut rejected = spawn_publisher(&dir, &wrong_url, "2");
    let rejected_status = rejected.wait_timeout(Duration::from_secs(20));
    assert!(
        !rejected_status.success(),
        "wrong ingest key was accepted\n{}",
        rejected.stderr()
    );
    assert!(
        file_len(&dir.join("sink.flv")) < 1_000,
        "sink received bytes from a rejected publish"
    );
    let right_url = format!("rtmp://127.0.0.1:{ingest}/{app}/{right}");
    let mut publisher = spawn_publisher(&dir, &right_url, "6");
    let publish_status = publisher.wait_timeout(Duration::from_secs(30));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let (stdout, stderr) = bot.finish();
    let logs = format!("{stdout}{stderr}");
    assert!(
        !logs.contains(right) && !logs.contains(wrong) && !logs.contains(app),
        "ingest name leaked in streambot logs\n{logs}"
    );
    let context = format!("streambot:\n{logs}\npublish:\n{}", publisher.stderr());
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(
        sink_status.success(),
        "ffmpeg sink failed\n{}",
        sink.stderr()
    );
    assert_playable(&dir.join("sink.flv"), &context);
}

#[test]
fn a_silent_publisher_releases_the_claim_and_the_next_publish_goes_live() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("idle-publisher");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("sink.flv");
    let key = "idle-out-key-4c91e0aa77b31f58";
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
    let mut first = spawn_publisher(&dir, &publish_url, "40");
    wait_status(
        &base,
        |snap| publishing(snap) && dest(snap, "out")["state"] == "live",
        Duration::from_secs(15),
    );
    let frozen = Instant::now();
    freeze(first.id());
    let released = wait_status(
        &base,
        |snap| !publishing(snap) && dest(snap, "out")["state"] == "waiting_for_source",
        Duration::from_secs(14),
    );
    let idle = frozen.elapsed();
    assert!(
        idle > Duration::from_secs(8) && idle < Duration::from_secs(14),
        "claim released at {idle:?}, want about 10s\n{released}"
    );
    first.stop();
    let mark = file_len(&file);
    let mut second = spawn_publisher(&dir, &publish_url, "8");
    let live = wait_status(
        &base,
        |snap| publishing(snap) && dest(snap, "out")["state"] == "live",
        Duration::from_secs(20),
    );
    wait_len(&file, mark + 8_000, Duration::from_secs(20));
    let publish_status = second.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\nsecond:\n{}\nsink:\n{}\nstatus:\n{live}",
        bot.stderr(),
        second.stderr(),
        sink.stderr()
    );
    assert_no_keys(&context, &[key]);
    assert!(publish_status.success(), "second publish failed\n{context}");
    assert!(sink_status.success(), "sink failed\n{context}");
    assert_playable(&file, &context);
}

#[test]
fn pending_accepts_are_capped_and_idle_ones_close() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("pending-accepts");
    fs::create_dir_all(&dir).unwrap();
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_bot(&dir, &listen, &[]);
    let _base = dashboard_base(&mut bot);
    let addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, ingest));
    let mut held = Vec::new();
    for n in 0..8 {
        let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .unwrap_or_else(|err| panic!("connect {n}: {err}"));
        rtmp_handshake(&mut stream);
        held.push(stream);
    }
    let armed = Instant::now();
    let mut extra = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .unwrap_or_else(|err| panic!("extra connect: {err}"));
    assert!(
        read_closed(&mut extra, Duration::from_secs(1)),
        "the connection past the cap stayed open\n{}",
        bot.stderr()
    );
    assert!(
        read_closed(&mut held[0], Duration::from_secs(14)),
        "idle accept was not closed\n{}",
        bot.stderr()
    );
    let idle = armed.elapsed();
    assert!(
        idle > Duration::from_secs(8) && idle < Duration::from_secs(14),
        "pre-publish idle closed at {idle:?}\n{}",
        bot.stderr()
    );
    stop_bot(&mut bot);
}
