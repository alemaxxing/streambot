use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct Proc {
    child: Option<Child>,
    stderr: Arc<Mutex<String>>,
    stdout: Option<BufReader<std::process::ChildStdout>>,
    reader: Option<JoinHandle<()>>,
}

impl Proc {
    fn spawn(program: &str, args: &[&str], dir: &PathBuf) -> Self {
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

    fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr").clone()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn relays_ffmpeg_publish_to_a_local_sink() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("relay");
    fs::create_dir_all(&dir).unwrap();
    let output = dir.join("sink.flv");
    let _ = fs::remove_file(&output);

    let ingest = free_port();
    let sink_port = free_port();
    let sink_url = format!("rtmp://127.0.0.1:{sink_port}/live/out");
    let mut sink = Proc::spawn(
        "ffmpeg",
        &[
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "warning",
            "-timeout",
            "30",
            "-listen",
            "1",
            "-i",
            &sink_url,
            "-c",
            "copy",
            "-y",
            "sink.flv",
        ],
        &dir,
    );
    thread::sleep(Duration::from_millis(300));

    let bin = env!("CARGO_BIN_EXE_streambot");
    let listen = format!("127.0.0.1:{ingest}");
    let mut bot = Proc::spawn(bin, &["--listen", &listen, "--dest", &sink_url], &dir);
    let listening = bot.read_line();
    assert!(
        listening.starts_with("listening "),
        "streambot did not bind: {listening} {}",
        bot.stderr()
    );

    let publish_url = format!("rtmp://127.0.0.1:{ingest}/live/cam");
    let mut publisher = Proc::spawn(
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
            "10",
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
            &publish_url,
        ],
        &dir,
    );

    let publish_status = publisher.wait_timeout(Duration::from_secs(40));
    let sink_status = sink.wait_timeout(Duration::from_secs(20));
    let bot_log = bot.stderr();
    let publish_log = publisher.stderr();
    let sink_log = sink.stderr();
    assert!(
        publish_status.success(),
        "ffmpeg publish failed\n{publish_log}\nstreambot:\n{bot_log}\nsink:\n{sink_log}"
    );
    assert!(
        sink_status.success(),
        "ffmpeg sink failed\n{sink_log}\nstreambot:\n{bot_log}\npublish:\n{publish_log}"
    );

    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,codec_type,width,height",
            "-of",
            "default=noprint_wrappers=1",
            output.to_str().unwrap(),
        ])
        .output()
        .expect("ffprobe");
    let probe_out = String::from_utf8_lossy(&probe.stdout);
    let probe_err = String::from_utf8_lossy(&probe.stderr);
    println!("ffprobe:\n{probe_out}{probe_err}");
    assert!(
        probe.status.success(),
        "ffprobe failed\n{probe_out}{probe_err}\nstreambot:\n{bot_log}"
    );
    assert!(
        probe_out.contains("codec_name=h264"),
        "sink has no h264 video\n{probe_out}"
    );
    assert!(
        probe_out.contains("codec_type=video"),
        "sink has no video stream\n{probe_out}"
    );
    assert!(
        probe_out.contains("codec_name=aac"),
        "sink has no aac audio\n{probe_out}"
    );
    assert!(
        probe_out.contains("codec_type=audio"),
        "sink has no audio stream\n{probe_out}"
    );

    let decode = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-i",
            output.to_str().unwrap(),
            "-f",
            "null",
            "-",
        ])
        .output()
        .expect("ffmpeg decode");
    let decode_err = String::from_utf8_lossy(&decode.stderr);
    assert!(
        decode.status.success(),
        "sink media is not playable\n{decode_err}\n{probe_out}"
    );
    let len = fs::metadata(&output).unwrap().len();
    assert!(len > 20_000, "sink file is too small ({len} bytes)");
}
