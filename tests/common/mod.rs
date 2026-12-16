#![allow(dead_code)]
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

pub struct Proc {
    child: Option<Child>,
    stderr: Arc<Mutex<String>>,
    stdout: Option<BufReader<std::process::ChildStdout>>,
    reader: Option<JoinHandle<()>>,
}

impl Proc {
    pub fn spawn(program: &str, args: &[&str], dir: &Path) -> Self {
        Self::spawn_env(program, args, dir, &[])
    }

    pub fn spawn_env(program: &str, args: &[&str], dir: &Path, env: &[(&str, &str)]) -> Self {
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

    pub fn read_line(&mut self) -> String {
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

    pub fn try_exited(&mut self) -> bool {
        self.child
            .as_mut()
            .unwrap()
            .try_wait()
            .expect("wait")
            .is_some()
    }

    pub fn wait_timeout(&mut self, limit: Duration) -> std::process::ExitStatus {
        let mut found = None;
        let done = wait_until(
            || {
                if let Some(status) = self.child.as_mut().unwrap().try_wait().expect("wait") {
                    found = Some(status);
                    true
                } else {
                    false
                }
            },
            limit,
        );
        if let Some(status) = found {
            return status;
        }
        if !done {
            let _ = self.child.as_mut().unwrap().kill();
        }
        self.child
            .as_mut()
            .unwrap()
            .wait()
            .expect("wait after kill")
    }

    pub fn id(&self) -> u32 {
        self.child.as_ref().expect("child").id()
    }

    pub fn signal(&self, sig: i32) {
        let pid = i32::try_from(self.id()).expect("pid");
        let rc = unsafe { libc::kill(pid, sig) };
        assert_eq!(rc, 0, "signal {sig} to {pid}");
    }

    pub fn stop(&mut self) {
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

    pub fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr").clone()
    }

    /// Stop the process and return stdout that was not already read, plus stderr.
    pub fn finish(&mut self) -> (String, String) {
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

/// Poll `cond` until it returns true or `limit` elapses.
pub fn wait_until(mut cond: impl FnMut() -> bool, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        // Poll interval. The caller is waiting for `cond`, not for this pause.
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn join_within(handle: JoinHandle<()>, limit: Duration) {
    let _ = wait_until(|| handle.is_finished(), limit);
    if handle.is_finished() {
        let _ = handle.join();
    }
}

pub fn ffmpeg_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

pub fn bind_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

pub fn reservations() -> &'static Mutex<HashMap<u16, TcpListener>> {
    static RESERVED: LazyLock<Mutex<HashMap<u16, TcpListener>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &RESERVED
}

pub fn lock_reservations() -> MutexGuard<'static, HashMap<u16, TcpListener>> {
    reservations().lock().unwrap_or_else(|err| err.into_inner())
}

/// Bind `127.0.0.1:port`, retrying when the port is still in use.
pub fn bind_local(port: u16) -> TcpListener {
    let addr = (Ipv4Addr::LOCALHOST, port);
    let mut last = None;
    for _ in 0..20 {
        match TcpListener::bind(addr) {
            Ok(listener) => return listener,
            Err(err) if err.kind() == ErrorKind::AddrInUse => {
                last = Some(err);
                // The chosen port is still held. Pause so the kernel can release it.
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => panic!("bind 127.0.0.1:{port}: {err}"),
        }
    }
    panic!("bind 127.0.0.1:{port}: {}", last.expect("addr in use"));
}

// Keep the listener until release_port. Dropping it early lets the next
// bind(:0) take the same port. Retry on EADDRINUSE, at most 5 times, so
// parallel tests do not collide on the same ephemeral port.
pub fn free_port() -> u16 {
    let _guard = bind_lock();
    let mut last = None;
    for _ in 0..5 {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
            Ok(listener) => {
                let port = listener.local_addr().expect("local addr").port();
                lock_reservations().insert(port, listener);
                return port;
            }
            Err(err) if err.kind() == ErrorKind::AddrInUse => last = Some(err),
            Err(err) => panic!("bind 127.0.0.1:0: {err}"),
        }
    }
    panic!("bind 127.0.0.1:0: {}", last.expect("addr in use"));
}

pub fn release_port(port: u16) {
    lock_reservations().remove(&port);
}

/// A port with nothing listening. Used for destinations that must refuse.
pub fn closed_port() -> u16 {
    let port = free_port();
    release_port(port);
    port
}

pub fn take_listener(port: u16) -> TcpListener {
    let _guard = bind_lock();
    if let Some(listener) = lock_reservations().remove(&port) {
        return listener;
    }
    bind_local(port)
}

pub fn listen_port(listen: &str) -> u16 {
    listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(0)
}

pub fn url_port(url: &str) -> u16 {
    let Some(rest) = url.split("://").nth(1) else {
        return 0;
    };
    let host = rest.split('/').next().unwrap_or("");
    host.rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(0)
}

pub fn addr_in_use(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("address already in use") || lower.contains("eaddrinuse")
}

pub fn tcp_locals(port: u16) -> Vec<String> {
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

pub fn port_is_listening(port: u16) -> bool {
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

pub fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

pub fn wait_len(path: &Path, min: u64, limit: Duration) -> u64 {
    let ok = wait_until(|| file_len(path) >= min, limit);
    let len = file_len(path);
    assert!(ok, "{} stayed at {len} bytes", path.display());
    len
}

pub fn spawn_sink(dir: &Path, file: &str, url: &str, timeout: &str) -> Proc {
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

pub fn wait_until_listening(port: u16, proc: &mut Proc, limit: Duration) -> bool {
    if port == 0 {
        // No port to poll. Give ffmpeg a moment to fail, then treat a live process as listening.
        return !wait_until(|| proc.try_exited(), Duration::from_millis(250));
    }
    let mut exited = false;
    let ready = wait_until(
        || {
            if proc.try_exited() {
                exited = true;
                return true;
            }
            port_is_listening(port)
        },
        limit,
    );
    ready && !exited && port_is_listening(port)
}

pub fn spawn_listening_sink(dir: &Path, file: &str, url: &str, timeout: &str) -> Proc {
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
        // The sink failed to bind. Pause so it can exit and release the port.
        thread::sleep(Duration::from_millis(50));
    }
}

pub fn spawn_fast_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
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

pub fn last_video_pts(path: &Path) -> f64 {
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

pub fn spawn_fat_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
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

pub fn spawn_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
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

pub fn spawn_audio_publisher(dir: &Path, url: &str, seconds: &str) -> Proc {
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

pub fn bot_args(listen: &str, data: &Path, dests: &[String]) -> Vec<String> {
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

pub fn spawn_bot(dir: &Path, listen: &str, dests: &[String]) -> Proc {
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
pub fn stop_bot(bot: &mut Proc) {
    bot.stop();
}

/// Release `port` and spawn. Retry when the child reports `EADDRINUSE`.
///
/// The bind lock is held until the child has printed `listening`, so another
/// test's `bind(:0)` cannot take the port in the gap.
pub fn spawn_bound(port: u16, mut spawn: impl FnMut() -> Proc) -> Proc {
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
        // The child lost the bind. Pause so it can exit and release the port.
        thread::sleep(Duration::from_millis(50));
        last = format!("{line}{}", proc.stderr());
        if !addr_in_use(&last) {
            panic!("streambot did not bind: {last}");
        }
    }
    panic!("streambot did not bind: {last}");
}

pub fn spawn_saved(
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

pub fn bytes_contain(path: &Path, needle: &str) -> bool {
    fs::read(path)
        .map(|bytes| {
            bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        })
        .unwrap_or(false)
}

pub fn data_dir_contains_key(dir: &Path, key: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| bytes_contain(&entry.path(), key))
}

pub fn wait_tcp(port: u16) {
    let ok = wait_until(
        || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
        Duration::from_secs(5),
    );
    assert!(ok, "streambot did not listen on {port}");
}

pub fn assert_playable(path: &Path, context: &str) {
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

pub fn assert_timestamps_continuous(path: &Path) {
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

pub struct PauseProxy {
    pub port: u16,
    pub pause: Arc<std::sync::atomic::AtomicBool>,
    pub forwarded: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl PauseProxy {
    pub fn stop(&mut self) {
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

pub fn spawn_pause_proxy(upstream: u16) -> PauseProxy {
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
                    // Nonblocking accept has no connection yet.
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
                // The reader is paused. Yield so this thread does not spin.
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

pub fn video_keyframes(path: &Path) -> usize {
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

pub fn wait_quiet(path: &Path, proc: &mut Proc, limit: Duration) -> u64 {
    let start = Instant::now();
    let mut last = file_len(path);
    let mut stable_since = Instant::now();
    let ok = wait_until(
        || {
            let len = file_len(path);
            if len != last {
                last = len;
                stable_since = Instant::now();
            }
            let settled = stable_since.elapsed() > Duration::from_millis(800);
            settled && (proc.try_exited() || start.elapsed() > Duration::from_secs(2))
        },
        limit,
    );
    assert!(
        ok,
        "{} kept changing ({} bytes, sink exited: {})",
        path.display(),
        file_len(path),
        proc.try_exited()
    );
    file_len(path)
}

pub fn dashboard_base(bot: &mut Proc) -> String {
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

pub fn split_url(url: &str) -> (String, String) {
    let rest = url.trim_start_matches("http://");
    let (host, path) = rest
        .split_once('/')
        .unwrap_or_else(|| panic!("bad url {url}"));
    (host.to_string(), format!("/{path}"))
}

pub struct HttpResp {
    pub status: u16,
    pub body: String,
    pub raw: String,
}

pub fn http_call(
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

pub fn http_host(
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

pub fn read_sse(url: &str, token: Option<&str>, limit: Duration) -> String {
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

pub fn decode_http(buf: &[u8]) -> HttpResp {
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

pub fn decode_chunked(mut rest: &[u8]) -> Vec<u8> {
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

pub fn wait_status(
    base: &str,
    mut pred: impl FnMut(&serde_json::Value) -> bool,
    limit: Duration,
) -> serde_json::Value {
    let mut found = None;
    let mut last = String::new();
    let ok = wait_until(
        || {
            let resp = http_call("GET", &format!("{base}/api/status"), None, None, &[]);
            last = format!("status {} {}", resp.status, resp.body);
            if resp.status == 200 {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&resp.body) {
                    if pred(&value) {
                        found = Some(value);
                        return true;
                    }
                }
            }
            false
        },
        limit,
    );
    found.unwrap_or_else(|| panic!("status never matched\n{last} ok={ok}"))
}

pub fn dest<'a>(snap: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    snap["destinations"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == name))
        .unwrap_or_else(|| panic!("missing destination {name} in {snap}"))
}

pub fn add_dest(base: &str, name: &str, url: &str, key: &str) -> HttpResp {
    let body = serde_json::json!({ "name": name, "url": url, "key": key }).to_string();
    http_call(
        "POST",
        &format!("{base}/api/destinations"),
        None,
        Some(&body),
        &[],
    )
}

pub fn assert_no_keys(text: &str, keys: &[&str]) {
    for key in keys {
        assert!(!text.contains(key), "stream key leaked:\n{text}");
    }
}

pub struct TlsProxy {
    pub port: u16,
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

pub fn openssl(dir: &Path, args: &[&str]) {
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

pub fn write_test_ca(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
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

pub fn pem_certs(path: &Path) -> Vec<CertificateDer<'static>> {
    let bytes = fs::read(path).unwrap();
    rustls_pemfile::certs(&mut Cursor::new(bytes))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|err| panic!("certs {}: {err}", path.display()))
}

pub fn pem_key(path: &Path) -> PrivateKeyDer<'static> {
    let bytes = fs::read(path).unwrap();
    rustls_pemfile::private_key(&mut Cursor::new(bytes))
        .unwrap_or_else(|err| panic!("key {}: {err}", path.display()))
        .unwrap_or_else(|| panic!("no key in {}", path.display()))
}

pub fn spawn_tls_proxy(cert: &Path, key: &Path, sink_port: u16) -> TlsProxy {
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
    let listening = wait_until(
        || {
            if thread.is_finished() {
                return true;
            }
            std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
        },
        Duration::from_secs(5),
    );
    assert!(
        listening && !thread.is_finished(),
        "tls proxy did not listen on {port}"
    );
    TlsProxy {
        port,
        stop: Some(stop),
        thread: Some(thread),
    }
}

pub async fn tls_proxy(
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

pub fn publishing(snap: &serde_json::Value) -> bool {
    snap["ingest"]["publishing"].as_bool() == Some(true)
}

pub fn freeze(pid: u32) {
    let rc = unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
    assert_eq!(rc, 0, "sigstop {pid}: {}", std::io::Error::last_os_error());
}

/// Client handshake, then leave the socket open and idle.
pub fn rtmp_handshake(stream: &mut std::net::TcpStream) {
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

pub fn read_closed(stream: &mut std::net::TcpStream, limit: Duration) -> bool {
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

pub struct SilentAccept {
    pub port: u16,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SilentAccept {
    pub fn spawn() -> Self {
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
                        // Nonblocking accept has no connection yet.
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

pub fn exited_within(proc: &mut Proc, limit: Duration) -> bool {
    wait_until(|| proc.try_exited(), limit)
}
