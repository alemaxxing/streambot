mod common;
use common::*;

use std::fs;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use streambot::{Secret, Service, Store, Tls};

#[test]
fn cli_destinations_are_not_written() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("ephemeral");
    fs::create_dir_all(&dir).unwrap();
    let data = dir.join("data");
    let key = "ephemeral-key-must-not-be-stored-91c4e0aa";
    let listen = format!("127.0.0.1:{}", free_port());
    let dest = format!("rtmp://127.0.0.1:9/live/{key}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[dest], &[]);
    bot.stop();
    let store = Store::open(&data).unwrap();
    assert!(store.list().unwrap().is_empty());
    assert!(
        !data_dir_contains_key(&data, key),
        "ephemeral stream key was written under {}",
        data.display()
    );
}

#[test]
fn persisted_destination_relays_after_restart() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("persist");
    fs::create_dir_all(&dir).unwrap();
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    let key = "persist-key-e14c9a20b7d3f618aa01";
    let sink_port = free_port();
    let url = format!("rtmp://127.0.0.1:{sink_port}/live");
    {
        let store = Store::open(&data).unwrap();
        store.add("saved", &url, Secret::new(key)).unwrap();
    }
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut warmup = spawn_saved(&dir, &listen, &data, &[], &[]);
    warmup.stop();
    {
        let store = Store::open(&data).unwrap();
        let saved = store.list().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].key().expose(), key);
        assert_eq!(saved[0].url(), url);
    }
    assert!(
        !bytes_contain(&data.join("destinations.json"), key),
        "plaintext stream key is in destinations.json"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(data.join("master.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let _ = fs::remove_file(dir.join("sink.flv"));
    let sink_url = format!("{url}/{key}");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "30");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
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
    let (stdout, stderr) = {
        let mut bot = bot;
        bot.finish()
    };
    let logs = format!("{stdout}{stderr}");
    assert!(
        !logs.contains(key),
        "stream key leaked in streambot logs\n{logs}"
    );
}

#[test]
fn stream_keys_never_appear_in_trace_logs() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("redact-logs");
    fs::create_dir_all(&dir).unwrap();
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    let live_key = "trace-live-key-6b1d0e44c9aa8811";
    let dead_key = "trace-dead-key-a83f57c012bb2299";
    let sink_port = free_port();
    let dead_port = closed_port();
    {
        let store = Store::open(&data).unwrap();
        store
            .add(
                "saved-live",
                &format!("rtmp://127.0.0.1:{sink_port}/live"),
                Secret::new(live_key),
            )
            .unwrap();
        store
            .add(
                "saved-dead",
                &format!("rtmp://127.0.0.1:{dead_port}/live"),
                Secret::new(dead_key),
            )
            .unwrap();
    }
    let _ = fs::remove_file(dir.join("sink.flv"));
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/{live_key}");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "30");
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[("RUST_LOG", "trace")]);
    let base = dashboard_base(&mut bot);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "6");
    let dead = wait_status(
        &base,
        |snap| {
            let row = dest(snap, "saved-dead");
            row["state"] == "backoff"
                && row["last_error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Can't reach the server")
        },
        Duration::from_secs(15),
    );
    assert!(
        dest(&dead, "saved-dead")["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("Can't reach the server. Check the URL and port."),
        "{dead}"
    );
    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let (stdout, stderr) = bot.finish();
    let logs = format!("{stdout}{stderr}");
    assert!(
        !logs.contains(live_key) && !logs.contains(dead_key),
        "stream key leaked in streambot logs\n{logs}"
    );
    assert!(!logs.contains(&format!("/{dead_key}")) && !logs.contains(&format!("/{live_key}")));
    let context = format!("streambot:\n{logs}\npublish:\n{}", publisher.stderr());
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(
        sink_status.success(),
        "ffmpeg sink failed\n{}",
        sink.stderr()
    );
    assert_playable(&dir.join("sink.flv"), &context);
    assert!(!data_dir_contains_key(&data, live_key));
    assert!(!data_dir_contains_key(&data, dead_key));
}

#[test]
fn disabling_one_saved_destination_stops_only_that_output() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("toggle");
    fs::create_dir_all(&dir).unwrap();
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    let key0 = "toggle-key-one-1f6a8c3d90be4511aa";
    let key1 = "toggle-key-two-90be45aa771c2288bb";
    let port0 = free_port();
    let port1 = free_port();
    let ingest = free_port();
    let store = Arc::new(Store::open(&data).unwrap());
    let first = store
        .add(
            "one",
            &format!("rtmp://127.0.0.1:{port0}/live"),
            Secret::new(key0),
        )
        .unwrap();
    let _second = store
        .add(
            "two",
            &format!("rtmp://127.0.0.1:{port1}/live"),
            Secret::new(key1),
        )
        .unwrap();

    for file in ["sink0.flv", "sink1.flv", "sink0-back.flv"] {
        let _ = fs::remove_file(dir.join(file));
    }
    let url0 = format!("rtmp://127.0.0.1:{port0}/live/{key0}");
    let url1 = format!("rtmp://127.0.0.1:{port1}/live/{key1}");
    let mut sink0 = spawn_listening_sink(&dir, "sink0.flv", &url0, "90");
    let mut sink1 = spawn_listening_sink(&dir, "sink1.flv", &url1, "90");

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let relay_store = Arc::clone(&store);
    let listen = format!("127.0.0.1:{ingest}").parse().unwrap();
    {
        // This process binds the port itself. Drop the reservation first, and
        // hold the bind lock until the accept path is up.
        let _bind = bind_lock();
        release_port(ingest);
        runtime.spawn(async move {
            if let Err(err) = streambot::run(Service {
                listen,
                http: "127.0.0.1:0".parse().unwrap(),
                token: None,
                ingest_key: None,
                store: relay_store,
                destinations: Vec::new(),
                allowed_hosts: String::new(),
                whip_udp: "0.0.0.0:0".parse().unwrap(),
                whip_ip: None,
                tls: Tls::build(None).expect("public roots"),
                panic_dest: None,
            })
            .await
            {
                eprintln!("streambot: {err}");
            }
        });
        wait_tcp(ingest);
    }

    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "45");
    let out0 = dir.join("sink0.flv");
    let out1 = dir.join("sink1.flv");
    wait_len(&out0, 20_000, Duration::from_secs(20));
    wait_len(&out1, 20_000, Duration::from_secs(5));

    store
        .set_enabled(first.stored_id().unwrap(), false)
        .unwrap();
    let stalled = wait_quiet(&out0, &mut sink0, Duration::from_secs(8));
    let mid1 = file_len(&out1);
    assert!(
        wait_until(|| file_len(&out1) > mid1 + 8_000, Duration::from_secs(8)),
        "destination two stalled while one was disabled"
    );
    let after0 = file_len(&out0);
    let later1 = file_len(&out1);
    assert!(
        later1 > mid1 + 8_000,
        "destination two stalled while one was disabled ({mid1} -> {later1})"
    );
    assert!(
        after0 <= stalled + 1_000,
        "disabled destination kept growing ({stalled} -> {after0})"
    );

    sink0.stop();
    let restarted = dir.join("sink0-back.flv");
    let mut sink0b = spawn_listening_sink(&dir, "sink0-back.flv", &url0, "40");
    store.set_enabled(first.stored_id().unwrap(), true).unwrap();
    wait_len(&restarted, 20_000, Duration::from_secs(20));
    assert!(
        file_len(&out1) > later1,
        "destination two stalled after one was enabled again"
    );

    let publish_status = publisher.wait_timeout(Duration::from_secs(55));
    // This relay runs in-process. Drop it so the sinks are not held for the
    // source gap after the publisher has stopped.
    runtime.shutdown_timeout(Duration::from_millis(200));
    let sink1_status = sink1.wait_timeout(Duration::from_secs(20));
    let sink0_status = sink0b.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "publish:\n{}\nsink1:\n{}\nsink0:\n{}",
        publisher.stderr(),
        sink1.stderr(),
        sink0b.stderr()
    );
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(sink1_status.success(), "sink 1 failed\n{context}");
    assert!(sink0_status.success(), "re-enabled sink failed\n{context}");
    assert_playable(&out1, &context);
    assert_playable(&restarted, &context);
    assert!(store.list().unwrap().iter().all(|dest| dest.enabled()));
}

#[test]
fn dashboard_relays_three_destinations_added_over_http() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-live");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&dir).unwrap();
    let keys = [
        "dash-key-one-4c91e0aa77b31f58",
        "dash-key-two-91aa04e7c3b218d0",
        "dash-key-three-b7e04319aa62c5f4",
    ];
    let names = ["one", "two", "three"];
    let ports: Vec<u16> = (0..3).map(|_| free_port()).collect();
    let files = ["sink0.flv", "sink1.flv", "sink2.flv"];
    for file in files {
        let _ = fs::remove_file(dir.join(file));
    }
    let urls: Vec<String> = ports
        .iter()
        .zip(keys)
        .map(|(port, key)| format!("rtmp://127.0.0.1:{port}/live/{key}"))
        .collect();
    let mut sinks: Vec<Proc> = urls
        .iter()
        .zip(files)
        .map(|(url, file)| spawn_listening_sink(&dir, file, url, "40"))
        .collect();
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let base = dashboard_base(&mut bot);
    for (index, key) in keys.iter().enumerate() {
        let resp = add_dest(
            &base,
            names[index],
            &format!("rtmp://127.0.0.1:{}/live", ports[index]),
            key,
        );
        assert_eq!(resp.status, 201, "{}", resp.body);
        assert_no_keys(&resp.body, &keys);
        assert_no_keys(&resp.raw, &keys);
    }
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "16");
    let snap = wait_status(
        &base,
        |snap| {
            snap["ingest"]["publishing"] == true
                && names.iter().all(|name| {
                    let row = snap["destinations"]
                        .as_array()
                        .and_then(|rows| rows.iter().find(|row| row["name"] == *name));
                    row.is_some_and(|row| {
                        row["state"] == "live" && row["bitrate"].as_u64().unwrap_or(0) > 0
                    })
                })
        },
        Duration::from_secs(20),
    );
    assert_no_keys(&snap.to_string(), &keys);
    let publish_status = publisher.wait_timeout(Duration::from_secs(30));
    stop_bot(&mut bot);
    let mut sink_status = Vec::new();
    for sink in &mut sinks {
        sink_status.push(sink.wait_timeout(Duration::from_secs(20)));
    }
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nstatus:\n{snap}",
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
        assert_playable(&dir.join(files[index]), &context);
    }
}

#[test]
fn dashboard_backoff_when_a_sink_dies_then_live_again() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-backoff");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&dir).unwrap();
    let keys = [
        "dash-back-one-aa11c0e74b18001",
        "dash-back-two-bb22c0e74b18002",
        "dash-back-three-cc33c0e74b18003",
    ];
    let ports: Vec<u16> = (0..3).map(|_| free_port()).collect();
    for file in ["b0.flv", "b1.flv", "b2.flv", "b2b.flv"] {
        let _ = fs::remove_file(dir.join(file));
    }
    let urls: Vec<String> = ports
        .iter()
        .zip(keys)
        .map(|(port, key)| format!("rtmp://127.0.0.1:{port}/live/{key}"))
        .collect();
    let mut sinks: Vec<Proc> = urls
        .iter()
        .zip(["b0.flv", "b1.flv", "b2.flv"])
        .map(|(url, file)| spawn_listening_sink(&dir, file, url, "80"))
        .collect();
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let mut bot = bot;
    let base = dashboard_base(&mut bot);
    for (index, key) in keys.iter().enumerate() {
        let resp = add_dest(
            &base,
            &format!("d{index}"),
            &format!("rtmp://127.0.0.1:{}/live", ports[index]),
            key,
        );
        assert_eq!(resp.status, 201, "{}", resp.body);
    }
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "50");
    wait_status(
        &base,
        |snap| {
            ["d0", "d1", "d2"].iter().all(|name| {
                let row = dest(snap, name);
                row["state"] == "live" && row["bitrate"].as_u64().unwrap_or(0) > 0
            })
        },
        Duration::from_secs(20),
    );
    sinks[2].stop();
    let down = wait_status(
        &base,
        |snap| {
            let failed = dest(snap, "d2");
            let error = failed["last_error"].as_str().unwrap_or("");
            failed["state"] == "backoff"
                && !error.is_empty()
                && dest(snap, "d0")["state"] == "live"
                && dest(snap, "d1")["state"] == "live"
        },
        Duration::from_secs(15),
    );
    assert_no_keys(&down.to_string(), &keys);
    let mut restarted = spawn_listening_sink(&dir, "b2b.flv", &urls[2], "40");
    let back = wait_status(
        &base,
        |snap| {
            let row = dest(snap, "d2");
            row["state"] == "live"
                && row["bitrate"].as_u64().unwrap_or(0) > 0
                && dest(snap, "d0")["state"] == "live"
                && dest(snap, "d1")["state"] == "live"
        },
        Duration::from_secs(20),
    );
    assert_no_keys(&back.to_string(), &keys);
    wait_len(&dir.join("b2b.flv"), 20_000, Duration::from_secs(15));
    let _ = publisher.wait_timeout(Duration::from_secs(60));
    stop_bot(&mut bot);
    let _ = restarted.wait_timeout(Duration::from_secs(15));
    assert_playable(
        &dir.join("b2b.flv"),
        &format!("streambot:\n{}", bot.stderr()),
    );
}

#[test]
fn dashboard_toggle_disables_one_destination() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-toggle");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&dir).unwrap();
    let key0 = "dash-toggle-one-19aa77c310b4e001";
    let key1 = "dash-toggle-two-19aa77c310b4e002";
    let port0 = free_port();
    let port1 = free_port();
    for file in ["t0.flv", "t1.flv", "t0b.flv"] {
        let _ = fs::remove_file(dir.join(file));
    }
    let url0 = format!("rtmp://127.0.0.1:{port0}/live/{key0}");
    let url1 = format!("rtmp://127.0.0.1:{port1}/live/{key1}");
    let mut sink0 = spawn_listening_sink(&dir, "t0.flv", &url0, "80");
    let mut sink1 = spawn_listening_sink(&dir, "t1.flv", &url1, "80");
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let mut bot = bot;
    let base = dashboard_base(&mut bot);
    let added = add_dest(
        &base,
        "left",
        &format!("rtmp://127.0.0.1:{port0}/live"),
        key0,
    );
    assert_eq!(added.status, 201, "{}", added.body);
    let id = serde_json::from_str::<serde_json::Value>(&added.body).unwrap()["id"]
        .as_u64()
        .unwrap();
    let other = add_dest(
        &base,
        "right",
        &format!("rtmp://127.0.0.1:{port1}/live"),
        key1,
    );
    assert_eq!(other.status, 201, "{}", other.body);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "40");
    wait_status(
        &base,
        |snap| dest(snap, "left")["state"] == "live" && dest(snap, "right")["state"] == "live",
        Duration::from_secs(20),
    );
    let off = serde_json::json!({ "enabled": false }).to_string();
    let resp = http_call(
        "POST",
        &format!("{base}/api/destinations/{id}/enabled"),
        None,
        Some(&off),
        &[],
    );
    assert_eq!(resp.status, 204, "{}", resp.body);
    let disabled = wait_status(
        &base,
        |snap| {
            let left = dest(snap, "left");
            left["state"] == "disabled"
                && left["enabled"] == false
                && dest(snap, "right")["state"] == "live"
        },
        Duration::from_secs(10),
    );
    assert_no_keys(&disabled.to_string(), &[key0, key1]);
    let out0 = dir.join("t0.flv");
    let stalled = wait_quiet(&out0, &mut sink0, Duration::from_secs(8));
    let mid1 = file_len(&dir.join("t1.flv"));
    assert!(
        wait_until(
            || file_len(&dir.join("t1.flv")) > mid1 + 8_000,
            Duration::from_secs(8),
        ),
        "the other destination stalled"
    );
    assert!(
        file_len(&out0) <= stalled + 1_000,
        "disabled destination kept growing"
    );
    sink0.stop();
    let mut sink0b = spawn_listening_sink(&dir, "t0b.flv", &url0, "40");
    let on = serde_json::json!({ "enabled": true }).to_string();
    let resp = http_call(
        "POST",
        &format!("{base}/api/destinations/{id}/enabled"),
        None,
        Some(&on),
        &[],
    );
    assert_eq!(resp.status, 204, "{}", resp.body);
    wait_status(
        &base,
        |snap| dest(snap, "left")["state"] == "live" && dest(snap, "left")["enabled"] == true,
        Duration::from_secs(20),
    );
    wait_len(&dir.join("t0b.flv"), 20_000, Duration::from_secs(20));
    let _ = publisher.wait_timeout(Duration::from_secs(50));
    stop_bot(&mut bot);
    let _ = sink1.wait_timeout(Duration::from_secs(15));
    let _ = sink0b.wait_timeout(Duration::from_secs(15));
    let context = format!("streambot:\n{}", bot.stderr());
    assert_playable(&dir.join("t0b.flv"), &context);
    assert_playable(&dir.join("t1.flv"), &context);
}

#[test]
fn dashboard_stop_drops_destinations_and_keeps_ingest() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-stop");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&dir).unwrap();
    let key = "dash-stop-key-77c31aa04e19b001";
    let port = free_port();
    let _ = fs::remove_file(dir.join("stop.flv"));
    let _ = fs::remove_file(dir.join("stop2.flv"));
    let url = format!("rtmp://127.0.0.1:{port}/live/{key}");
    let mut sink = spawn_listening_sink(&dir, "stop.flv", &url, "70");
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let base = dashboard_base(&mut bot);
    let added = add_dest(&base, "only", &format!("rtmp://127.0.0.1:{port}/live"), key);
    assert_eq!(added.status, 201, "{}", added.body);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "36");
    wait_status(
        &base,
        |snap| {
            snap["ingest"]["publishing"] == true
                && dest(snap, "only")["state"] == "live"
                && dest(snap, "only")["bitrate"].as_u64().unwrap_or(0) > 0
        },
        Duration::from_secs(20),
    );
    let stop = serde_json::json!({ "relaying": false }).to_string();
    let resp = http_call("POST", &format!("{base}/api/relay"), None, Some(&stop), &[]);
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert!(resp.body.contains("\"relaying\":false"), "{}", resp.body);
    let stopped = wait_status(
        &base,
        |snap| {
            snap["relaying"] == false
                && snap["ingest"]["publishing"] == true
                && dest(snap, "only")["enabled"] == true
                && dest(snap, "only")["state"] != "live"
        },
        Duration::from_secs(10),
    );
    assert_eq!(dest(&stopped, "only")["state"], "disabled");
    let stalled = wait_quiet(&dir.join("stop.flv"), &mut sink, Duration::from_secs(8));
    let grew = wait_until(
        || file_len(&dir.join("stop.flv")) > stalled + 1_000,
        Duration::from_secs(1),
    );
    assert!(!grew, "stopped relay kept writing");
    sink.stop();
    let mut sink2 = spawn_listening_sink(&dir, "stop2.flv", &url, "30");
    let start = serde_json::json!({ "relaying": true }).to_string();
    let resp = http_call(
        "POST",
        &format!("{base}/api/relay"),
        None,
        Some(&start),
        &[],
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    wait_status(
        &base,
        |snap| {
            snap["relaying"] == true
                && dest(snap, "only")["state"] == "live"
                && dest(snap, "only")["bitrate"].as_u64().unwrap_or(0) > 0
        },
        Duration::from_secs(20),
    );
    wait_len(&dir.join("stop2.flv"), 20_000, Duration::from_secs(15));
    let _ = publisher.wait_timeout(Duration::from_secs(45));
    stop_bot(&mut bot);
    let _ = sink2.wait_timeout(Duration::from_secs(15));
    assert_playable(
        &dir.join("stop2.flv"),
        &format!("streambot:\n{}", bot.stderr()),
    );
}

#[test]
fn dashboard_never_exposes_stream_keys() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-redact");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&dir).unwrap();
    let live_key = "dash-trace-live-6b1d0e44c9aa8811";
    let dead_key = "dash-trace-dead-a83f57c012bb2299";
    let replaced = "dash-trace-next-91c4e0aa7781bb00";
    let preset_key = "dash-trace-preset-c0ffee77aa19b001";
    let sink_port = free_port();
    let dead_port = closed_port();
    let _ = fs::remove_file(dir.join("redact.flv"));
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/{live_key}");
    let mut sink = spawn_listening_sink(&dir, "redact.flv", &sink_url, "30");
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[("RUST_LOG", "trace")]);
    let base = dashboard_base(&mut bot);
    let keys = [live_key, dead_key, replaced, preset_key];
    for (name, port, key) in [
        ("saved-live", sink_port, live_key),
        ("saved-dead", dead_port, dead_key),
    ] {
        let resp = add_dest(&base, name, &format!("rtmp://127.0.0.1:{port}/live"), key);
        assert_eq!(resp.status, 201, "{}", resp.body);
        assert_no_keys(&resp.raw, &keys);
        assert_no_keys(&resp.body, &keys);
    }
    let preset_body = serde_json::json!({
        "name": "saved-preset",
        "preset": "kick",
        "url": format!("rtmp://127.0.0.1:{dead_port}/live"),
        "key": preset_key
    })
    .to_string();
    let preset_resp = http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&preset_body),
        &[],
    );
    assert_eq!(preset_resp.status, 201, "{}", preset_resp.body);
    assert!(
        preset_resp
            .body
            .contains(&format!("rtmp://127.0.0.1:{dead_port}/live")),
        "{}",
        preset_resp.body
    );
    assert_no_keys(&preset_resp.raw, &keys);
    assert_no_keys(&preset_resp.body, &keys);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
    wait_status(
        &base,
        |snap| dest(snap, "saved-dead")["state"] == "backoff",
        Duration::from_secs(15),
    );
    let id = {
        let list = http_call("GET", &format!("{base}/api/destinations"), None, None, &[]);
        assert_eq!(list.status, 200, "{}", list.body);
        assert_no_keys(&list.raw, &keys);
        serde_json::from_str::<serde_json::Value>(&list.body).unwrap()["destinations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "saved-dead")
            .unwrap()["id"]
            .as_u64()
            .unwrap()
    };
    let key_body = serde_json::json!({ "key": replaced }).to_string();
    let replaced_resp = http_call(
        "POST",
        &format!("{base}/api/destinations/{id}/key"),
        None,
        Some(&key_body),
        &[],
    );
    assert_eq!(replaced_resp.status, 204, "{}", replaced_resp.body);
    assert_no_keys(&replaced_resp.raw, &keys);
    let page = http_call("GET", &format!("{base}/"), None, None, &[]);
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("streambot"), "{}", page.body);
    assert!(page.body.contains("id=\"preset\""), "{}", page.body);
    assert!(
        !page.body.contains("a.rtmps.youtube.com"),
        "preset urls are hardcoded in the page\n{}",
        page.body
    );
    let preset_list = http_call("GET", &format!("{base}/api/presets"), None, None, &[]);
    assert_eq!(preset_list.status, 200, "{}", preset_list.body);
    assert!(
        preset_list.body.contains("a.rtmps.youtube.com"),
        "{}",
        preset_list.body
    );
    assert_no_keys(&preset_list.raw, &keys);
    let status = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
    assert_eq!(status.status, 200, "{}", status.body);
    let list = http_call("GET", &format!("{base}/api/destinations"), None, None, &[]);
    assert_eq!(list.status, 200, "{}", list.body);
    let events = read_sse(
        &format!("{base}/api/events"),
        None,
        Duration::from_millis(1500),
    );
    assert!(
        events.contains("data:"),
        "live update stream was empty\n{events}"
    );
    let combined = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        page.raw, status.raw, list.raw, events, page.body, preset_list.raw
    );
    assert_no_keys(&combined, &keys);
    let _ = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    let (stdout, stderr) = bot.finish();
    assert_no_keys(&format!("{stdout}{stderr}"), &keys);
    assert!(!data_dir_contains_key(&data, live_key));
    assert!(!data_dir_contains_key(&data, dead_key));
    assert!(!data_dir_contains_key(&data, replaced));
    assert!(!data_dir_contains_key(&data, preset_key));
}

#[test]
fn dashboard_token_required_off_loopback() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-token");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&data).unwrap();
    let bin = env!("CARGO_BIN_EXE_streambot");
    let refused = [
        "--data-dir".to_string(),
        data.display().to_string(),
        "--listen".to_string(),
        "127.0.0.1:0".to_string(),
        "--http".to_string(),
        "0.0.0.0:8080".to_string(),
        "--dest".to_string(),
        "rtmp://127.0.0.1:9/live/ignored".to_string(),
    ];
    let refs: Vec<&str> = refused.iter().map(String::as_str).collect();
    let mut bot = Proc::spawn(bin, &refs, &dir);
    let status = bot.wait_timeout(Duration::from_secs(5));
    assert!(
        !status.success(),
        "non-loopback bind without a token started"
    );
    let _ = wait_until(
        || bot.stderr().contains("non-loopback"),
        Duration::from_secs(2),
    );
    let err = bot.stderr();
    assert!(
        err.contains("non-loopback") && err.contains("dashboard-token"),
        "{err}"
    );

    let token = "dash-token-5f03aa91c0e74b18";
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let args = [
        "--data-dir".to_string(),
        data.display().to_string(),
        "--listen".to_string(),
        listen,
        "--http".to_string(),
        "0.0.0.0:0".to_string(),
        "--dashboard-token".to_string(),
        token.to_string(),
        "--dest".to_string(),
        "rtmp://127.0.0.1:9/live/not-the-dashboard-token".to_string(),
    ];
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut bot = spawn_bound(port, || Proc::spawn(bin, &refs, &dir));
    let base = dashboard_base(&mut bot);
    let denied = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
    assert_eq!(denied.status, 401, "{}", denied.body);
    assert!(!denied.raw.contains(token), "{}", denied.raw);
    let events = http_call("GET", &format!("{base}/api/events"), None, None, &[]);
    assert_eq!(events.status, 401, "{}", events.body);
    let page = http_call("GET", &format!("{base}/"), None, None, &[]);
    assert_eq!(page.status, 200, "{}", page.body);
    let wrong = http_call(
        "GET",
        &format!("{base}/api/status"),
        Some("nope"),
        None,
        &[],
    );
    assert_eq!(wrong.status, 401, "{}", wrong.body);
    let ok = http_call("GET", &format!("{base}/api/status"), Some(token), None, &[]);
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert!(!ok.raw.contains(token), "{}", ok.raw);
    let (stdout, stderr) = bot.finish();
    assert!(
        !format!("{stdout}{stderr}").contains(token),
        "{stdout}{stderr}"
    );
}

#[test]
fn dashboard_rejects_cross_origin_writes() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-origin");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&dir).unwrap();
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let base = dashboard_base(&mut bot);
    let key = "cross-origin-key-aa11bb22cc33dd44";
    let body = serde_json::json!({
        "name": "one",
        "url": "rtmp://127.0.0.1:9/live",
        "key": key
    })
    .to_string();
    let evil = http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&body),
        &[("Origin", "https://evil.example")],
    );
    assert_eq!(evil.status, 403, "{}", evil.body);
    assert_no_keys(&evil.raw, &[key]);
    let ok = http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&body),
        &[],
    );
    assert_eq!(ok.status, 201, "{}", ok.body);
    let id = serde_json::from_str::<serde_json::Value>(&ok.body).unwrap()["id"]
        .as_u64()
        .unwrap();
    let blocked = http_call(
        "DELETE",
        &format!("{base}/api/destinations/{id}"),
        None,
        None,
        &[("Sec-Fetch-Site", "cross-site")],
    );
    assert_eq!(blocked.status, 403, "{}", blocked.body);
    let host = base.trim_start_matches("http://");
    let origin = format!("http://{host}");
    let second = serde_json::json!({
        "name": "two",
        "url": "rtmps://live.example/app",
        "key": key
    })
    .to_string();
    let same = http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&second),
        &[("Origin", origin.as_str())],
    );
    assert_eq!(same.status, 201, "{}", same.body);
    assert!(
        same.body.contains("rtmps://live.example:443/app"),
        "{}",
        same.body
    );
    assert_no_keys(&same.raw, &[key]);
    let read = http_call(
        "GET",
        &format!("{base}/api/status"),
        None,
        None,
        &[("Origin", "https://evil.example")],
    );
    assert_eq!(read.status, 200, "{}", read.body);
    let list = http_call("GET", &format!("{base}/api/destinations"), None, None, &[]);
    assert_eq!(list.status, 200, "{}", list.body);
    let rows = serde_json::from_str::<serde_json::Value>(&list.body).unwrap();
    assert_eq!(rows["destinations"].as_array().unwrap().len(), 2);
    assert_no_keys(&list.raw, &[key]);
}

#[test]
fn dashboard_rejects_foreign_host_and_requires_token_on_writes() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dash-host");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&data).unwrap();
    let listen = format!("127.0.0.1:{}", free_port());
    let mut bot = spawn_saved(
        &dir,
        &listen,
        &data,
        &[],
        &[("STREAMBOT_ALLOWED_HOSTS", "lan.example")],
    );
    let base = dashboard_base(&mut bot);
    let port: u16 = base.rsplit_once(':').unwrap().1.parse().unwrap();
    let addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let foreign = format!("attacker.example:{port}");
    let key = "host-allow-key-44c0aa19e0b1";
    let body = serde_json::json!({
        "name": "one",
        "url": "rtmp://127.0.0.1:9/live",
        "key": key
    })
    .to_string();
    let rejected: &[(&str, &str, Option<&str>)] = &[
        ("GET", "/", None),
        ("GET", "/favicon.svg", None),
        ("GET", "/area-capture.js", None),
        ("GET", "/assets/tokens.css", None),
        ("GET", "/api/status", None),
        ("GET", "/api/events", None),
        ("GET", "/api/ingest-key", None),
        ("POST", "/api/destinations", Some(body.as_str())),
        (
            "POST",
            "/api/destinations/cli-1/enabled",
            Some(r#"{"enabled":false}"#),
        ),
        (
            "POST",
            "/api/destinations/cli-1/key",
            Some(r#"{"key":"x"}"#),
        ),
        ("DELETE", "/api/destinations/cli-1", None),
        ("POST", "/api/whip", Some("v=0")),
        ("DELETE", "/api/whip", None),
    ];
    for (method, path, req_body) in rejected {
        let resp = http_host(addr, method, path, &foreign, None, *req_body, &[]);
        assert_eq!(resp.status, 421, "{method} {path}: {}", resp.body);
        assert!(
            resp.body.contains("unrecognized host"),
            "{method} {path}: {}",
            resp.body
        );
        assert_no_keys(&resp.raw, &[key]);
    }

    let local = format!("127.0.0.1:{port}");
    let local_page = http_host(addr, "GET", "/", &local, None, None, &[]);
    assert_eq!(local_page.status, 200, "{}", local_page.body);
    assert!(
        local_page.body.contains("Stream Bot"),
        "{}",
        local_page.body
    );
    let named = format!("localhost:{port}");
    let named_page = http_host(addr, "GET", "/", &named, None, None, &[]);
    assert_eq!(named_page.status, 200, "{}", named_page.body);
    let status = http_host(addr, "GET", "/api/status", &named, None, None, &[]);
    assert_eq!(status.status, 200, "{}", status.body);
    let shown = http_host(addr, "GET", "/api/ingest-key", &local, None, None, &[]);
    assert_eq!(shown.status, 200, "{}", shown.body);
    let asset = http_host(addr, "GET", "/assets/tokens.css", &named, None, None, &[]);
    assert_eq!(asset.status, 200, "{}", asset.body);
    let lan = format!("lan.example:{port}");
    let lan_page = http_host(addr, "GET", "/", &lan, None, None, &[]);
    assert_eq!(lan_page.status, 200, "{}", lan_page.body);
    let wrong_port = http_host(addr, "GET", "/", "lan.example:1", None, None, &[]);
    assert_eq!(wrong_port.status, 421, "{}", wrong_port.body);

    let evil = http_host(
        addr,
        "POST",
        "/api/destinations",
        &local,
        None,
        Some(&body),
        &[("Origin", "https://evil.example")],
    );
    assert_eq!(evil.status, 403, "{}", evil.body);
    assert_no_keys(&evil.raw, &[key]);
    let cli = http_host(
        addr,
        "POST",
        "/api/destinations/cli-1/enabled",
        &local,
        None,
        Some(r#"{"enabled":false}"#),
        &[],
    );
    assert_eq!(cli.status, 409, "{}", cli.body);
    assert!(
        cli.body
            .contains("command-line destinations cannot be changed"),
        "{}",
        cli.body
    );
    stop_bot(&mut bot);

    let token = "dash-write-token-91aa07c4e0b1";
    let listen = format!("127.0.0.1:{}", free_port());
    let mut bot = spawn_saved(
        &dir,
        &listen,
        &data,
        &[],
        &[("STREAMBOT_DASHBOARD_TOKEN", token)],
    );
    let base = dashboard_base(&mut bot);
    let port: u16 = base.rsplit_once(':').unwrap().1.parse().unwrap();
    let addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let host = format!("127.0.0.1:{port}");
    let foreign = format!("attacker.example:{port}");
    let authed_foreign = http_host(
        addr,
        "POST",
        "/api/destinations",
        &foreign,
        Some(token),
        Some(&body),
        &[],
    );
    assert_eq!(authed_foreign.status, 421, "{}", authed_foreign.body);
    assert!(
        !authed_foreign.raw.contains(token),
        "{}",
        authed_foreign.raw
    );

    let denied = http_host(
        addr,
        "POST",
        "/api/destinations",
        &host,
        None,
        Some(&body),
        &[],
    );
    assert_eq!(denied.status, 401, "{}", denied.body);
    assert!(!denied.raw.contains(token), "{}", denied.raw);
    let added = http_host(
        addr,
        "POST",
        "/api/destinations",
        &host,
        Some(token),
        Some(&body),
        &[],
    );
    assert_eq!(added.status, 201, "{}", added.body);
    assert_no_keys(&added.raw, &[key]);
    let id = serde_json::from_str::<serde_json::Value>(&added.body).unwrap()["id"]
        .as_u64()
        .unwrap();

    let enabled = r#"{"enabled":false}"#;
    let enabled_path = format!("/api/destinations/{id}/enabled");
    let denied_enabled = http_host(addr, "POST", &enabled_path, &host, None, Some(enabled), &[]);
    assert_eq!(denied_enabled.status, 401, "{}", denied_enabled.body);
    let ok_enabled = http_host(
        addr,
        "POST",
        &enabled_path,
        &host,
        Some(token),
        Some(enabled),
        &[],
    );
    assert_eq!(ok_enabled.status, 204, "{}", ok_enabled.body);

    let replaced = "host-allow-key-replaced-91aa";
    let key_body = format!(r#"{{"key":"{replaced}"}}"#);
    let key_path = format!("/api/destinations/{id}/key");
    let denied_key = http_host(addr, "POST", &key_path, &host, None, Some(&key_body), &[]);
    assert_eq!(denied_key.status, 401, "{}", denied_key.body);
    let ok_key = http_host(
        addr,
        "POST",
        &key_path,
        &host,
        Some(token),
        Some(&key_body),
        &[],
    );
    assert_eq!(ok_key.status, 204, "{}", ok_key.body);
    assert_no_keys(&ok_key.raw, &[replaced]);

    let relay = r#"{"relaying":false}"#;
    let denied_relay = http_host(addr, "POST", "/api/relay", &host, None, Some(relay), &[]);
    assert_eq!(denied_relay.status, 401, "{}", denied_relay.body);
    let ok_relay = http_host(
        addr,
        "POST",
        "/api/relay",
        &host,
        Some(token),
        Some(relay),
        &[],
    );
    assert_eq!(ok_relay.status, 200, "{}", ok_relay.body);
    assert!(ok_relay.body.contains("false"), "{}", ok_relay.body);

    let delete_path = format!("/api/destinations/{id}");
    let denied_delete = http_host(addr, "DELETE", &delete_path, &host, None, None, &[]);
    assert_eq!(denied_delete.status, 401, "{}", denied_delete.body);
    let ok_delete = http_host(addr, "DELETE", &delete_path, &host, Some(token), None, &[]);
    assert_eq!(ok_delete.status, 204, "{}", ok_delete.body);

    let (stdout, stderr) = bot.finish();
    let logs = format!("{stdout}{stderr}");
    assert!(!logs.contains(token), "{logs}");
    assert_no_keys(&logs, &[key, replaced]);
}

#[test]
fn presets_fill_a_fixed_server_and_hide_the_key() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("presets");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&data);
    fs::create_dir_all(&dir).unwrap();
    let listen = format!("127.0.0.1:{}", free_port());
    let mut bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let base = dashboard_base(&mut bot);
    let listed = http_call("GET", &format!("{base}/api/presets"), None, None, &[]);
    assert_eq!(listed.status, 200, "{}", listed.body);
    let presets: serde_json::Value = serde_json::from_str(&listed.body).unwrap();
    let rows = presets["presets"].as_array().unwrap();
    let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
    assert_eq!(
        ids,
        ["youtube", "twitch", "kick", "x", "linkedin", "facebook", "custom"]
    );
    let youtube = rows.iter().find(|row| row["id"] == "youtube").unwrap();
    assert_eq!(youtube["url"], "rtmps://a.rtmps.youtube.com:443/live2");
    assert!(youtube["server_label"].is_null());
    let kick = rows.iter().find(|row| row["id"] == "kick").unwrap();
    assert!(kick["url"].is_null());
    assert_eq!(kick["server_label"], "Stream URL");
    let facebook = rows.iter().find(|row| row["id"] == "facebook").unwrap();
    assert_eq!(facebook["url"], "rtmps://rtmp-api.facebook.com:443/rtmp");
    let twitch = rows.iter().find(|row| row["id"] == "twitch").unwrap();
    assert_eq!(
        twitch["url"],
        "rtmps://ingest.global-contribute.live-video.net:443/app"
    );

    let key = "preset-fixed-key-19aa77c310b4e0ff";
    let body = serde_json::json!({
        "name": "YouTube",
        "preset": "youtube",
        "key": key
    })
    .to_string();
    let added = http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&body),
        &[],
    );
    assert_eq!(added.status, 201, "{}", added.body);
    assert!(
        added.body.contains("rtmps://a.rtmps.youtube.com:443/live2"),
        "{}",
        added.body
    );
    assert_no_keys(&added.raw, &[key]);
    let missing = serde_json::json!({
        "name": "Kick",
        "preset": "kick",
        "key": key
    })
    .to_string();
    let rejected = http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&missing),
        &[],
    );
    assert_eq!(rejected.status, 400, "{}", rejected.body);
    assert!(rejected.body.contains("Stream URL"), "{}", rejected.body);
    assert_no_keys(&rejected.raw, &[key]);
    let page = http_call("GET", &format!("{base}/"), None, None, &[]);
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("id=\"preset\""), "{}", page.body);
    assert!(!page.body.contains("a.rtmps.youtube.com"), "{}", page.body);
    assert_no_keys(&page.raw, &[key]);
    let list = http_call("GET", &format!("{base}/api/destinations"), None, None, &[]);
    assert_eq!(list.status, 200, "{}", list.body);
    assert_no_keys(&list.raw, &[key]);
    assert!(!data_dir_contains_key(&data, key));
}

#[test]
fn cli_dest_key_from_the_environment_is_not_in_argv() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli-env-key");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::remove_file(dir.join("sink.flv"));
    let key = "env-key,with-comma-91c4e0aa";
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/{key}");
    let mut sink = spawn_listening_sink(&dir, "sink.flv", &sink_url, "30");
    let ingest = free_port();
    let listen = format!("127.0.0.1:{ingest}");
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();
    let server = format!("local=rtmp://127.0.0.1:{sink_port}/live");
    let args = bot_args(&listen, &data, &[server]);
    assert!(
        !args.iter().any(|arg| arg.contains(key)),
        "test put the key on the command line"
    );
    let bin = env!("CARGO_BIN_EXE_streambot");
    let port = listen_port(&listen);
    let refs: Vec<String> = args.clone();
    let mut bot = spawn_bound(port, || {
        let argv: Vec<&str> = refs.iter().map(String::as_str).collect();
        Proc::spawn_env(bin, &argv, &dir, &[("STREAMBOT_DEST_LOCAL_KEY", key)])
    });
    let cmdline = fs::read(format!("/proc/{}/cmdline", bot.id())).unwrap();
    assert!(
        !cmdline
            .windows(key.len())
            .any(|window| window == key.as_bytes()),
        "stream key is in process argv"
    );
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let (stdout, stderr) = bot.finish();
    let logs = format!("{stdout}{stderr}");
    let context = format!(
        "streambot:\n{logs}\npublish:\n{}\nsink:\n{}",
        publisher.stderr(),
        sink.stderr()
    );
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(sink_status.success(), "ffmpeg sink failed\n{context}");
    assert_playable(&dir.join("sink.flv"), &context);
    assert!(
        !logs.contains(key),
        "stream key leaked in streambot logs\n{logs}"
    );
    assert!(
        !data_dir_contains_key(&data, key),
        "environment stream key was written under {}",
        data.display()
    );
}

#[test]
fn stored_and_cli_destinations_keep_separate_status_rows() {
    let _guard = ffmpeg_lock();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("split-ids");
    let data = dir.join("data");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let saved_key = "split-saved-key-4c91e0aa77b31f58";
    let cli_key = "split-cli-key-91aa04e7c3b218d0";
    let saved_port = free_port();
    let cli_port = free_port();
    let ingest = free_port();
    {
        let store = Store::open(&data).unwrap();
        store
            .add(
                "saved",
                &format!("rtmp://127.0.0.1:{saved_port}/live"),
                Secret::new(saved_key),
            )
            .unwrap();
    }
    let saved_path = dir.join("saved.flv");
    let cli_path = dir.join("cli.flv");
    let saved_url = format!("rtmp://127.0.0.1:{saved_port}/live/{saved_key}");
    let cli_url = format!("rtmp://127.0.0.1:{cli_port}/live/{cli_key}");
    let mut saved_sink = spawn_listening_sink(&dir, "saved.flv", &saved_url, "60");
    let mut cli_sink = spawn_listening_sink(&dir, "cli.flv", &cli_url, "60");
    let listen = format!("127.0.0.1:{ingest}");
    let cli_arg = format!("local=rtmp://127.0.0.1:{cli_port}/live");
    let mut bot = spawn_saved(
        &dir,
        &listen,
        &data,
        &[cli_arg],
        &[("STREAMBOT_DEST_LOCAL_KEY", cli_key)],
    );
    let base = dashboard_base(&mut bot);
    let denied = http_call(
        "DELETE",
        &format!("{base}/api/destinations/cli-1"),
        None,
        None,
        &[],
    );
    assert_eq!(denied.status, 409, "{}", denied.body);
    assert!(
        denied
            .body
            .contains("command-line destinations cannot be changed"),
        "{}",
        denied.body
    );
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "40");
    let live = wait_status(
        &base,
        |snap| {
            snap["destinations"]
                .as_array()
                .is_some_and(|rows| rows.len() == 2)
                && dest(snap, "saved")["state"] == "live"
                && dest(snap, "local")["state"] == "live"
                && dest(snap, "saved")["id"].as_u64() == Some(1)
                && dest(snap, "local")["id"] == "cli-1"
        },
        Duration::from_secs(20),
    );
    assert_no_keys(&live.to_string(), &[saved_key, cli_key]);
    wait_len(&saved_path, 20_000, Duration::from_secs(8));
    wait_len(&cli_path, 20_000, Duration::from_secs(8));
    cli_sink.stop();
    let after = wait_status(
        &base,
        |snap| {
            dest(snap, "local")["state"] == "backoff"
                && dest(snap, "saved")["state"] == "live"
                && dest(snap, "saved")["id"].as_u64() == Some(1)
                && dest(snap, "local")["id"] == "cli-1"
        },
        Duration::from_secs(20),
    );
    let publish_status = publisher.wait_timeout(Duration::from_secs(50));
    stop_bot(&mut bot);
    let saved_status = saved_sink.wait_timeout(Duration::from_secs(20));
    let context = format!(
        "streambot:\n{}\npublish:\n{}\nsaved sink:\n{}\ncli sink:\n{}\nlive:\n{live}\nafter:\n{after}",
        bot.stderr(),
        publisher.stderr(),
        saved_sink.stderr(),
        cli_sink.stderr()
    );
    assert_no_keys(&context, &[saved_key, cli_key]);
    assert!(publish_status.success(), "ffmpeg publish failed\n{context}");
    assert!(saved_status.success(), "saved sink failed\n{context}");
    assert_playable(&saved_path, &context);
    assert_playable(&cli_path, &context);
    assert!(
        !data_dir_contains_key(&data, cli_key),
        "command-line key was written under {}",
        data.display()
    );
}
