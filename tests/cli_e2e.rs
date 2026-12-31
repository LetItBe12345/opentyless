use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::{TempDir, tempdir};

struct Harness {
    _temp: TempDir,
    run_dir: PathBuf,
    state_dir: PathBuf,
    output_dir: PathBuf,
    socket_path: PathBuf,
    recorder: PathBuf,
    fixture: PathBuf,
    exe: PathBuf,
}

#[derive(Clone, Copy)]
enum MockBehavior {
    Success,
    ServerError,
    NoWords,
    FlashError,
    SlowSuccess,
    LongRecording,
}

fn debug_exe() -> PathBuf {
    option_env!("CARGO_BIN_EXE_opentyless_rs")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/opentyless-rs")
        })
}

fn handle_connection(mut stream: TcpStream, behavior: MockBehavior, request_index: usize) {
    match behavior {
        MockBehavior::SlowSuccess => thread::sleep(Duration::from_millis(800)),
        MockBehavior::ServerError | MockBehavior::NoWords | MockBehavior::FlashError => {}
        MockBehavior::Success | MockBehavior::LongRecording => {}
    }

    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        headers.push_str(&line);
    }
    let content_length = headers
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("content-length:") {
                line.split(':')
                    .nth(1)
                    .and_then(|v| v.trim().parse::<usize>().ok())
            } else {
                None
            }
        })
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    let body_str = String::from_utf8_lossy(&body);

    if matches!(behavior, MockBehavior::ServerError) {
        let response_body = r#"{"error":{"message":"mock asr failed"}}"#;
        let response = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(response.as_bytes()).unwrap();
        return;
    }

    if matches!(behavior, MockBehavior::NoWords) {
        let response_body =
            r#"{"code":"ASR_RESPONSE_HAVE_NO_WORDS","message":"ASR_RESPONSE_HAVE_NO_WORDS"}"#;
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(response.as_bytes()).unwrap();
        return;
    }

    if matches!(behavior, MockBehavior::FlashError) && request_index >= 1 {
        let response_body = r#"{"error":{"message":"mock flash failed"}}"#;
        let response = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(response.as_bytes()).unwrap();
        return;
    }

    let request_body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let response_body = if body_str.contains("qwen-audio-3.1-asr-flash") {
        assert!(request_body["input"]["messages"].is_array());
        assert_eq!(
            request_body["parameters"]["language_hints"],
            serde_json::json!(["zh", "en"])
        );
        match (behavior, request_index) {
            (MockBehavior::LongRecording, 0) => {
                r#"{"output":{"output":{"sentence":{"text":"第一段原文"}}}}"#
            }
            (MockBehavior::LongRecording, 1) => {
                r#"{"output":{"output":{"sentence":{"text":"第二段原文"}}}}"#
            }
            (MockBehavior::LongRecording, _) => panic!("unexpected extra ASR request"),
            _ => r#"{"output":{"output":{"sentence":{"text":"测试语音原文"}}}}"#,
        }
    } else if body_str.contains("qwen3-asr-flash") {
        r#"{"choices":[{"message":{"content":[{"type":"text","text":"测试语音原文"}]}}]}"#
    } else {
        assert_eq!(request_body["response_format"]["type"], "json_object");
        assert_eq!(request_body["temperature"], 0.1);
        assert_eq!(request_body["seed"], 7);
        let user_content = request_body["messages"][1]["content"].as_str().unwrap();
        assert!(user_content.contains("<raw_transcript>"));
        if matches!(behavior, MockBehavior::LongRecording) {
            assert_eq!(request_index, 2);
            assert_eq!(request_body["model"], "deepseek-flash");
            assert!(
                user_content
                    .contains("<raw_transcript>\n第一段原文\n第二段原文\n</raw_transcript>")
            );
            r#"{"choices":[{"message":{"content":"{\"text\":\"第一段原文。第二段原文。\"}"}}]}"#
        } else {
            assert!(user_content.contains("测试语音原文"));
            r#"{"choices":[{"message":{"content":"{\"text\":\"测试语音整理后\"}"}}]}"#
        }
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response_body.len(),
        response_body
    );
    stream.write_all(response.as_bytes()).unwrap();
}

fn spawn_mock_server(
    behavior: MockBehavior,
    connections: usize,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        for request_index in 0..connections {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, behavior, request_index);
        }
    });
    (addr, server)
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("path not ready: {}", path.display());
}

fn wait_for_state_audio(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let ready = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|state| {
                state
                    .get("audio_path")
                    .and_then(|v| v.as_str())
                    .map(PathBuf::from)
            })
            .is_some_and(|audio| audio.exists());
        if ready {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("audio path not ready: {}", path.display());
}

fn wait_for_event(path: &Path, event: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = fs::read_to_string(path).unwrap_or_default();
        if status.contains(&format!("\"last_event\": \"{event}\""))
            || status.contains(&format!("\"last_event\":\"{event}\""))
        {
            return status;
        }
        if Instant::now() >= deadline {
            panic!("event {event} not reached. last status: {status}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn write_fixture(path: &std::path::Path, frames: usize) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 8000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for _ in 0..frames {
        writer.write_sample(1024i16).unwrap();
    }
    writer.finalize().unwrap();
}

impl Harness {
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let run_dir = temp.path().join("run");
        let state_dir = temp.path().join("state");
        let output_dir = temp.path().join("outputs");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        let fixture = run_dir.join("fixture.wav");
        write_fixture(&fixture, 16);
        let recorder = run_dir.join("fake-recorder.sh");
        let socket_path = run_dir.join("opentyless.sock");
        Self {
            _temp: temp,
            run_dir,
            state_dir,
            output_dir,
            socket_path,
            recorder,
            fixture,
            exe: debug_exe(),
        }
    }

    fn write_recorder(&self, script: &str) {
        fs::write(&self.recorder, script).unwrap();
        Command::new("chmod")
            .args(["+x", self.recorder.to_str().unwrap()])
            .status()
            .unwrap();
    }

    fn looping_recorder(&self) {
        self.write_recorder(&format!(
            "#!/usr/bin/env bash\ntrap 'exit 0' INT\ncp '{}' \"$1\"\nwhile true; do sleep 0.1; done\n",
            self.fixture.display()
        ));
    }

    fn empty_recorder(&self) {
        self.write_recorder(
            "#!/usr/bin/env bash\ntrap 'exit 0' INT\nwhile true; do sleep 0.1; done\n",
        );
    }

    fn sigint_recorder(&self, flag_path: &Path) {
        self.write_recorder(&format!(
            "#!/usr/bin/env bash\nout=\"$1\"\ntrap 'cp \"{}\" \"$out\"; echo interrupted > \"{}\"; exit 0' INT\necho ready > \"$out.ready\"\nwhile true; do sleep 0.1; done\n",
            self.fixture.display(),
            flag_path.display()
        ));
    }

    fn base_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.exe);
        command
            .args(args)
            .env("RUN_DIR", &self.run_dir)
            .env("STATE_DIR", &self.state_dir)
            .env("OUTPUT_DIR", &self.output_dir)
            .env("SOCKET_PATH", &self.socket_path)
            .env("RECORDER_CMD", self.recorder.to_str().unwrap())
            .env("AUTO_COPY_TO_CLIPBOARD", "false")
            .env("ENABLE_NOTIFICATIONS", "false");
        command
    }

    fn spawn_daemon(&self, api: &str) -> Child {
        self.base_command(&["daemon"])
            .env("ASR_API_URL", format!("http://{api}/chat/completions"))
            .env("FLASH_API_URL", format!("http://{api}/chat/completions"))
            .env("ASR_API_KEY", "test")
            .env("FLASH_API_KEY", "test")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                fs::File::create(self.run_dir.join("daemon.err")).unwrap(),
            ))
            .spawn()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.base_command(args).output().unwrap()
    }

    fn run_with_keys(&self, args: &[&str]) -> Output {
        self.base_command(args)
            .env("ASR_API_KEY", "test")
            .env("FLASH_API_KEY", "test")
            .output()
            .unwrap()
    }

    fn status_path(&self) -> PathBuf {
        self.state_dir.join("status.json")
    }

    fn send_socket(&self, action: &str) -> String {
        let mut stream = UnixStream::connect(&self.socket_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(format!("{{\"action\":\"{action}\"}}\n").as_bytes())
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn kill_daemon(mut daemon: Child) {
    daemon.kill().ok();
    daemon.wait().ok();
}

#[test]
fn help_lists_core_commands() {
    let output = Command::new(debug_exe()).arg("--help").output().unwrap();
    assert_success(&output);
    let text = stdout_text(&output);
    for command in [
        "daemon",
        "start-record",
        "stop-record",
        "toggle-record",
        "once",
        "doctor",
        "status",
        "copy-last",
    ] {
        assert!(text.contains(command), "missing {command} in help:\n{text}");
    }
}

#[test]
fn doctor_reports_configured_runtime_paths() {
    let harness = Harness::new();
    harness.looping_recorder();
    let output = harness
        .base_command(&["doctor"])
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .env("CLIPBOARD_COMMAND", "wl-copy")
        .output()
        .unwrap();
    assert_success(&output);
    let text = stdout_text(&output);
    assert!(text.contains(harness.recorder.to_str().unwrap()));
    assert!(text.contains(&harness.run_dir.display().to_string()));
    assert!(text.contains(&harness.socket_path.display().to_string()));
    assert!(text.contains("AUTO_COPY_TO_CLIPBOARD: false"));
    assert!(text.contains("ENABLE_NOTIFICATIONS: false"));
}

#[test]
fn start_record_without_daemon_fails() {
    let harness = Harness::new();
    let output = harness.run(&["start-record"]);
    assert!(!output.status.success());
    let combined = format!("{}{}", stdout_text(&output), stderr_text(&output));
    assert!(combined.contains("无法连接 daemon"), "{combined}");
}

#[test]
fn daemon_cli_flow_works_with_mock_server() {
    let harness = Harness::new();
    harness.looping_recorder();
    let (addr, server) = spawn_mock_server(MockBehavior::Success, 2);
    let daemon = harness.spawn_daemon(&addr);
    wait_for(&harness.socket_path);

    let start = harness.run(&["start-record"]);
    assert_success(&start);
    wait_for_state_audio(&harness.status_path());

    let stop = harness.run_with_keys(&["stop-record"]);
    assert_success(&stop);
    assert!(stdout_text(&stop).contains("已停止录音，正在转写"));
    let immediate_status = fs::read_to_string(harness.status_path()).unwrap();
    assert!(immediate_status.contains("\"last_event\": \"transcribing\""));

    let status = wait_for_event(&harness.status_path(), "pipeline_completed");
    assert!(status.contains("测试语音原文"));
    assert!(status.contains("测试语音整理后"));

    let leftover_wavs = fs::read_dir(&harness.run_dir)
        .unwrap()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("recording_") && name.ends_with(".wav")
        })
        .count();
    assert_eq!(
        leftover_wavs, 0,
        "temporary recording wav should be cleaned up"
    );

    let outputs: Vec<_> = fs::read_dir(&harness.output_dir).unwrap().collect();
    assert_eq!(outputs.len(), 1);
    let md = fs::read_to_string(outputs[0].as_ref().unwrap().path()).unwrap();
    assert!(md.contains("测试语音整理后"));

    let cli_status = harness.run(&["status"]);
    assert_success(&cli_status);
    let status_text = stdout_text(&cli_status);
    assert!(status_text.contains("daemon_running: yes"));
    assert!(status_text.contains("pipeline_completed"));

    kill_daemon(daemon);
    server.join().unwrap();
}

#[test]
fn toggle_record_flow_works_with_mock_server() {
    let harness = Harness::new();
    harness.looping_recorder();
    let (addr, server) = spawn_mock_server(MockBehavior::SlowSuccess, 2);
    let daemon = harness.spawn_daemon(&addr);
    wait_for(&harness.socket_path);

    let start = harness.run(&["toggle-record"]);
    assert_success(&start);
    assert!(stdout_text(&start).contains("已开始录音"));
    wait_for_state_audio(&harness.status_path());

    let stop = harness.run_with_keys(&["toggle-record"]);
    assert_success(&stop);
    assert!(stdout_text(&stop).contains("已停止录音，正在转写"));

    let while_transcribing = harness.run(&["toggle-record"]);
    assert_success(&while_transcribing);
    assert!(stdout_text(&while_transcribing).contains("正在转写"));

    let status = wait_for_event(&harness.status_path(), "pipeline_completed");
    assert!(status.contains("测试语音原文"));
    assert!(status.contains("测试语音整理后"));

    let leftover_wavs = fs::read_dir(&harness.run_dir)
        .unwrap()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with("recording_") && name.ends_with(".wav")
        })
        .count();
    assert_eq!(
        leftover_wavs, 0,
        "temporary recording wav should be cleaned up"
    );

    kill_daemon(daemon);
    server.join().unwrap();
}

#[test]
fn once_cli_flow_works_with_mock_server() {
    let harness = Harness::new();
    let (addr, server) = spawn_mock_server(MockBehavior::Success, 2);
    let output = harness
        .base_command(&["once", "--seconds", "1"])
        .env(
            "RECORDER_CMD",
            format!("/bin/cp {}", harness.fixture.display()),
        )
        .env("ASR_API_URL", format!("http://{addr}/chat/completions"))
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .output()
        .unwrap();
    assert_success(&output);
    let text = stdout_text(&output);
    assert!(text.contains("测试语音原文"), "{text}");
    assert!(text.contains("测试语音整理后"), "{text}");
    assert!(text.contains("已保存:"));
    let outputs: Vec<_> = fs::read_dir(&harness.output_dir).unwrap().collect();
    assert_eq!(outputs.len(), 1);
    server.join().unwrap();
}

#[test]
fn copy_last_uses_custom_clipboard_command() {
    let harness = Harness::new();
    let clip_out = harness.run_dir.join("clipboard.txt");
    let clip_cmd = harness.run_dir.join("fake-clip.sh");
    fs::write(
        &clip_cmd,
        format!("#!/usr/bin/env bash\ncat > '{}'\n", clip_out.display()),
    )
    .unwrap();
    Command::new("chmod")
        .args(["+x", clip_cmd.to_str().unwrap()])
        .status()
        .unwrap();
    fs::create_dir_all(&harness.state_dir).unwrap();
    fs::write(
        harness.status_path(),
        r#"{"recording":false,"last_polished_text":"剪贴板内容"}"#,
    )
    .unwrap();

    let output = harness
        .base_command(&["copy-last"])
        .env("AUTO_COPY_TO_CLIPBOARD", "true")
        .env("CLIPBOARD_COMMAND", clip_cmd.to_str().unwrap())
        .output()
        .unwrap();
    assert_success(&output);
    assert!(stdout_text(&output).contains("已复制最近一次整理文本"));
    wait_for(&clip_out);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let content = fs::read_to_string(&clip_out).unwrap_or_default();
        if content == "剪贴板内容" {
            break;
        }
        if Instant::now() >= deadline {
            panic!("clipboard content mismatch: {content:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn hanging_clipboard_does_not_block_pipeline_completion() {
    let harness = Harness::new();
    harness.looping_recorder();
    let hang = harness.run_dir.join("hang-clip.sh");
    let hang_pid = harness.run_dir.join("hang-clip.pid");
    fs::write(
        &hang,
        format!(
            "#!/usr/bin/env bash\necho $$ > '{}'\ncat >/dev/null\nexec sleep 60\n",
            hang_pid.display()
        ),
    )
    .unwrap();
    Command::new("chmod")
        .args(["+x", hang.to_str().unwrap()])
        .status()
        .unwrap();

    let (addr, server) = spawn_mock_server(MockBehavior::Success, 2);
    let daemon = harness
        .base_command(&["daemon"])
        .env("ASR_API_URL", format!("http://{addr}/chat/completions"))
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .env("AUTO_COPY_TO_CLIPBOARD", "true")
        .env("CLIPBOARD_COMMAND", hang.to_str().unwrap())
        .env("ENABLE_NOTIFICATIONS", "false")
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            fs::File::create(harness.run_dir.join("daemon.err")).unwrap(),
        ))
        .spawn()
        .unwrap();
    wait_for(&harness.socket_path);

    let start = harness.run(&["start-record"]);
    assert_success(&start);
    wait_for_state_audio(&harness.status_path());
    let stop = harness.run_with_keys(&["stop-record"]);
    assert_success(&stop);

    let started = Instant::now();
    let status = wait_for_event(&harness.status_path(), "pipeline_completed");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "pipeline should finish without waiting for clipboard"
    );
    assert!(status.contains("测试语音整理后"));

    kill_daemon(daemon);
    if let Ok(pid) = fs::read_to_string(&hang_pid) {
        let _ = Command::new("kill").args(["-9", pid.trim()]).status();
    }
    server.join().unwrap();
}

#[test]
fn saving_two_recordings_without_transcription_keeps_both_files() {
    let harness = Harness::new();
    harness.looping_recorder();
    let daemon = harness.spawn_daemon("127.0.0.1:1");
    wait_for(&harness.socket_path);
    for _ in 0..2 {
        assert_success(&harness.run(&["start-record"]));
        wait_for_state_audio(&harness.status_path());
        assert_success(&harness.run(&["save-record"]));
        let status = wait_for_event(&harness.status_path(), "recording_saved");
        let state: serde_json::Value = serde_json::from_str(&status).unwrap();
        let path = PathBuf::from(state["audio_path"].as_str().unwrap());
        assert_eq!(path.parent(), Some(harness.output_dir.as_path()));
        assert!(fs::metadata(path).unwrap().len() > 0);
        assert_eq!(state["recording"], false);
        assert!(state["last_output_path"].is_null());
    }
    assert_eq!(fs::read_dir(&harness.output_dir).unwrap().count(), 2);
    kill_daemon(daemon);
}

#[test]
fn cancel_record_discards_audio_without_pipeline() {
    let harness = Harness::new();
    harness.looping_recorder();
    let (addr, server) = spawn_mock_server(MockBehavior::Success, 0);
    let daemon = harness.spawn_daemon(&addr);
    wait_for(&harness.socket_path);

    let start = harness.run(&["start-record"]);
    assert_success(&start);
    wait_for_state_audio(&harness.status_path());
    let audio_path = {
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(harness.status_path()).unwrap()).unwrap();
        PathBuf::from(state["audio_path"].as_str().unwrap())
    };
    assert!(audio_path.exists());

    let response = harness.send_socket("cancel-record");
    assert!(response.contains("已取消录音"), "{response}");
    let status = wait_for_event(&harness.status_path(), "recording_cancelled");
    assert!(!audio_path.exists());
    assert!(!status.contains("pipeline_completed"));
    assert!(
        !harness.output_dir.exists() || fs::read_dir(&harness.output_dir).unwrap().next().is_none()
    );

    kill_daemon(daemon);
    drop(server);
}

#[test]
fn stop_without_recording_fails() {
    let harness = Harness::new();
    harness.looping_recorder();
    let (addr, server) = spawn_mock_server(MockBehavior::Success, 0);
    let daemon = harness.spawn_daemon(&addr);
    wait_for(&harness.socket_path);

    let stop = harness.run(&["stop-record"]);
    assert!(!stop.status.success());
    let combined = format!("{}{}", stdout_text(&stop), stderr_text(&stop));
    assert!(combined.contains("当前没有录音任务"), "{combined}");

    kill_daemon(daemon);
    drop(server);
}

#[test]
fn empty_recording_fails_stop() {
    let harness = Harness::new();
    harness.empty_recorder();
    let (addr, server) = spawn_mock_server(MockBehavior::Success, 0);
    let daemon = harness.spawn_daemon(&addr);
    wait_for(&harness.socket_path);

    let start = harness.run(&["start-record"]);
    assert_success(&start);
    wait_for_event(&harness.status_path(), "recording_started");

    let stop = harness.run_with_keys(&["stop-record"]);
    assert!(!stop.status.success());
    let combined = format!("{}{}", stdout_text(&stop), stderr_text(&stop));
    assert!(combined.contains("录音文件为空"), "{combined}");

    kill_daemon(daemon);
    drop(server);
}

#[test]
fn recorder_stop_sends_sigint_so_wav_can_be_finalized() {
    let harness = Harness::new();
    let flag = harness.run_dir.join("sigint.flag");
    harness.sigint_recorder(&flag);
    let (addr, server) = spawn_mock_server(MockBehavior::Success, 2);
    let daemon = harness.spawn_daemon(&addr);
    wait_for(&harness.socket_path);

    let start = harness.run(&["start-record"]);
    assert_success(&start);
    wait_for_event(&harness.status_path(), "recording_started");
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(harness.status_path()).unwrap()).unwrap();
    wait_for(Path::new(&format!(
        "{}.ready",
        state["audio_path"].as_str().unwrap()
    )));

    let stop = harness.run_with_keys(&["stop-record"]);
    assert_success(&stop);
    wait_for(&flag);
    assert_eq!(fs::read_to_string(&flag).unwrap().trim(), "interrupted");
    wait_for_event(&harness.status_path(), "pipeline_completed");

    kill_daemon(daemon);
    server.join().unwrap();
}

#[test]
fn pipeline_failure_sets_error_state() {
    let harness = Harness::new();
    harness.looping_recorder();
    let (addr, server) = spawn_mock_server(MockBehavior::ServerError, 1);
    let daemon = harness.spawn_daemon(&addr);
    wait_for(&harness.socket_path);

    let start = harness.run(&["start-record"]);
    assert_success(&start);
    wait_for_state_audio(&harness.status_path());
    let stop = harness.run_with_keys(&["stop-record"]);
    assert_success(&stop);

    let status = wait_for_event(&harness.status_path(), "pipeline_failed");
    assert!(status.contains("error"), "{status}");
    assert!(
        status.contains("mock asr failed"),
        "API error detail should be preserved: {status}"
    );

    kill_daemon(daemon);
    server.join().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn install_tray_autostart_writes_desktop_file() {
    let harness = Harness::new();
    let fake_home = harness.run_dir.join("home");
    fs::create_dir_all(&fake_home).unwrap();
    let output = Command::new(debug_exe())
        .arg("install-tray-autostart")
        .env("HOME", &fake_home)
        .output()
        .unwrap();
    assert_success(&output);
    let desktop = fake_home.join(".config/autostart/opentyless-tray.desktop");
    assert!(desktop.exists());
    let content = fs::read_to_string(desktop).unwrap();
    assert!(content.contains("OpenTyless Tray"));
    assert!(content.contains("tray"));
}

#[cfg(target_os = "linux")]
#[test]
fn install_tray_service_writes_unit_file() {
    let temp = tempdir().unwrap();
    let fake_home = temp.path().join("home");
    fs::create_dir_all(&fake_home).unwrap();

    let output = Command::new(debug_exe())
        .arg("install-tray-service")
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && stderr.contains("systemctl") {
        eprintln!("skipping: systemctl not usable in test env");
        return;
    }

    let unit_path = fake_home.join(".config/systemd/user/opentyless-tray.service");
    assert!(unit_path.exists(), "unit file should be created");
    let content = fs::read_to_string(&unit_path).unwrap();
    assert!(content.contains("Restart=always"));
    assert!(content.contains("opentyless.service"));
    assert!(content.contains("Wants=opentyless.service"));
    assert!(content.contains("tray"));
    assert!(content.contains("graphical-session.target"));
    assert!(
        content.contains("EnvironmentFile=-") && content.contains(".config/opentyless/.env"),
        "unit should pin an optional XDG env file: {content}"
    );
    assert!(
        content.contains(".config/opentyless") && content.contains("WorkingDirectory="),
        "unit should not depend on the source checkout: {content}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn uninstall_tray_service_removes_unit_file() {
    let temp = tempdir().unwrap();
    let fake_home = temp.path().join("home");
    let unit_dir = fake_home.join(".config/systemd/user");
    fs::create_dir_all(&unit_dir).unwrap();
    let unit_path = unit_dir.join("opentyless-tray.service");
    fs::write(&unit_path, "[Unit]\nDescription=test\n").unwrap();

    let output = Command::new(debug_exe())
        .arg("uninstall-tray-service")
        .env("HOME", &fake_home)
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && stderr.contains("systemctl") {
        eprintln!("skipping: systemctl not usable in test env");
        return;
    }

    assert!(
        !unit_path.exists(),
        "unit file should be removed after uninstall"
    );
}

#[test]
fn hyprland_shortcut_install_is_idempotent_and_uninstallable() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/hyprland_shortcut_e2e.sh");
    let output = Command::new("bash").arg(&script).output().unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_service_install_preserves_existing_env_and_writes_launch_agent() {
    let temp = tempdir().unwrap();
    let config = temp.path().join(".config/opentyless");
    fs::create_dir_all(&config).unwrap();
    let env_file = config.join(".env");
    let original = "DASHSCOPE_API_KEY='test-sentinel'\n";
    fs::write(&env_file, original).unwrap();
    let output = Command::new(debug_exe())
        .arg("install-service")
        .current_dir(&config)
        .env("HOME", temp.path())
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert_success(&output);
    assert_eq!(fs::read_to_string(env_file).unwrap(), original);
    let agent = fs::read_to_string(
        temp.path()
            .join("Library/LaunchAgents/local.opentyless.daemon.plist"),
    )
    .unwrap();
    assert!(agent.contains("RunAtLoad"));
    assert!(agent.contains("KeepAlive"));
    assert!(agent.contains(config.to_str().unwrap()));
    assert!(!agent.contains("systemctl"));
}

#[test]
fn daemon_sigterm_stops_the_microphone_child_and_removes_socket() {
    let harness = Harness::new();
    harness.looping_recorder();
    let mut daemon = harness.spawn_daemon("127.0.0.1:1");
    wait_for(&harness.socket_path);
    assert_success(&harness.run(&["start-record"]));
    wait_for_state_audio(&harness.status_path());
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(harness.status_path()).unwrap()).unwrap();
    let recorder_pid = state["recorder_pid"].as_u64().unwrap() as i32;
    unsafe {
        libc::kill(daemon.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            daemon.kill().ok();
            panic!("daemon did not exit gracefully");
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        unsafe { libc::kill(recorder_pid, 0) },
        -1,
        "recorder must not outlive daemon"
    );
    assert!(!harness.socket_path.exists());
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(harness.status_path()).unwrap()).unwrap();
    assert_eq!(state["recording"], false);
    assert_eq!(state["last_event"], "daemon_stopped");
}

#[test]
fn ten_minute_recording_sends_two_asr_requests_then_polishes_the_combined_text() {
    let harness = Harness::new();
    write_fixture(&harness.fixture, 600 * 8000);
    let (addr, server) = spawn_mock_server(MockBehavior::LongRecording, 3);
    let output = harness
        .base_command(&["transcribe-file", harness.fixture.to_str().unwrap()])
        .env("FLASH_MODEL", "deepseek-flash")
        .env("ASR_MODEL", "qwen-audio-3.1-asr-flash")
        .env("ASR_API_URL", format!("http://{addr}/native-asr"))
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["raw"], "第一段原文\n第二段原文");
    assert_eq!(response["polished"], "第一段原文。第二段原文。");
    assert!(!harness.state_dir.join("status.json").exists());
    server.join().unwrap();
}

#[test]
fn polish_text_replays_raw_without_asr_credentials_or_side_effects() {
    let harness = Harness::new();
    let isolated_config = harness.run_dir.join("xdg-config");
    fs::create_dir_all(&isolated_config).unwrap();
    let flash_vocab = harness.run_dir.join("flash_vocab.json");
    fs::write(&flash_vocab, r#"{"Qwen":["千问"],"Codex":[]}"#).unwrap();

    let (addr, server) = spawn_mock_server(MockBehavior::Success, 2);
    let output = harness
        .base_command(&[
            "polish-text",
            "测试语音原文 千问",
            "--flash-vocab-file",
            flash_vocab.to_str().unwrap(),
        ])
        .current_dir(&harness.run_dir)
        .env("XDG_CONFIG_HOME", &isolated_config)
        .env("ASR_VOCABULARY_FILE", "/var/empty/missing-asr.json")
        .env("FLASH_VOCABULARY_FILE", "/var/empty/missing-flash.json")
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("FLASH_API_KEY", "test")
        .env_remove("ASR_API_KEY")
        .env_remove("DASHSCOPE_API_KEY")
        .output()
        .unwrap();
    assert_success(&output);
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["raw"], "测试语音原文 千问");
    assert_eq!(response["polished"], "测试语音整理后");
    assert_eq!(response["hints"], serde_json::json!(["Qwen"]));
    assert_eq!(response["strict_retry"], false);
    assert_eq!(response["fell_back_to_raw"], false);
    assert!(!harness.state_dir.join("status.json").exists());

    // --no-flash-vocab also bypasses broken default ASR/Flash vocabulary env files.
    let disabled = harness
        .base_command(&["polish-text", "测试语音原文 千问", "--no-flash-vocab"])
        .current_dir(&harness.run_dir)
        .env("XDG_CONFIG_HOME", &isolated_config)
        .env("ASR_VOCABULARY_FILE", "/var/empty/missing-asr.json")
        .env("FLASH_VOCABULARY_FILE", "/var/empty/missing-flash.json")
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("FLASH_API_KEY", "test")
        .env_remove("ASR_API_KEY")
        .env_remove("DASHSCOPE_API_KEY")
        .output()
        .unwrap();
    assert_success(&disabled);
    let disabled_resp: serde_json::Value = serde_json::from_slice(&disabled.stdout).unwrap();
    assert_eq!(disabled_resp["hints"], serde_json::json!([]));
    server.join().unwrap();
}

#[test]
fn http_no_proxy_bypasses_broken_proxy_env() {
    let harness = Harness::new();
    let isolated_config = harness.run_dir.join("xdg-config");
    fs::create_dir_all(&isolated_config).unwrap();
    let (addr, server) = spawn_mock_server(MockBehavior::Success, 1);

    let output = harness
        .base_command(&["polish-text", "测试语音原文", "--no-flash-vocab"])
        .current_dir(&harness.run_dir)
        .env("XDG_CONFIG_HOME", &isolated_config)
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .env("https_proxy", "http://127.0.0.1:1")
        .env("ALL_PROXY", "socks5://127.0.0.1:1")
        .env("all_proxy", "socks5://127.0.0.1:1")
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .env("HTTP_NO_PROXY", "true")
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("FLASH_API_KEY", "test")
        .output()
        .unwrap();
    assert_success(&output);
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["polished"], "测试语音整理后");
    server.join().unwrap();
}

#[test]
fn flash_failure_falls_back_to_raw_and_logs_stage_timings() {
    let harness = Harness::new();
    harness.looping_recorder();
    let (addr, server) = spawn_mock_server(MockBehavior::FlashError, 2);
    let stdout_path = harness.run_dir.join("daemon.out");
    let stderr_path = harness.run_dir.join("daemon.err");
    let mut daemon = harness
        .base_command(&["daemon"])
        .env("ASR_API_URL", format!("http://{addr}/chat/completions"))
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .stdout(Stdio::from(fs::File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()))
        .spawn()
        .unwrap();
    wait_for(&harness.socket_path);

    assert_success(&harness.run(&["start-record"]));
    wait_for_state_audio(&harness.status_path());
    assert_success(&harness.run_with_keys(&["stop-record"]));

    let status_raw = wait_for_event(&harness.status_path(), "pipeline_completed");
    let status: serde_json::Value = serde_json::from_str(&status_raw).unwrap();
    assert_eq!(status["last_raw_text"], "测试语音原文");
    assert_eq!(status["last_polished_text"], "测试语音原文");
    assert_eq!(status["fell_back_to_raw"], true);
    assert!(
        status["error"].is_null(),
        "Flash fallback must not set clipboard error state: {status_raw}"
    );

    let stdout = fs::read_to_string(&stdout_path).unwrap();
    assert!(stdout.contains("asr_ms="), "{stdout}");
    assert!(stdout.contains("flash_ms="), "{stdout}");
    assert!(stdout.contains("total_ms="), "{stdout}");
    assert!(stdout.contains("fell_back_to_raw=true"), "{stdout}");
    assert!(stdout.contains("flash_fallback=true"), "{stdout}");

    let stderr = fs::read_to_string(&stderr_path).unwrap();
    assert!(
        stderr.contains("flash failed, fell back to raw") && stderr.contains("mock flash failed"),
        "{stderr}"
    );

    daemon.kill().ok();
    daemon.wait().ok();
    server.join().unwrap();
}

#[test]
fn no_words_asr_sets_pipeline_empty_without_error_or_clobbering_last_result() {
    let harness = Harness::new();
    harness.looping_recorder();
    fs::create_dir_all(&harness.state_dir).unwrap();
    fs::write(
        harness.status_path(),
        r#"{"recording":false,"last_raw_text":"上一条原文","last_polished_text":"上一条精修"}"#,
    )
    .unwrap();

    let (addr, server) = spawn_mock_server(MockBehavior::NoWords, 1);
    let stdout_path = harness.run_dir.join("daemon.out");
    let stderr_path = harness.run_dir.join("daemon.err");
    let mut daemon = harness
        .base_command(&["daemon"])
        .env("ASR_API_URL", format!("http://{addr}/chat/completions"))
        .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .stdout(Stdio::from(fs::File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()))
        .spawn()
        .unwrap();
    wait_for(&harness.socket_path);

    assert_success(&harness.run(&["start-record"]));
    wait_for_state_audio(&harness.status_path());
    assert_success(&harness.run_with_keys(&["stop-record"]));

    let status_raw = wait_for_event(&harness.status_path(), "pipeline_empty");
    let status: serde_json::Value = serde_json::from_str(&status_raw).unwrap();
    assert!(
        status["error"].is_null(),
        "no-words must not set error: {status_raw}"
    );
    assert_eq!(status["last_polished_text"], "上一条精修");

    let stdout = fs::read_to_string(&stdout_path).unwrap();
    assert!(
        stdout.contains("pipeline skipped (no speech detected)"),
        "{stdout}"
    );
    let stderr = fs::read_to_string(&stderr_path).unwrap();
    assert!(
        !stderr.contains("pipeline failed"),
        "no-words should not spam error log: {stderr}"
    );

    daemon.kill().ok();
    daemon.wait().ok();
    server.join().unwrap();
}
