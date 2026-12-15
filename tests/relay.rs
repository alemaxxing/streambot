use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct Proc {
    child: Option<Child>,
    stderr: Arc<Mutex<String>>,
    stdout: Option<BufReader<std::process::ChildStdout>>,
    reader: Option<JoinHandle<()>>,
}

impl Proc {
    fn spawn(program: &str, args: &[&str], dir: &Path) -> Self {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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

fn spawn_bot(dir: &Path, listen: &str, dests: &[String]) -> Proc {
    let mut args = vec!["--listen".to_string(), listen.to_string()];
    for dest in dests {
        args.push("--dest".to_string());
        args.push(dest.clone());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let bin = env!("CARGO_BIN_EXE_streambot");
    let mut bot = Proc::spawn(bin, &refs, dir);
    let listening = bot.read_line();
    assert!(
        listening.starts_with("listening "),
        "streambot did not bind: {listening} {}",
        bot.stderr()
    );
    bot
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
