use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::tempdir;

#[test]
fn slow_notifications_do_not_block_recording_and_replace_the_previous_banner() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    struct DaemonGuard(std::process::Child);
    impl Drop for DaemonGuard {
        fn drop(&mut self) {
            self.0.kill().ok();
            self.0.wait().ok();
        }
    }

    let temp = tempdir().unwrap();
    let recorder = temp.path().join("recorder");
    let notifier = temp.path().join("notify-send");
    let calls = temp.path().join("notifications");
    fs::write(&recorder, "#!/bin/sh\nexec sleep 30\n").unwrap();
    fs::write(
        &notifier,
        "#!/bin/sh\nprintf '%s\\n' BEGIN \"$@\" END >> \"$NOTIFICATION_LOG\"\nsleep 2\nprintf '42\\n'\n",
    )
    .unwrap();
    for path in [&recorder, &notifier] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let socket = temp.path().join("run/opentyless.sock");
    let _daemon = DaemonGuard(
        Command::new(env!("CARGO_BIN_EXE_opentyless-rs"))
            .arg("daemon")
            .env("RUN_DIR", temp.path().join("run"))
            .env("STATE_DIR", temp.path().join("state"))
            .env("SOCKET_PATH", &socket)
            .env("RECORDER_CMD", &recorder)
            .env("ENABLE_NOTIFICATIONS", "true")
            .env("NOTIFICATION_LOG", &calls)
            .env("PATH", format!("{}:/usr/bin:/bin", temp.path().display()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for(&socket);

    let send = |action: &str| {
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        writeln!(stream, "{{\"action\":\"{action}\"}}").unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["ok"], true, "{response}");
    };
    send("start-record");
    wait_for(&calls); // The notification worker is now sleeping for two seconds.
    send("cancel-record"); // Must return before the slow notifier finishes.

    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let log = fs::read_to_string(&calls).unwrap();
        if log.contains("已取消录音") {
            assert!(log.contains("开始录音"));
            assert!(log.contains("--replace-id\n42\n"), "{log}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "missing replacement notification: {log}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn handle_connection(mut stream: TcpStream) {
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
    reader.read_exact(&mut body).unwrap();
    let body_str = String::from_utf8_lossy(&body);
    let request_body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let response_body = if body_str.contains("qwen-audio-3.1-asr-flash") {
        assert_eq!(request_body["parameters"]["vocabulary"]["Codex"], 4);
        assert_eq!(
            request_body["parameters"]["language_hints"],
            serde_json::json!(["zh", "en"])
        );
        assert!(request_body["input"]["messages"].is_array());
        r#"{"output":{"output":{"sentence":{"text":"测试语音原文"}}}}"#
    } else if body_str.contains("qwen3-asr-flash") {
        r#"{"choices":[{"message":{"content":[{"type":"text","text":"测试语音原文"}]}}]}"#
    } else {
        assert_eq!(request_body["response_format"]["type"], "json_object");
        assert_eq!(request_body["temperature"], 0.1);
        assert_eq!(request_body["seed"], 7);
        let user_content = request_body["messages"][1]["content"].as_str().unwrap();
        assert!(user_content.contains("<raw_transcript>"));
        assert!(user_content.contains("测试语音原文"));
        r#"{"choices":[{"message":{"content":"{\"text\":\"测试语音整理后\"}"}}]}"#
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response_body.len(),
        response_body
    );
    stream.write_all(response.as_bytes()).unwrap();
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("path not ready: {}", path.display());
}

fn wait_for_state_audio(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path) {
            if let Ok(state) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(audio_path) = state.get("audio_path").and_then(|v| v.as_str()) {
                    if Path::new(audio_path).exists() {
                        return;
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("audio path not ready: {}", path.display());
}

#[test]
fn daemon_cli_flow_works_with_mock_server() {
    let temp = tempdir().unwrap();
    let run_dir = temp.path().join("run");
    let state_dir = temp.path().join("state");
    let output_dir = temp.path().join("outputs");
    fs::create_dir_all(&run_dir).unwrap();

    let fixture = run_dir.join("fixture.wav");
    fs::write(&fixture, b"RIFF....WAVE").unwrap();
    let recorder = run_dir.join("fake-recorder.sh");
    fs::write(
        &recorder,
        format!(
            "#!/usr/bin/env bash\ncp '{}' \"$1\"\nwhile true; do sleep 1; done\n",
            fixture.display()
        ),
    )
    .unwrap();
    Command::new("chmod")
        .args(["+x", recorder.to_str().unwrap()])
        .status()
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream);
        }
    });

    let exe = std::env::current_dir()
        .unwrap()
        .join("target/debug/opentyless-rs");
    let socket_path = run_dir.join("opentyless.sock");
    let mut daemon = Command::new(&exe)
        .arg("daemon")
        .env("RUN_DIR", &run_dir)
        .env("STATE_DIR", &state_dir)
        .env("OUTPUT_DIR", &output_dir)
        .env("SOCKET_PATH", &socket_path)
        .env("RECORDER_CMD", recorder.to_str().unwrap())
        .env("ASR_API_URL", format!("http://{}/chat/completions", addr))
        .env("FLASH_API_URL", format!("http://{}/chat/completions", addr))
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .env("AUTO_COPY_TO_CLIPBOARD", "false")
        .env("ENABLE_NOTIFICATIONS", "false")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    wait_for(&socket_path);

    let start = Command::new(&exe)
        .arg("start-record")
        .env("RUN_DIR", &run_dir)
        .env("STATE_DIR", &state_dir)
        .env("OUTPUT_DIR", &output_dir)
        .env("SOCKET_PATH", &socket_path)
        .output()
        .unwrap();
    assert!(start.status.success());
    wait_for_state_audio(&state_dir.join("status.json"));

    let stop = Command::new(&exe)
        .arg("stop-record")
        .env("RUN_DIR", &run_dir)
        .env("STATE_DIR", &state_dir)
        .env("OUTPUT_DIR", &output_dir)
        .env("SOCKET_PATH", &socket_path)
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .output()
        .unwrap();
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(String::from_utf8_lossy(&stop.stdout).contains("已停止录音，正在转写"));

    let immediate_status = fs::read_to_string(state_dir.join("status.json")).unwrap();
    assert!(immediate_status.contains("\"last_event\": \"transcribing\""));

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        let status = fs::read_to_string(state_dir.join("status.json")).unwrap_or_default();
        if status.contains("pipeline_completed") {
            break status;
        }
        if Instant::now() >= deadline {
            panic!("daemon flow did not complete in time");
        }
        thread::sleep(Duration::from_millis(100));
    };
    assert!(status.contains("测试语音原文"));
    assert!(status.contains("测试语音整理后"));

    let outputs: Vec<_> = fs::read_dir(&output_dir).unwrap().collect();
    assert_eq!(outputs.len(), 1);
    let md = fs::read_to_string(outputs[0].as_ref().unwrap().path()).unwrap();
    assert!(md.contains("测试语音整理后"));

    daemon.kill().ok();
    daemon.wait().ok();
    server.join().unwrap();
}

#[test]
fn toggle_record_flow_works_with_mock_server() {
    let temp = tempdir().unwrap();
    let run_dir = temp.path().join("run");
    let state_dir = temp.path().join("state");
    let output_dir = temp.path().join("outputs");
    fs::create_dir_all(&run_dir).unwrap();

    let fixture = run_dir.join("fixture.wav");
    fs::write(&fixture, b"RIFF....WAVE").unwrap();
    let recorder = run_dir.join("fake-recorder.sh");
    fs::write(
        &recorder,
        format!(
            "#!/usr/bin/env bash\ncp '{}' \"$1\"\nwhile true; do sleep 1; done\n",
            fixture.display()
        ),
    )
    .unwrap();
    Command::new("chmod")
        .args(["+x", recorder.to_str().unwrap()])
        .status()
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream);
        }
    });

    let exe = std::env::current_dir()
        .unwrap()
        .join("target/debug/opentyless-rs");
    let socket_path = run_dir.join("opentyless.sock");
    let mut daemon = Command::new(&exe)
        .arg("daemon")
        .env("RUN_DIR", &run_dir)
        .env("STATE_DIR", &state_dir)
        .env("OUTPUT_DIR", &output_dir)
        .env("SOCKET_PATH", &socket_path)
        .env("RECORDER_CMD", recorder.to_str().unwrap())
        .env("ASR_API_URL", format!("http://{}/chat/completions", addr))
        .env("FLASH_API_URL", format!("http://{}/chat/completions", addr))
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .env("AUTO_COPY_TO_CLIPBOARD", "false")
        .env("ENABLE_NOTIFICATIONS", "false")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    wait_for(&socket_path);

    let start = Command::new(&exe)
        .arg("toggle-record")
        .env("RUN_DIR", &run_dir)
        .env("STATE_DIR", &state_dir)
        .env("OUTPUT_DIR", &output_dir)
        .env("SOCKET_PATH", &socket_path)
        .output()
        .unwrap();
    assert!(start.status.success());
    assert!(String::from_utf8_lossy(&start.stdout).contains("已开始录音"));
    wait_for_state_audio(&state_dir.join("status.json"));

    let stop = Command::new(&exe)
        .arg("toggle-record")
        .env("RUN_DIR", &run_dir)
        .env("STATE_DIR", &state_dir)
        .env("OUTPUT_DIR", &output_dir)
        .env("SOCKET_PATH", &socket_path)
        .env("ASR_API_KEY", "test")
        .env("FLASH_API_KEY", "test")
        .output()
        .unwrap();
    assert!(stop.status.success());
    assert!(String::from_utf8_lossy(&stop.stdout).contains("已停止录音，正在转写"));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = fs::read_to_string(state_dir.join("status.json")).unwrap_or_default();
        if status.contains("pipeline_completed") {
            assert!(status.contains("测试语音原文"));
            assert!(status.contains("测试语音整理后"));
            break;
        }
        if Instant::now() >= deadline {
            panic!("toggle flow did not complete in time");
        }
        thread::sleep(Duration::from_millis(100));
    }

    daemon.kill().ok();
    daemon.wait().ok();
    server.join().unwrap();
}

fn debug_exe() -> PathBuf {
    std::env::current_dir()
        .unwrap()
        .join("target/debug/opentyless-rs")
}

fn mock_systemctl(temp: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let bin = temp.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let systemctl = bin.join("systemctl");
    fs::write(&systemctl, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:/usr/bin:/bin", bin.display())
}

#[test]
fn install_tray_service_writes_unit_file() {
    let temp = tempdir().unwrap();
    let fake_home = temp.path().join("home");
    fs::create_dir_all(&fake_home).unwrap();
    let env_file = temp.path().join(".env");
    fs::write(&env_file, "ASR_API_KEY=test\n").unwrap();

    let output = Command::new(debug_exe())
        .arg("install-tray-service")
        .env("PATH", mock_systemctl(temp.path()))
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

    let unit_path = fake_home.join(".config/systemd/user/opentyless-tray.service");
    assert!(unit_path.exists(), "unit file should be created");
    let content = fs::read_to_string(&unit_path).unwrap();
    assert!(content.contains("Restart=always"));
    assert!(content.contains("opentyless.service"));
    assert!(content.contains("tray"));
    assert!(content.contains("graphical-session.target"));
}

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
        .env("PATH", mock_systemctl(temp.path()))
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
fn native_file_transcription_uses_shared_vocabulary_without_daemon_state() {
    for raw_only in [false, true] {
        let temp = tempdir().unwrap();
        let audio = temp.path().join("fixture.wav");
        fs::write(&audio, b"RIFF....WAVE").unwrap();
        let vocabulary = temp.path().join("vocabulary.json");
        fs::write(&vocabulary, r#"{"Codex":4}"#).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..if raw_only { 1 } else { 2 } {
                handle_connection(listener.accept().unwrap().0);
            }
        });
        let mut command = Command::new(env!("CARGO_BIN_EXE_opentyless-rs"));
        command
            .current_dir(temp.path())
            .args(["transcribe-file", audio.to_str().unwrap()])
            .env("ASR_MODEL", "qwen-audio-3.1-asr-flash")
            .env("ASR_API_URL", format!("http://{addr}/native-asr"))
            .env("FLASH_API_URL", format!("http://{addr}/chat/completions"))
            .env("ASR_API_KEY", "test")
            .env("FLASH_API_KEY", "test")
            .env("ASR_VOCABULARY_FILE", vocabulary)
            .env("STATE_DIR", temp.path().join("state"))
            .env("AUTO_COPY_TO_CLIPBOARD", "false");
        if raw_only {
            command.arg("--raw-only");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["raw"], "测试语音原文");
        if raw_only {
            assert!(response["polished"].is_null());
        } else {
            assert_eq!(response["polished"], "测试语音整理后");
        }
        assert!(!temp.path().join("state/status.json").exists());
        server.join().unwrap();
    }
}
