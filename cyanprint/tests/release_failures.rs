#![cfg(unix)]

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

fn executable(path: &Path, source: &str) {
    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("bash"))
        .find(|path| path.is_file())
        .expect("bash is required to run publisher fixtures");
    std::fs::write(path, format!("#!{}\n{source}", bash.display())).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn fixture_path(bin: &Path) -> OsString {
    let original = std::env::var_os("PATH").unwrap();
    std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&original)))
        .unwrap()
}

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../scripts")
        .join(name)
}

#[test]
fn semantic_release_failure_reaches_caller() {
    let project = tempfile::tempdir().unwrap();
    let bin = project.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    executable(&bin.join("sg"), "exit 42\n");
    // The release script removes hooks relative to its working directory, never this checkout.
    std::fs::create_dir_all(project.path().join(".git/hooks")).unwrap();
    let output = Command::new("bash")
        .arg(script("release.sh"))
        .current_dir(project.path())
        .env("PATH", fixture_path(&bin))
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(42),
        "semantic release failure must reach the caller"
    );
}

struct RejectedUpload {
    url: String,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl RejectedUpload {
    fn new(status: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (server_requests, server_stop) = (requests.clone(), stop.clone());
        let worker = thread::spawn(move || {
            while !server_stop.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("upload fixture: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                {
                    let mut reader = BufReader::new(&mut stream);
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    assert!(request.starts_with("POST /upload "));
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        if header == "\r\n" || header.is_empty() {
                            break;
                        }
                        if let Some((_, value)) = header
                            .split_once(':')
                            .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                }
                server_requests.fetch_add(1, Ordering::SeqCst);
                let body = "fixture upload rejected";
                write!(stream, "HTTP/1.1 {status} Rejected\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        Self {
            url,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for RejectedUpload {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn fury_http_errors_stop_publication() {
    let real_curl = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|directory| directory.join("curl"))
        .find(|path| path.is_file())
        .expect("curl is required to check upload error handling");
    let formats = ["deb", "rpm", "apk"];
    for status in [401, 500] {
        for (first, format) in formats.iter().enumerate() {
            let project = tempfile::tempdir().unwrap();
            let bin = project.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            std::fs::create_dir(project.path().join("dist")).unwrap();
            for extension in &formats[first..] {
                std::fs::write(
                    project.path().join(format!("dist/fixture.{extension}")),
                    "fixture package\n",
                )
                .unwrap();
            }
            // Preserve every curl flag and use real HTTP status handling, but only against loopback.
            executable(
                &bin.join("curl"),
                r#"set -euo pipefail
args=()
seen=false
for arg in "$@"; do
  case "$arg" in
    https://fixture-only@push.fury.io/atomicloud/) args+=("${TEST_UPLOAD_URL}"); seen=true ;;
    http*://*) exit 91 ;;
    *) args+=("$arg") ;;
  esac
done
[ "$seen" = true ] || exit 92
exec "${TEST_REAL_CURL}" --noproxy '*' "${args[@]}"
"#,
            );
            let server = RejectedUpload::new(status);
            let output = Command::new("bash")
                .arg(script("fury.sh"))
                .current_dir(project.path())
                .env("PATH", fixture_path(&bin))
                .env("FURY_TOKEN", "fixture-only")
                .env("TEST_REAL_CURL", &real_curl)
                .env("TEST_UPLOAD_URL", &server.url)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(22),
                "Fury HTTP {status} must fail the upload ({format})"
            );
            assert_eq!(
                server.requests.load(Ordering::SeqCst),
                1,
                "stop before uploading another format"
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains("✅ pushed"));
        }
    }
}
