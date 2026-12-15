use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use streambot::{Secret, Store};

struct Proc {
    child: Option<Child>,
    stderr: Arc<Mutex<String>>,
    stdout: Option<BufReader<std::process::ChildStdout>>,
    reader: Option<JoinHandle<()>>,
}

impl Proc {
    fn spawn(program: &str, args: &[&str], dir: &Path) -> Self {
        Self::spawn_env(program, args, dir, &[])
    }

    fn spawn_env(program: &str, args: &[&str], dir: &Path, env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .unwrap_or_else(|err| panic!("spawn {program}: {err}"));
        let stderr = Arc::new(Mutex::new(String::new()));
        let pipe = child.stderr.take().unwrap();
        let sink = Arc::clone(&stderr);
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => sink.lock().expect("stderr").push_str(&line),
                    Err(_) => break,
                }
            }
        });
        Self {
            stdout: Some(BufReader::new(child.stdout.take().unwrap())),
            child: Some(child),
            stderr,
            reader: Some(reader),
        }
    }

    fn read_line(&mut self) -> String {
        let mut line = String::new();
        self.stdout
            .as_mut()
            .unwrap()
            .read_line(&mut line)
            .expect("stdout");
        line
    }

    fn try_exited(&mut self) -> bool {
        self.child
            .as_mut()
            .unwrap()
            .try_wait()
            .expect("wait")
            .is_some()
    }

    fn wait_timeout(&mut self, limit: Duration) -> std::process::ExitStatus {
        let child = self.child.as_mut().unwrap();
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().expect("wait") {
                return status;
            }
            if start.elapsed() > limit {
                let _ = child.kill();
                return child.wait().expect("wait after kill");
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr").clone()
    }

    /// Stop the process and return stdout that was not already read, plus stderr.
    fn finish(&mut self) -> (String, String) {
        self.stop();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let stderr = self.stderr();
        let mut stdout = String::new();
        if let Some(mut pipe) = self.stdout.take() {
            let _ = pipe.read_to_string(&mut stdout);
        }
        (stdout, stderr)
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stop();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn ffmpeg_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn wait_len(path: &Path, min: u64, limit: Duration) -> u64 {
    let start = Instant::now();
    loop {
        let len = file_len(path);
        if len >= min {
            return len;
        }
        if start.elapsed() > limit {
            panic!("{} stayed at {len} bytes", path.display());
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn spawn_sink(dir: &Path, file: &str, url: &str, timeout: &str) -> Proc {
    Proc::spawn(
        "ffmpeg",
        &[
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-timeout",
            timeout,
            "-listen",
            "1",
            "-tcp_nodelay",
            "1",
            "-i",
            url,
            "-c",
            "copy",
            "-flush_packets",
            "1",
            "-y",
            file,
        ],
        dir,
    )
}

fn spawn_listening_sink(dir: &Path, file: &str, url: &str, timeout: &str) -> Proc {
    let start = Instant::now();
    loop {
        let mut sink = spawn_sink(dir, file, url, timeout);
        thread::sleep(Duration::from_millis(250));
        if !sink.try_exited() {
            return sink;
        }
        let log = sink.stderr();
        if start.elapsed() > Duration::from_secs(5) {
            panic!("sink did not listen on {url}\n{log}");
        }
    }
}

fn spawn_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
    Proc::spawn(
        "ffmpeg",
        &[
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=640x360:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            seconds,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-b:a",
            "128k",
            "-f",
            "flv",
            url,
        ],
        dir,
    )
}

fn bot_args(listen: &str, data: &Path, dests: &[String]) -> Vec<String> {
    let mut args = vec![
        "--data-dir".to_string(),
        data.display().to_string(),
        "--listen".to_string(),
        listen.to_string(),
    ];
    for dest in dests {
        args.push("--dest".to_string());
        args.push(dest.clone());
    }
    args
}

fn expect_listening(bot: &mut Proc) -> String {
    let listening = bot.read_line();
    assert!(
        listening.starts_with("listening "),
        "streambot did not bind: {listening} {}",
        bot.stderr()
    );
    listening
}

fn spawn_bot(dir: &Path, listen: &str, dests: &[String]) -> Proc {
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();
    spawn_saved(dir, listen, &data, dests, &[])
}

fn spawn_saved(
    dir: &Path,
    listen: &str,
    data: &Path,
    dests: &[String],
    env: &[(&str, &str)],
) -> Proc {
    let args = bot_args(listen, data, dests);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let bin = env!("CARGO_BIN_EXE_streambot");
    let mut bot = Proc::spawn_env(bin, &refs, dir, env);
    let _ = expect_listening(&mut bot);
    bot
}

fn bytes_contain(path: &Path, needle: &str) -> bool {
    fs::read(path)
        .map(|bytes| {
            bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        })
        .unwrap_or(false)
}

fn data_dir_contains_key(dir: &Path, key: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| bytes_contain(&entry.path(), key))
}

fn wait_tcp(port: u16) {
    let start = Instant::now();
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        if start.elapsed() > Duration::from_secs(5) {
            panic!("streambot did not listen on {port}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn assert_playable(path: &Path, context: &str) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,codec_type,width,height",
            "-of",
            "default=noprint_wrappers=1",
            path.to_str().unwrap(),
        ])
        .output()
        .expect("ffprobe");
    let probe_out = String::from_utf8_lossy(&probe.stdout);
    let probe_err = String::from_utf8_lossy(&probe.stderr);
    println!("ffprobe {}:\n{probe_out}{probe_err}", path.display());
    assert!(
        probe.status.success(),
        "ffprobe failed for {}\n{probe_out}{probe_err}\n{context}",
        path.display()
    );
    assert!(
        probe_out.contains("codec_name=h264"),
        "{} has no h264 video\n{probe_out}",
        path.display()
    );
    assert!(
        probe_out.contains("codec_type=video"),
        "{} has no video stream\n{probe_out}",
        path.display()
    );
    assert!(
        probe_out.contains("codec_name=aac"),
        "{} has no aac audio\n{probe_out}",
        path.display()
    );
    assert!(
        probe_out.contains("codec_type=audio"),
        "{} has no audio stream\n{probe_out}",
        path.display()
    );
    let decode = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-i",
            path.to_str().unwrap(),
            "-f",
            "null",
            "-",
        ])
        .output()
        .expect("ffmpeg decode");
    let decode_err = String::from_utf8_lossy(&decode.stderr);
    assert!(
        decode.status.success(),
        "{} is not playable\n{decode_err}\n{probe_out}\n{context}",
        path.display()
    );
    let len = file_len(path);
    assert!(
        len > 20_000,
        "{} is too small ({len} bytes)",
        path.display()
    );
}

fn assert_timestamps_continuous(path: &Path) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
            path.to_str().unwrap(),
        ])
        .output()
        .expect("ffprobe packets");
    let text = String::from_utf8_lossy(&probe.stdout);
    let err = String::from_utf8_lossy(&probe.stderr);
    assert!(
        probe.status.success(),
        "ffprobe packets failed for {}\n{text}{err}",
        path.display()
    );
    let mut prev: Option<f64> = None;
    let mut count = 0usize;
    for line in text.lines() {
        let field = line.split(',').next().unwrap_or("").trim();
        if field.is_empty() || field == "N/A" {
            continue;
        }
        let pts: f64 = field
            .parse()
            .unwrap_or_else(|_| panic!("bad pts {line} in {}", path.display()));
        if let Some(earlier) = prev {
            let gap = pts - earlier;
            assert!(
                gap >= -0.001,
                "timestamp went backwards by {:.3}s at {pts:.3} in {}",
                -gap,
                path.display()
            );
            assert!(
                gap < 1.0,
                "video timestamp gap {gap:.3}s at {pts:.3} in {}",
                path.display()
            );
        }
        prev = Some(pts);
        count += 1;
    }
    assert!(
        count > 60,
        "only {count} video packets in {}",
        path.display()
    );
}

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
    let bot = spawn_bot(&dir, &listen, &[sink_url]);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "10");

    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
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
    let bot = spawn_bot(&dir, &listen, &urls);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");

    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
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
    let bot = spawn_bot(&dir, &listen, &urls);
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
    thread::sleep(Duration::from_secs(2));
    let mid0 = file_len(&out0);
    let mid1 = file_len(&out1);
    thread::sleep(Duration::from_secs(2));
    let later0 = file_len(&out0);
    let later1 = file_len(&out1);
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
    assert!(
        bot.stderr().contains("backoff"),
        "streambot did not back off after the sink died\n{context}"
    );
    assert_playable(&out0, &context);
    assert_playable(&out1, &context);
    assert_playable(&restarted, &context);
    assert_timestamps_continuous(&out0);
    assert_timestamps_continuous(&out1);
}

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
        assert_eq!(saved[0].key.expose(), key);
        assert_eq!(saved[0].url, url);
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
    let bot = spawn_saved(&dir, &listen, &data, &[], &[]);
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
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
    let dead_port = free_port();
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
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "6");
    let start = Instant::now();
    loop {
        let log = bot.stderr();
        if log.contains("backoff") {
            break;
        }
        if start.elapsed() > Duration::from_secs(15) {
            panic!("no connection error was logged\n{log}");
        }
        thread::sleep(Duration::from_millis(200));
    }
    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let (stdout, stderr) = bot.finish();
    let logs = format!("{stdout}{stderr}");
    assert!(
        !logs.contains(live_key) && !logs.contains(dead_key),
        "stream key leaked in streambot logs\n{logs}"
    );
    assert!(
        logs.contains(&format!("rtmp://127.0.0.1:{dead_port}/live")),
        "dead destination url was not logged\n{logs}"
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
    runtime.spawn(async move {
        if let Err(err) = streambot::run(listen, relay_store, Vec::new()).await {
            eprintln!("streambot: {err}");
        }
    });
    wait_tcp(ingest);

    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "45");
    let out0 = dir.join("sink0.flv");
    let out1 = dir.join("sink1.flv");
    wait_len(&out0, 20_000, Duration::from_secs(20));
    wait_len(&out1, 20_000, Duration::from_secs(5));

    store.set_enabled(first.id, false).unwrap();
    let stalled = wait_quiet(&out0, &mut sink0, Duration::from_secs(8));
    let mid1 = file_len(&out1);
    thread::sleep(Duration::from_secs(2));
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
    store.set_enabled(first.id, true).unwrap();
    wait_len(&restarted, 20_000, Duration::from_secs(20));
    assert!(
        file_len(&out1) > later1,
        "destination two stalled after one was enabled again"
    );

    let publish_status = publisher.wait_timeout(Duration::from_secs(55));
    let sink1_status = sink1.wait_timeout(Duration::from_secs(20));
    let sink0_status = sink0b.wait_timeout(Duration::from_secs(20));
    runtime.shutdown_timeout(Duration::from_secs(2));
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
    assert!(store.list().unwrap().iter().all(|dest| dest.enabled));
}

fn wait_quiet(path: &Path, proc: &mut Proc, limit: Duration) -> u64 {
    let start = Instant::now();
    let mut last = file_len(path);
    let mut stable_since = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(200));
        let len = file_len(path);
        if len != last {
            last = len;
            stable_since = Instant::now();
        }
        let settled = stable_since.elapsed() > Duration::from_millis(800);
        if settled && (proc.try_exited() || start.elapsed() > Duration::from_secs(2)) {
            return file_len(path);
        }
        if start.elapsed() > limit {
            panic!(
                "{} kept changing ({} bytes, sink exited: {})",
                path.display(),
                file_len(path),
                proc.try_exited()
            );
        }
    }
}
