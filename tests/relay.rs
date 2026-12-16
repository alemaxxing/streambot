use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use streambot::{Secret, Service, Store, Tls};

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
        const LIMIT: Duration = Duration::from_secs(15);
        let mut stdout = self.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let result = stdout.read_line(&mut line);
            let _ = tx.send((stdout, line, result));
        });
        match rx.recv_timeout(LIMIT) {
            Ok((stdout, line, result)) => {
                self.stdout = Some(stdout);
                result.unwrap_or_else(|err| panic!("stdout: {err}\n{}", self.stderr()));
                line
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!(
                    "stdout produced no line within {LIMIT:?}\n{}",
                    self.stderr()
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("stdout reader stopped\n{}", self.stderr());
            }
        }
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

    fn id(&self) -> u32 {
        self.child.as_ref().expect("child").id()
    }

    fn signal(&self, sig: i32) {
        let pid = i32::try_from(self.id()).expect("pid");
        let rc = unsafe { libc::kill(pid, sig) };
        assert_eq!(rc, 0, "signal {sig} to {pid}");
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Drain stderr before the caller reads it. The pipe closes when the
        // child exits, and the reader thread exits on EOF.
        if let Some(reader) = self.reader.take() {
            join_within(reader, Duration::from_secs(2));
        }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr").clone()
    }

    /// Stop the process and return stdout that was not already read, plus stderr.
    fn finish(&mut self) -> (String, String) {
        self.stop();
        if let Some(reader) = self.reader.take() {
            join_within(reader, Duration::from_secs(2));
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
            join_within(reader, Duration::from_secs(2));
        }
    }
}

fn join_within(handle: JoinHandle<()>, limit: Duration) {
    let start = Instant::now();
    while !handle.is_finished() {
        if start.elapsed() >= limit {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = handle.join();
}

fn ffmpeg_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

fn bind_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

fn reservations() -> &'static Mutex<HashMap<u16, TcpListener>> {
    static RESERVED: LazyLock<Mutex<HashMap<u16, TcpListener>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &RESERVED
}

fn lock_reservations() -> MutexGuard<'static, HashMap<u16, TcpListener>> {
    reservations().lock().unwrap_or_else(|err| err.into_inner())
}

/// Bind `127.0.0.1:port`, retrying when the port is still in use.
fn bind_local(port: u16) -> TcpListener {
    let addr = (Ipv4Addr::LOCALHOST, port);
    let mut last = None;
    for _ in 0..20 {
        match TcpListener::bind(addr) {
            Ok(listener) => return listener,
            Err(err) if err.kind() == ErrorKind::AddrInUse => {
                last = Some(err);
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("bind 127.0.0.1:{port}: {err}"),
        }
    }
    panic!("bind 127.0.0.1:{port}: {}", last.expect("addr in use"));
}

// Keep the listener until release_port. Dropping it early lets the next
// bind(:0) take the same port.
fn free_port() -> u16 {
    let _guard = bind_lock();
    let listener = bind_local(0);
    let port = listener.local_addr().expect("local addr").port();
    lock_reservations().insert(port, listener);
    port
}

fn release_port(port: u16) {
    lock_reservations().remove(&port);
}

/// A port with nothing listening. Used for destinations that must refuse.
fn closed_port() -> u16 {
    let port = free_port();
    release_port(port);
    port
}

fn take_listener(port: u16) -> TcpListener {
    let _guard = bind_lock();
    if let Some(listener) = lock_reservations().remove(&port) {
        return listener;
    }
    bind_local(port)
}

fn listen_port(listen: &str) -> u16 {
    listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(0)
}

fn url_port(url: &str) -> u16 {
    let Some(rest) = url.split("://").nth(1) else {
        return 0;
    };
    let host = rest.split('/').next().unwrap_or("");
    host.rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(0)
}

fn addr_in_use(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("address already in use") || lower.contains("eaddrinuse")
}

fn tcp_locals(port: u16) -> Vec<String> {
    let Ok(table) = fs::read_to_string("/proc/net/tcp") else {
        return Vec::new();
    };
    let suffix = format!(":{port:04X}");
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let _slot = cols.next();
            let local = cols.next().unwrap_or("").to_ascii_uppercase();
            let _remote = cols.next();
            let state = cols.next().unwrap_or("");
            if state == "0A" && local.ends_with(&suffix) {
                Some(local)
            } else {
                None
            }
        })
        .collect()
}

fn port_is_listening(port: u16) -> bool {
    let Ok(table) = fs::read_to_string("/proc/net/tcp") else {
        return false;
    };
    let local_v4 = format!("0100007F:{port:04X}");
    let local_any = format!("00000000:{port:04X}");
    table.lines().skip(1).any(|line| {
        let mut cols = line.split_whitespace();
        let _slot = cols.next();
        let local = cols.next().unwrap_or("");
        let _remote = cols.next();
        let state = cols.next().unwrap_or("");
        state == "0A"
            && (local.eq_ignore_ascii_case(&local_v4) || local.eq_ignore_ascii_case(&local_any))
    })
}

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
    let start = Instant::now();
    while port_is_listening(first) && start.elapsed() < Duration::from_secs(1) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !port_is_listening(first),
        "released port {first} still listening"
    );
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

fn wait_until_listening(port: u16, proc: &mut Proc, limit: Duration) -> bool {
    if port == 0 {
        thread::sleep(Duration::from_millis(250));
        return !proc.try_exited();
    }
    let start = Instant::now();
    loop {
        if proc.try_exited() {
            return false;
        }
        if port_is_listening(port) {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_listening_sink(dir: &Path, file: &str, url: &str, timeout: &str) -> Proc {
    let port = url_port(url);
    let _guard = bind_lock();
    if port != 0 {
        release_port(port);
    }
    let start = Instant::now();
    loop {
        let mut sink = spawn_sink(dir, file, url, timeout);
        if wait_until_listening(port, &mut sink, Duration::from_secs(2)) {
            return sink;
        }
        let log = sink.stderr();
        if start.elapsed() > Duration::from_secs(5) {
            panic!("sink did not listen on {url}\n{log}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn spawn_fast_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
    Proc::spawn(
        "ffmpeg",
        &[
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-readrate",
            "4",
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

fn last_video_pts(path: &Path) -> f64 {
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
        .expect("ffprobe pts");
    String::from_utf8_lossy(&probe.stdout)
        .lines()
        .filter_map(|line| {
            line.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .parse::<f64>()
                .ok()
        })
        .fold(0.0, f64::max)
}

fn spawn_fat_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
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
            "-b:v",
            "2500k",
            "-maxrate",
            "2500k",
            "-bufsize",
            "2500k",
            "-x264-params",
            "nal-hrd=cbr:filler=1",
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

fn spawn_audio_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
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
            "sine=frequency=440:sample_rate=44100",
            "-t",
            seconds,
            "-vn",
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
        "--http".to_string(),
        "127.0.0.1:0".to_string(),
    ];
    for dest in dests {
        args.push("--dest".to_string());
        args.push(dest.clone());
    }
    args
}

fn spawn_bot(dir: &Path, listen: &str, dests: &[String]) -> Proc {
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();
    spawn_saved(dir, listen, &data, dests, &[])
}

/// Stop the bot once this test has finished with the live publish.
///
/// The relay keeps each destination session open for the source gap after the
/// publisher disconnects. The sink ffmpeg exits only when that session closes,
/// so leaving the bot up adds about 10s after the assertions. Tests that check
/// the hold itself do that before calling this.
fn stop_bot(bot: &mut Proc) {
    bot.stop();
}

/// Release `port` and spawn. Retry when the child reports `EADDRINUSE`.
///
/// The bind lock is held until the child has printed `listening`, so another
/// test's `bind(:0)` cannot take the port in the gap.
fn spawn_bound(port: u16, mut spawn: impl FnMut() -> Proc) -> Proc {
    let _guard = bind_lock();
    if port != 0 {
        release_port(port);
    }
    let mut last = String::new();
    for _ in 0..8 {
        let mut proc = spawn();
        let line = proc.read_line();
        if line.starts_with("listening ") {
            return proc;
        }
        thread::sleep(Duration::from_millis(50));
        last = format!("{line}{}", proc.stderr());
        if !addr_in_use(&last) {
            panic!("streambot did not bind: {last}");
        }
    }
    panic!("streambot did not bind: {last}");
}

fn spawn_saved(
    dir: &Path,
    listen: &str,
    data: &Path,
    dests: &[String],
    env: &[(&str, &str)],
) -> Proc {
    let args = bot_args(listen, data, dests);
    let bin = env!("CARGO_BIN_EXE_streambot");
    let port = listen_port(listen);
    spawn_bound(port, || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        Proc::spawn_env(bin, &refs, dir, env)
    })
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
    let start = Instant::now();
    let err = loop {
        let err = bot.stderr();
        if err.contains("STREAMBOT_INGEST_KEY") || start.elapsed() > Duration::from_secs(2) {
            break err;
        }
        thread::sleep(Duration::from_millis(20));
    };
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
    let start = Instant::now();
    let early = loop {
        let log = bot.stderr();
        if log.contains("ingest publish rejected") || start.elapsed() > Duration::from_secs(2) {
            break log;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        early.contains("ingest publish rejected"),
        "rejected publish was not logged\n{early}"
    );
    assert!(
        !early.contains(right) && !early.contains(wrong) && !early.contains(app),
        "ingest name leaked after reject\n{early}"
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
        logs.contains("streambot: ingest connect"),
        "connect was not logged\n{logs}"
    );
    assert!(
        !logs.contains("ingest connect app="),
        "raw app name was logged\n{logs}"
    );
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
    while started.elapsed() < Duration::from_secs(3) {
        thread::sleep(Duration::from_millis(400));
        pts = last_video_pts(&dir.join("pace.flv"));
        wall = started.elapsed().as_secs_f64();
        if pts > wall * 1.05 + 0.4 {
            break;
        }
    }
    let context = format!(
        "pts {pts:.3} wall {wall:.3}\nstreambot:\n{}\npublish:\n{}\nsink:\n{}",
        bot.stderr(),
        publisher.stderr(),
        sink.stderr()
    );
    assert!(
        pts <= wall * 1.05 + 0.4,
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
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "2");
    wait_len(&file, 20_000, Duration::from_secs(15));
    for restart in 0..5 {
        publisher.stop();
        let holds = bot.stderr().matches("holding the publish").count();
        let started = Instant::now();
        while bot.stderr().matches("holding the publish").count() == holds {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "restart {restart} did not pause the destination\n{}",
                bot.stderr()
            );
            thread::sleep(Duration::from_millis(50));
        }
        let mark = file_len(&file);
        let resumes = bot
            .stderr()
            .matches("resumed publish on a keyframe")
            .count();
        publisher = spawn_publisher(&dir, &publish_url, "2");
        let started = Instant::now();
        loop {
            let grew = file_len(&file) > mark + 8_000;
            let resumed = bot
                .stderr()
                .matches("resumed publish on a keyframe")
                .count()
                > resumes;
            if grew && resumed {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "restart {restart} did not resume\n{}",
                bot.stderr()
            );
            thread::sleep(Duration::from_millis(100));
        }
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
    assert!(
        !bot.stderr().contains("backoff"),
        "destination reconnected across a source restart\n{context}"
    );
    assert_eq!(
        bot.stderr()
            .matches("resumed publish on a keyframe")
            .count(),
        5,
        "expected one resume per restart\n{context}"
    );
    assert_playable(&file, &context);
    assert_timestamps_continuous(&file);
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
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    // Fat enough that an 8s pause overflows the kernel send buffer.
    let mut publisher = spawn_fat_publisher(&dir, &publish_url, "28");
    let started_file = Instant::now();
    while file_len(&slow_file) < 20_000 {
        assert!(
            started_file.elapsed() < Duration::from_secs(15),
            "slow file stayed at {} bytes forwarded {}\n{}",
            file_len(&slow_file),
            proxy.forwarded.load(std::sync::atomic::Ordering::Relaxed),
            bot.stderr()
        );
        thread::sleep(Duration::from_millis(100));
    }
    wait_len(&fast_file, 20_000, Duration::from_secs(5));
    proxy
        .pause
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let fast_during = file_len(&fast_file);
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
    let resumed = Instant::now();
    loop {
        if video_keyframes(&slow_file) > keys_before {
            break;
        }
        assert!(
            resumed.elapsed() < Duration::from_secs(2),
            "slow sink did not get a keyframe within one GOP\n{}",
            bot.stderr()
        );
        thread::sleep(Duration::from_millis(50));
    }
    let context = format!("streambot:\n{}", bot.stderr());
    assert!(
        bot.stderr()
            .contains("socket stalled, waiting for a keyframe"),
        "stalled destination did not skip ahead\n{context}"
    );
    assert!(
        !bot.stderr().contains("backoff"),
        "stalled destination reconnected\n{context}"
    );
    assert!(
        !bot.stderr().contains("write timed out"),
        "stalled destination hit the write timeout\n{context}"
    );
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

struct PauseProxy {
    port: u16,
    pause: Arc<std::sync::atomic::AtomicBool>,
    forwarded: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl PauseProxy {
    fn stop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            join_within(handle, Duration::from_secs(2));
        }
    }
}

impl Drop for PauseProxy {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_pause_proxy(upstream: u16) -> PauseProxy {
    let listener = {
        let _guard = bind_lock();
        bind_local(0)
    };
    let port = listener.local_addr().expect("pause proxy port").port();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pause = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let forwarded_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop_flag = Arc::clone(&stop);
    let pause_flag = Arc::clone(&pause);
    let forwarded_flag = Arc::clone(&forwarded_count);
    let handle = thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .unwrap_or_else(|err| panic!("pause proxy nonblocking: {err}"));
        let (mut client, _) = loop {
            if stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            match listener.accept() {
                Ok(pair) => break pair,
                Err(err)
                    if err.kind() == ErrorKind::WouldBlock
                        || err.kind() == ErrorKind::Interrupted =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("pause proxy accept: {err}"),
            }
        };
        let upstream_addr = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, upstream));
        let mut up = std::net::TcpStream::connect_timeout(&upstream_addr, Duration::from_secs(5))
            .unwrap_or_else(|err| panic!("pause proxy connect {upstream}: {err}"));
        client
            .set_nonblocking(false)
            .unwrap_or_else(|err| panic!("pause proxy blocking: {err}"));
        client
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        up.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let mut forwarded = 0usize;
        let mut buf = [0u8; 8 * 1024];
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            let pausing = pause_flag.load(std::sync::atomic::Ordering::Relaxed);
            if !pausing {
                match client.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        forwarded += n;
                        forwarded_flag.store(forwarded, std::sync::atomic::Ordering::Relaxed);
                        if up.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    Err(err)
                        if err.kind() == ErrorKind::WouldBlock
                            || err.kind() == ErrorKind::TimedOut => {}
                    Err(_) => break,
                }
            }
            match up.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let _ = client.write_all(&buf[..n]);
                }
                Err(err)
                    if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut => {
                }
                Err(_) => break,
            }
            if pausing {
                thread::sleep(Duration::from_millis(20));
            }
        }
    });
    PauseProxy {
        port,
        pause,
        forwarded: forwarded_count,
        stop,
        handle: Some(handle),
    }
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

fn video_keyframes(path: &Path) -> usize {
    let data = fs::read(path).unwrap_or_default();
    if data.len() < 13 || &data[..3] != b"FLV" {
        return 0;
    }
    let mut offset = u32::from_be_bytes(data[5..9].try_into().unwrap()) as usize + 4;
    let mut keys = 0usize;
    while offset + 11 <= data.len() {
        let kind = data[offset];
        let size =
            u32::from_be_bytes([0, data[offset + 1], data[offset + 2], data[offset + 3]]) as usize;
        let total = 11 + size + 4;
        if offset + total > data.len() {
            break;
        }
        if kind == 9 && size >= 2 {
            let body = &data[offset + 11..offset + 11 + size];
            if body[0] >> 4 == 1 && body[0] & 0x0f == 7 && body[1] == 1 {
                keys += 1;
            }
        }
        offset += total;
    }
    keys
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
    stop_bot(&mut bot);
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let (stdout, stderr) = bot.finish();
    let logs = format!("{stdout}{stderr}");
    assert!(
        !logs.contains(live_key) && !logs.contains(dead_key),
        "stream key leaked in streambot logs\n{logs}"
    );
    assert!(
        logs.contains("Can't reach the server. Check the URL and port."),
        "dead destination error was not logged\n{logs}"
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

fn dashboard_base(bot: &mut Proc) -> String {
    let line = bot.read_line();
    let url = line.trim().strip_prefix("dashboard ").unwrap_or_else(|| {
        panic!(
            "streambot did not print the dashboard address: {line} {}",
            bot.stderr()
        )
    });
    let port = url
        .rsplit_once(':')
        .unwrap_or_else(|| panic!("bad dashboard line {line}"))
        .1;
    format!("http://127.0.0.1:{port}")
}

fn split_url(url: &str) -> (String, String) {
    let rest = url.trim_start_matches("http://");
    let (host, path) = rest
        .split_once('/')
        .unwrap_or_else(|| panic!("bad url {url}"));
    (host.to_string(), format!("/{path}"))
}

struct HttpResp {
    status: u16,
    body: String,
    raw: String,
}

fn http_call(
    method: &str,
    url: &str,
    token: Option<&str>,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> HttpResp {
    let (host, path) = split_url(url);
    let body = body.unwrap_or("");
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: */*\r\n");
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    let addr: std::net::SocketAddr = host.parse().unwrap();
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .unwrap_or_else(|err| panic!("connect {url}: {err}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    decode_http(&buf)
}

fn http_host(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    token: Option<&str>,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> HttpResp {
    let body = body.unwrap_or("");
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: */*\r\n");
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .unwrap_or_else(|err| panic!("connect {addr}: {err}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    decode_http(&buf)
}

fn read_sse(url: &str, token: Option<&str>, limit: Duration) -> String {
    let (host, path) = split_url(url);
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: text/event-stream\r\nConnection: close\r\n"
    );
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    req.push_str("\r\n");
    let addr: std::net::SocketAddr = host.parse().unwrap();
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    let start = Instant::now();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    while start.elapsed() < limit {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
    let decoded = decode_http(&buf);
    format!("{}\n{}", decoded.raw, decoded.body)
}

fn decode_http(buf: &[u8]) -> HttpResp {
    let raw = String::from_utf8_lossy(buf).to_string();
    let Some(split) = buf.windows(4).position(|window| window == b"\r\n\r\n") else {
        return HttpResp {
            status: 0,
            body: raw.clone(),
            raw,
        };
    };
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let rest = &buf[split + 4..];
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        String::from_utf8_lossy(&decode_chunked(rest)).to_string()
    } else {
        String::from_utf8_lossy(rest).to_string()
    };
    HttpResp { status, body, raw }
}

fn decode_chunked(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(split) = rest.windows(2).position(|window| window == b"\r\n") {
        let size_hex = String::from_utf8_lossy(&rest[..split]);
        let size_hex = size_hex.split(';').next().unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        rest = &rest[split + 2..];
        if n == 0 || rest.len() < n {
            break;
        }
        out.extend_from_slice(&rest[..n]);
        if rest.len() < n + 2 {
            break;
        }
        rest = &rest[n + 2..];
    }
    out
}

fn wait_status(
    base: &str,
    mut pred: impl FnMut(&serde_json::Value) -> bool,
    limit: Duration,
) -> serde_json::Value {
    let start = Instant::now();
    loop {
        let resp = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
        if resp.status == 200 {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&resp.body) {
                if pred(&value) {
                    return value;
                }
            }
        }
        if start.elapsed() > limit {
            panic!("status never matched\nstatus {} {}", resp.status, resp.body);
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn dest<'a>(snap: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    snap["destinations"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == name))
        .unwrap_or_else(|| panic!("missing destination {name} in {snap}"))
}

fn add_dest(base: &str, name: &str, url: &str, key: &str) -> HttpResp {
    let body = serde_json::json!({ "name": name, "url": url, "key": key }).to_string();
    http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&body),
        &[],
    )
}

fn assert_no_keys(text: &str, keys: &[&str]) {
    for key in keys {
        assert!(!text.contains(key), "stream key leaked:\n{text}");
    }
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
    thread::sleep(Duration::from_secs(2));
    assert!(
        file_len(&dir.join("t1.flv")) > mid1 + 8_000,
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
    thread::sleep(Duration::from_secs(1));
    assert!(file_len(&dir.join("stop.flv")) <= stalled + 1_000);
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
    let start = Instant::now();
    loop {
        if bot.stderr().contains("backoff") {
            break;
        }
        if start.elapsed() > Duration::from_secs(15) {
            panic!("no connection error was logged\n{}", bot.stderr());
        }
        thread::sleep(Duration::from_millis(200));
    }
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
    let start = Instant::now();
    let err = loop {
        let err = bot.stderr();
        if err.contains("non-loopback") || start.elapsed() > Duration::from_secs(2) {
            break err;
        }
        thread::sleep(Duration::from_millis(20));
    };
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

struct TlsProxy {
    port: u16,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for TlsProxy {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            join_within(thread, Duration::from_secs(3));
        }
    }
}

fn openssl(dir: &Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|err| panic!("spawn openssl: {err}"));
    assert!(
        out.status.success(),
        "openssl {}\n{}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_test_ca(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let ca = dir.join("ca.pem");
    let ca_key = dir.join("ca.key");
    let cert = dir.join("leaf.pem");
    let key = dir.join("leaf.key");
    let csr = dir.join("leaf.csr");
    let ext = dir.join("leaf.ext");
    fs::write(
        &ext,
        "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nkeyUsage=digitalSignature,keyEncipherment\n",
    )
    .unwrap();
    openssl(
        dir,
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca.to_str().unwrap(),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=streambot-test-ca",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
        ],
    );
    openssl(
        dir,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            csr.to_str().unwrap(),
            "-nodes",
            "-subj",
            "/CN=127.0.0.1",
        ],
    );
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            csr.to_str().unwrap(),
            "-CA",
            ca.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            cert.to_str().unwrap(),
            "-days",
            "1",
            "-extfile",
            ext.to_str().unwrap(),
        ],
    );
    (ca, cert, key)
}

fn pem_certs(path: &Path) -> Vec<CertificateDer<'static>> {
    let bytes = fs::read(path).unwrap();
    rustls_pemfile::certs(&mut Cursor::new(bytes))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|err| panic!("certs {}: {err}", path.display()))
}

fn pem_key(path: &Path) -> PrivateKeyDer<'static> {
    let bytes = fs::read(path).unwrap();
    rustls_pemfile::private_key(&mut Cursor::new(bytes))
        .unwrap_or_else(|err| panic!("key {}: {err}", path.display()))
        .unwrap_or_else(|| panic!("no key in {}", path.display()))
}

fn spawn_tls_proxy(cert: &Path, key: &Path, sink_port: u16) -> TlsProxy {
    let port = free_port();
    let listener = take_listener(port);
    listener
        .set_nonblocking(true)
        .unwrap_or_else(|err| panic!("nonblocking tls listener: {err}"));
    let certs = pem_certs(cert);
    let key = pem_key(key);
    let (stop, stop_rx) = tokio::sync::oneshot::channel();
    let thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tls proxy runtime");
        runtime.block_on(tls_proxy(listener, certs, key, sink_port, stop_rx));
        runtime.shutdown_timeout(Duration::from_secs(2));
    });
    let start = Instant::now();
    loop {
        if std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() {
            break;
        }
        if thread.is_finished() || start.elapsed() > Duration::from_secs(5) {
            panic!("tls proxy did not listen on {port}");
        }
        thread::sleep(Duration::from_millis(50));
    }
    TlsProxy {
        port,
        stop: Some(stop),
        thread: Some(thread),
    }
}

async fn tls_proxy(
    listener: TcpListener,
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    sink_port: u16,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("tls cert");
    let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = tokio::net::TcpListener::from_std(listener)
        .unwrap_or_else(|err| panic!("tls listener: {err}"));
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            accepted = listener.accept() => {
                let Ok((sock, _)) = accepted else { break };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let Ok(mut plain) = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, sink_port)).await else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut tls, &mut plain).await;
                });
            }
        }
    }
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
            stderr.to_ascii_lowercase().contains("tls"),
            "cert failure was not logged\n{stderr}"
        );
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
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "8");
    let start = Instant::now();
    let mut bitrate = 0u64;
    while start.elapsed() < Duration::from_secs(20) {
        for line in bot.stderr().lines() {
            if let Some(rest) = line.split("live bitrate=").nth(1) {
                if let Ok(value) = rest.split_whitespace().next().unwrap_or("0").parse::<u64>() {
                    bitrate = bitrate.max(value);
                }
            }
        }
        if bitrate > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    let _ = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    assert!(
        bitrate > 0,
        "cli destination bitrate stayed 0\n{}",
        bot.stderr()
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
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let started = Instant::now();
    let mut publisher = spawn_publisher(&dir, &publish_url, "6");
    let mut connecting = None;
    let mut reported = None;
    while started.elapsed() < Duration::from_secs(8) {
        let log = bot.stderr();
        if connecting.is_none() && log.contains("destination dest-1 connecting") {
            connecting = Some(Instant::now());
        }
        if log.contains("Can't find streambot-") {
            reported = Some(Instant::now());
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    let began = connecting.expect("no connecting line");
    let ended = reported.unwrap_or_else(|| panic!("no resolve error\n{}", bot.stderr()));
    let elapsed = ended.saturating_duration_since(began);
    // Lookup used to run only after the first keyframe, about 1s later.
    assert!(
        elapsed < Duration::from_millis(400),
        "resolve took {elapsed:?}\n{}",
        bot.stderr()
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
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_publisher(&dir, &publish_url, "14");
    let mut connecting = None;
    let mut timed_out = None;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        let log = bot.stderr();
        if connecting.is_none() && log.contains("destination dest-1 connecting") {
            connecting = Some(Instant::now());
        }
        if timed_out.is_none() && log.contains("The server didn't answer") {
            timed_out = Some(Instant::now());
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = publisher.wait_timeout(Duration::from_secs(25));
    stop_bot(&mut bot);
    let _ = sink.wait_timeout(Duration::from_secs(15));
    let began = connecting.expect("no connecting line");
    let ended = timed_out.unwrap_or_else(|| panic!("no timeout\n{}", bot.stderr()));
    let waited = ended.saturating_duration_since(began);
    assert!(
        waited < Duration::from_millis(10_600) && waited > Duration::from_secs(8),
        "blackhole backoff at {waited:?}, want about 10s\n{}",
        bot.stderr()
    );
}

fn publishing(snap: &serde_json::Value) -> bool {
    snap["ingest"]["publishing"].as_bool() == Some(true)
}

fn freeze(pid: u32) {
    let rc = unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
    assert_eq!(rc, 0, "sigstop {pid}: {}", std::io::Error::last_os_error());
}

/// Client handshake, then leave the socket open and idle.
fn rtmp_handshake(stream: &mut std::net::TcpStream) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut c0c1 = vec![0u8; 1537];
    c0c1[0] = 3;
    stream
        .write_all(&c0c1)
        .unwrap_or_else(|err| panic!("handshake write: {err}"));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let start = Instant::now();
    while buf.len() < 1537 && start.elapsed() < Duration::from_secs(2) {
        match stream.read(&mut tmp) {
            Ok(0) => panic!("server closed during handshake"),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(err)
                if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut =>
            {
                if buf.len() >= 1537 {
                    break;
                }
            }
            Err(err) => panic!("handshake read: {err}"),
        }
    }
    assert!(
        buf.len() >= 1537,
        "short server handshake ({} bytes)",
        buf.len()
    );
    stream
        .write_all(&buf[1..1537])
        .unwrap_or_else(|err| panic!("c2 write: {err}"));
}

fn read_closed(stream: &mut std::net::TcpStream, limit: Duration) -> bool {
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .ok();
    let start = Instant::now();
    let mut buf = [0u8; 64];
    while start.elapsed() < limit {
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(err)
                if err.kind() == ErrorKind::WouldBlock
                    || err.kind() == ErrorKind::TimedOut
                    || err.kind() == ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
    false
}

struct SilentAccept {
    port: u16,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SilentAccept {
    fn spawn() -> Self {
        let listener = {
            let _guard = bind_lock();
            bind_local(0)
        };
        let port = listener.local_addr().expect("silent accept port").port();
        listener
            .set_nonblocking(true)
            .unwrap_or_else(|err| panic!("silent accept nonblocking: {err}"));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut held = Vec::new();
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                match listener.accept() {
                    Ok((sock, _)) => held.push(sock),
                    Err(err)
                        if err.kind() == ErrorKind::WouldBlock
                            || err.kind() == ErrorKind::Interrupted =>
                    {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(err) => panic!("silent accept: {err}"),
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SilentAccept {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            join_within(handle, Duration::from_secs(2));
        }
    }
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
    assert!(
        !bot.stderr().contains("destination good backoff"),
        "the live destination backed off\n{context}"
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
    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = spawn_fat_publisher(&dir, &publish_url, "45");
    wait_len(&slow_file, 20_000, Duration::from_secs(15));
    wait_len(&fast_file, 20_000, Duration::from_secs(5));
    let fast_during = file_len(&fast_file);
    proxy
        .pause
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let paused = Instant::now();
    let mut timed_out = false;
    while paused.elapsed() < Duration::from_secs(30) {
        let hit = bot
            .stderr()
            .lines()
            .any(|line| line.contains("destination dest-1") && line.contains("write timed out"));
        if hit {
            timed_out = true;
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    let elapsed = paused.elapsed();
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
    let publish_status = publisher.wait_timeout(Duration::from_secs(20));
    stop_bot(&mut bot);
    let _ = slow.wait_timeout(Duration::from_secs(15));
    let fast_status = fast.wait_timeout(Duration::from_secs(20));
    let context = format!("streambot:\n{}", bot.stderr());
    assert!(publish_status.success(), "publish failed\n{context}");
    assert!(
        fast_status.success(),
        "fast sink failed\n{}\n{context}",
        fast.stderr()
    );
    assert_playable(&fast_file, &context);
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
    assert!(
        bot.stderr().contains("too many waiting to publish"),
        "cap was not logged\n{}",
        bot.stderr()
    );
    let logged = Instant::now();
    let mut saw_idle = bot.stderr().contains("publish did not start");
    while !saw_idle && logged.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(50));
        saw_idle = bot.stderr().contains("publish did not start");
    }
    assert!(saw_idle, "idle close was not logged\n{}", bot.stderr());
    stop_bot(&mut bot);
}

fn exited_within(proc: &mut Proc, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if proc.try_exited() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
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
    let listener = loop {
        match std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, ingest)) {
            Ok(listener) => break listener,
            Err(err)
                if err.kind() == ErrorKind::AddrInUse
                    && rebound.elapsed() < Duration::from_millis(200) =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!(
                "ingest port {ingest} not reusable after {:?}: {err}",
                rebound.elapsed()
            ),
        }
    };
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
