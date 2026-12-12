//! Keyed creator delivery over real stdio. A call refused before dispatch frees its
//! request key for a same-key retry; one whose frame was written keeps it and a retry
//! reports OUTCOME_UNKNOWN. The daemon is a fake fixed socket answering only
//! session.ping and a scripted mutation. Document-lock and frame-delivery
//! barriers separate cancellation before dispatch from losing an answer.
use ba_mcp::{McpServer, SessionClient, SessionClientOptions};
use ba_protocol::error::{ErrorBody, ErrorCode};
use ba_protocol::transport::{self, Stream};
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SESSION: &str = "keyed";
const KEY: &str = "one-key";
const WAIT: Duration = Duration::from_secs(15);

struct Root(PathBuf);
impl Root {
    fn new(tag: &str) -> Self {
        let dir = transport::test_root().join(format!("ba-keyed-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

enum Step {
    Reply(Option<ErrorCode>),
    RejectWrites,
    LoseReply,
    Delivered(Sender<()>),
}
struct Fake {
    socket: PathBuf,
    sent: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<()>>,
}
impl Fake {
    fn start(dir: &Path, steps: Vec<Step>) -> Self {
        let socket = dir.join("daemon.sock");
        let listener = transport::bind(&socket).unwrap();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let thread = thread::spawn(move || {
            for step in steps {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let Ok(Some(ping)) = read_frame::<_, Request>(&mut stream) else {
                    continue;
                };
                // Let identity succeed but make the mutation's first write fail.
                if matches!(step, Step::RejectWrites) {
                    stream.shutdown(std::net::Shutdown::Read).unwrap();
                }
                let pong = json!({"pong": true, "session_id": SESSION});
                write_frame(&mut stream, &Response::ok(ping.id, pong, 0.0)).unwrap();
                match step {
                    Step::Reply(code) => {
                        let Some(request) = command(&mut stream, &log, WAIT) else {
                            continue;
                        };
                        let response = match code {
                            Some(code) => {
                                Response::err(request.id, ErrorBody::new(code, "refused"), 0.0)
                            }
                            None => Response::ok(request.id, json!({"reset": true}), 0.0),
                        };
                        write_frame(&mut stream, &response).unwrap();
                    }
                    Step::LoseReply => {
                        let _ = command(&mut stream, &log, WAIT);
                    }
                    Step::Delivered(started) => {
                        let delivered =
                            command(&mut stream, &log, WAIT).expect("mutation delivered");
                        assert_eq!(delivered.cmd, "session.reset");
                        started.send(()).unwrap();
                        // The transport must shut down the in-flight socket.
                        assert!(read_frame::<_, Request>(&mut stream).unwrap().is_none());
                    }
                    Step::RejectWrites => {}
                }
            }
        });
        Self {
            socket,
            sent,
            thread: Some(thread),
        }
    }
    fn commands(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
    fn finish(&mut self) {
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
fn command(stream: &mut Stream, log: &Mutex<Vec<String>>, wait: Duration) -> Option<Request> {
    stream.set_read_timeout(Some(wait)).ok()?;
    let request = read_frame::<_, Request>(stream).ok()??;
    log.lock().unwrap().push(request.cmd.clone());
    Some(request)
}

struct Mcp {
    stdin: Option<Stream>,
    stdout: BufReader<Stream>,
    server: Option<JoinHandle<std::io::Result<usize>>>,
}
impl Mcp {
    fn start(root: &Path, socket: Option<&Path>) -> Self {
        let options = SessionClientOptions {
            session_id: SESSION.into(),
            runtime_dir: Some(root.into()),
            socket_path: socket.map(Path::to_path_buf),
            token: None,
            autostart: false,
            respect_env: false,
            daemon_bin: None,
            cli_bin: None,
        };
        let mut server = McpServer::new(Box::new(SessionClient::new(options.clone())));
        server.enable_routing(options);
        let (stdin, feed) = transport::pair().unwrap();
        let (stdout, sink) = transport::pair().unwrap();
        stdout
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let handle =
            thread::spawn(move || ba_mcp::stdio::serve(&mut server, BufReader::new(feed), sink));
        Self {
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            server: Some(handle),
        }
    }
    fn send(&mut self, frame: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{frame}").unwrap();
    }
    fn reply(&mut self, id: i64) -> Value {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "stdio closed before {id}"
            );
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == json!(id) {
                return frame;
            }
        }
    }
    fn call(&mut self, id: i64, key: &str) -> Value {
        self.send(call_frame(id, key));
        self.reply(id)
    }
    /// EOF; the server returns only after shutdown cancelled admitted work.
    fn close(&mut self) {
        self.stdin = None;
        self.server.take().unwrap().join().unwrap().unwrap();
    }
}

fn meta() -> Value {
    json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}})
}
fn call_frame(id: i64, key: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
        "name": "session_reset", "arguments": {"session": SESSION, "request_key": key}, "_meta": meta()}})
}
fn code(reply: &Value) -> &str {
    reply["result"]["structuredContent"]["code"]
        .as_str()
        .unwrap_or_default()
}
fn receipt_count(root: &Path) -> usize {
    let dir = std::fs::read_dir(root.join("receipts"))
        .ok()
        .into_iter()
        .flatten()
        .flatten();
    dir.filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count()
}
/// Observe the real key lock, never a successful try-lock on a file
/// the worker hasn't created yet.
fn wait_key(root: &Path, held: bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(entries) = std::fs::read_dir(root.join("receipts"))
            && let Some(entry) = entries
                .filter_map(Result::ok)
                .find(|entry| entry.file_name().to_string_lossy().starts_with("key-"))
        {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(entry.path())
                .unwrap();
            // The same std file lock the supervisor uses: flock on Unix, LockFileEx on Windows.
            let locked = match file.try_lock() {
                Ok(()) => {
                    let _ = file.unlock();
                    false
                }
                Err(std::fs::TryLockError::WouldBlock) => true,
                Err(std::fs::TryLockError::Error(error)) => {
                    panic!("cannot probe the key lock: {error}")
                }
            };
            if locked == held {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "key lock never reached held={held}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_pre_send_failure_and_a_definite_refusal_free_the_key() {
    let root = Root::new("pre-send");
    let refused = Step::Reply(Some(ErrorCode::SessionStopping));
    let steps = vec![
        Step::RejectWrites,
        refused,
        Step::Reply(None),
        Step::Reply(None),
    ];
    let mut fake = Fake::start(&root.0, steps);
    let mut mcp = Mcp::start(&root.0, Some(&fake.socket));
    let failed = mcp.call(1, "before");
    assert_eq!(code(&failed), "CONNECTION_ERROR", "{failed}");
    assert_eq!(receipt_count(&root.0), 0, "a failed write kept a fence");
    let stopped = mcp.call(2, KEY);
    assert_eq!(code(&stopped), "SESSION_STOPPING", "{stopped}");
    assert_eq!(receipt_count(&root.0), 0, "a refusal kept a fence");
    for (id, key) in [(3, "before"), (4, KEY)] {
        let retried = mcp.call(id, key);
        assert!(retried["result"]["isError"] != true, "{retried}");
    }
    let replay = mcp.call(5, KEY);
    assert!(replay["result"]["isError"] != true, "{replay}");
    assert_eq!(
        fake.commands(),
        3,
        "expected one refusal, two successful retries and no replay send"
    );
    mcp.close();
    fake.finish();
}

#[test]
fn a_reply_lost_after_the_send_keeps_the_key_unknown() {
    let root = Root::new("post-send");
    let mut fake = Fake::start(&root.0, vec![Step::LoseReply]);
    let mut mcp = Mcp::start(&root.0, Some(&fake.socket));
    let lost = mcp.call(1, KEY);
    assert_eq!(code(&lost), "OUTCOME_UNKNOWN", "{lost}");
    assert_eq!(receipt_count(&root.0), 1, "a written call kept no receipt");
    let retried = mcp.call(2, KEY);
    assert_eq!(code(&retried), "OUTCOME_UNKNOWN", "{retried}");
    assert_eq!(fake.commands(), 1, "the retry sent the mutation again");
    assert_eq!(receipt_count(&root.0), 1);
    mcp.close();
    fake.finish();
}

fn cancel(mcp: &mut Mcp, eof: bool) {
    if eof {
        mcp.close()
    } else {
        mcp.send(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
        );
    }
}

fn cancellation(tag: &str, eof: bool) {
    // The key is acquired before the document. There is no socket
    // handshake (or two-second identity timeout) while we hold the latter.
    let root = Root::new(tag);
    let document = ba_supervisor::logical::lock(&root.0, SESSION).unwrap();
    let mut mcp = Mcp::start(&root.0, None);
    mcp.send(call_frame(1, KEY));
    wait_key(&root.0, true);
    cancel(&mut mcp, eof);
    wait_key(&root.0, false);
    assert_eq!(receipt_count(&root.0), 0, "unsent request left a fence");
    if !eof {
        mcp.close()
    }
    drop(document);

    // Reuse that exact key. Once the daemon has the frame, cancelling
    // must preserve the fence and a retry must not dispatch again.
    let (tx, rx) = channel();
    let mut fake = Fake::start(&root.0, vec![Step::Delivered(tx)]);
    let mut mcp = Mcp::start(&root.0, Some(&fake.socket));
    mcp.send(call_frame(1, KEY));
    rx.recv_timeout(WAIT).unwrap();
    assert_eq!(receipt_count(&root.0), 1, "missing send fence");
    wait_key(&root.0, true);
    cancel(&mut mcp, eof);
    wait_key(&root.0, false);
    if !eof {
        mcp.close()
    }
    fake.finish();
    let mut retry = Mcp::start(&root.0, Some(&fake.socket));
    let reply = retry.call(2, KEY);
    assert_eq!(code(&reply), "OUTCOME_UNKNOWN", "{reply}");
    assert_eq!(fake.commands(), 1);
    retry.close();
}

#[test]
fn cancellation_respects_the_delivery_boundary() {
    cancellation("cancel", false)
}
#[test]
fn eof_respects_the_delivery_boundary() {
    cancellation("eof", true)
}

#[test]
fn document_lock_wait_codes_reach_the_caller() {
    let root = Root::new("codes");
    let _held = ba_supervisor::logical::lock(&root.0, SESSION).unwrap();
    for (cancelled, expected) in [(false, "SERVER_BUSY"), (true, "JOB_CANCELLED")] {
        let err = ba_supervisor::process::WaitBudget::new(0)
            .run(
                Arc::new(std::sync::atomic::AtomicBool::new(cancelled)),
                || {
                    ba_mcp::logical_call(
                        SessionClientOptions {
                            session_id: SESSION.into(),
                            runtime_dir: Some(root.0.clone()),
                            respect_env: false,
                            ..Default::default()
                        },
                        "session.reset",
                        json!({}),
                        None,
                    )
                },
            )
            .unwrap_err();
        assert_eq!(err.code, expected, "{err}");
    }
}
