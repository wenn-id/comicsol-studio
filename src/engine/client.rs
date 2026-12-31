//! Subprocess client for the native `comic-sol` Rust+Blood engine.
//!
//! Provides two bounded entry points to the pinned native binary:
//! 1. `NativeClient` — one persistent `comic-sol studio --root <data_root>` NDJSON
//!    gateway process per Studio data root, spawned lazily on first call.
//! 2. `run_cli` — bounded one-shot `comic-sol --json ...` invocations for CLI ops.
//!
//! Lifecycle & protocol guarantees:
//! - Direct executable spawning via `std::process::Command` (never a shell).
//! - Stderr drained continuously on a dedicated thread so pipes never deadlock.
//! - Bounded line reads (`MAX_FRAME_BYTES + 2` max bytes per frame).
//! - Oversized, truncated, malformed, or ID-mismatched frames immediately kill and
//!   discard the child and its reader channel without silently replaying mutations.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Map, Value};

use crate::engine::protocol::NativeGatewayError;

pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_CLI_TIMEOUT: Duration = Duration::from_secs(120);

fn probed_binaries() -> &'static Mutex<HashSet<PathBuf>> {
    static SET: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn root_clients() -> &'static Mutex<HashMap<PathBuf, Arc<NativeClient>>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Arc<NativeClient>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Locate the native `comic-sol` binary, failing closed when it is absent.
pub fn resolve_binary() -> Result<PathBuf, NativeGatewayError> {
    if let Ok(configured) = env::var("COMIC_SOL_BIN") {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if is_executable_file(&candidate) {
                return candidate.canonicalize().map_err(|e| {
                    NativeGatewayError::unavailable(format!("cannot resolve COMIC_SOL_BIN: {e}"))
                });
            }
            return Err(NativeGatewayError::unavailable(
                "COMIC_SOL_BIN does not point to an executable native comic-sol binary",
            ));
        }
    }

    if let Some(paths) = env::var_os("PATH") {
        let names: &[&str] = if cfg!(windows) {
            &["comic-sol.exe", "comic-sol"]
        } else {
            &["comic-sol"]
        };
        for dir in env::split_paths(&paths) {
            for name in names {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return candidate.canonicalize().map_err(|e| {
                        NativeGatewayError::unavailable(format!("cannot resolve comic-sol: {e}"))
                    });
                }
            }
        }
    }

    Err(NativeGatewayError::unavailable(
        "native comic-sol binary is unavailable; set COMIC_SOL_BIN or install comic-sol on PATH",
    ))
}

/// Fail closed unless `<binary> --version` reports a `comic-sol ` build.
pub fn probe_binary(binary: &Path) -> Result<(), NativeGatewayError> {
    let resolved = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    {
        let guard = probed_binaries().lock().expect("probed lock");
        if guard.contains(&resolved) {
            return Ok(());
        }
    }
    let output = run_command_with_timeout(
        Command::new(&resolved).arg("--version"),
        Duration::from_secs(15),
    )
    .map_err(|_| {
        NativeGatewayError::unavailable("native comic-sol binary failed its version probe")
    })?;
    if !output.status.success() || !output.stdout.starts_with(b"comic-sol ") {
        return Err(NativeGatewayError::unavailable(
            "native comic-sol binary failed its version probe",
        ));
    }
    let mut guard = probed_binaries().lock().expect("probed lock");
    guard.insert(resolved);
    Ok(())
}

struct CommandOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<CommandOutput, NativeGatewayError> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            NativeGatewayError::unavailable(format!(
                "native comic-sol command could not be started: {e}"
            ))
        })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let mut poll_ms = 1u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(NativeGatewayError::from_envelope(serde_json::json!({
                        "error": {
                            "code": "CS-LOCK-001",
                            "category": "timeout",
                            "message": "native comic-sol command timed out",
                        }
                    })));
                }
                thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(10);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(NativeGatewayError::unavailable(format!(
                    "failed waiting on native comic-sol: {e}"
                )));
            }
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(CommandOutput {
        status,
        stdout,
        stderr,
    })
}

/// Execute one `comic-sol --json ...` command and return its parsed JSON envelope.
pub fn run_cli(args: &[&str], allow_error_envelope: bool) -> Result<Value, NativeGatewayError> {
    run_cli_with_timeout(args, DEFAULT_CLI_TIMEOUT, allow_error_envelope)
}

pub fn run_cli_with_timeout(
    args: &[&str],
    timeout: Duration,
    allow_error_envelope: bool,
) -> Result<Value, NativeGatewayError> {
    let binary = resolve_binary()?;
    probe_binary(&binary)?;
    let mut cmd = Command::new(&binary);
    cmd.arg("--json").args(args);
    let completed = run_command_with_timeout(&mut cmd, timeout)?;
    let envelope: Value = serde_json::from_slice(&completed.stdout).map_err(|_| {
        let stderr = String::from_utf8_lossy(&completed.stderr);
        let snippet: String = stderr.trim().chars().take(400).collect();
        NativeGatewayError::unavailable(format!(
            "native comic-sol returned no JSON envelope: {snippet}"
        ))
    })?;
    if !envelope.is_object() {
        return Err(NativeGatewayError::unavailable(
            "native comic-sol returned a malformed envelope",
        ));
    }
    if envelope.get("ok").and_then(Value::as_bool) == Some(true) || allow_error_envelope {
        return Ok(envelope);
    }
    Err(NativeGatewayError::from_envelope(envelope))
}

type WriteReq = (Vec<u8>, mpsc::SyncSender<std::io::Result<()>>);

struct RunningProcess {
    child: Child,
    write_tx: Option<mpsc::SyncSender<WriteReq>>,
    writer: Option<JoinHandle<()>>,
    lines: Receiver<Option<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
    stderr_drainer: Option<JoinHandle<()>>,
}

type SpawnFn = Arc<dyn Fn(&Path, &Path) -> Result<Child, std::io::Error> + Send + Sync>;

struct Inner {
    next_id: u64,
    process: Option<RunningProcess>,
}

/// One pinned `comic-sol studio --root <data_root>` process with serialized NDJSON I/O.
pub struct NativeClient {
    binary: PathBuf,
    data_root: PathBuf,
    spawn_fn: SpawnFn,
    inner: Mutex<Inner>,
}

impl NativeClient {
    pub fn new(binary: PathBuf, data_root: PathBuf) -> Self {
        let resolved_bin = binary.canonicalize().unwrap_or(binary);
        let resolved_root = data_root.canonicalize().unwrap_or(data_root);
        let spawn_fn: SpawnFn = Arc::new(|bin, root| {
            fs::create_dir_all(root)?;
            Command::new(bin)
                .args(["studio", "--root"])
                .arg(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        });
        Self {
            binary: resolved_bin,
            data_root: resolved_root,
            spawn_fn,
            inner: Mutex::new(Inner {
                next_id: 0,
                process: None,
            }),
        }
    }

    /// Construct a client with a custom process spawner (used in framing/fault-injection tests).
    pub fn with_custom_spawner<F>(binary: PathBuf, data_root: PathBuf, spawner: F) -> Self
    where
        F: Fn(&Path, &Path) -> Result<Child, std::io::Error> + Send + Sync + 'static,
    {
        let resolved_root = data_root.canonicalize().unwrap_or(data_root);
        Self {
            binary,
            data_root: resolved_root,
            spawn_fn: Arc::new(spawner),
            inner: Mutex::new(Inner {
                next_id: 0,
                process: None,
            }),
        }
    }

    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub fn has_live_process(&self) -> bool {
        let guard = self.inner.lock().expect("client lock");
        guard.process.is_some()
    }

    /// Mint one opaque flat filename inside the pinned staging root.
    pub fn staging_name(&self, suffix: &str) -> String {
        let mut bytes = [0u8; 16];
        OsRng.fill_bytes(&mut bytes);
        format!("studio-{}{suffix}", hex::encode(bytes))
    }

    pub fn call(
        &self,
        op: &str,
        params: Value,
        retry_on_eof: bool,
    ) -> Result<Value, NativeGatewayError> {
        self.call_with_timeout(op, params, DEFAULT_REQUEST_TIMEOUT, retry_on_eof)
    }

    pub fn call_with_timeout(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
        retry_on_eof: bool,
    ) -> Result<Value, NativeGatewayError> {
        let mut guard = self.inner.lock().expect("client lock");
        guard.next_id += 1;
        let request_id = guard.next_id;

        let params_obj = match params {
            Value::Object(map) => Value::Object(map),
            Value::Null => Value::Object(Map::new()),
            other => other,
        };
        let frame = serde_json::to_vec(&serde_json::json!({
            "id": request_id,
            "op": op,
            "params": params_obj,
        }))
        .map_err(|e| NativeGatewayError::unavailable(format!("failed to encode request: {e}")))?;

        if frame.len() > MAX_FRAME_BYTES {
            return Err(NativeGatewayError::resource_limit(
                "the Studio JSON frame limit",
            ));
        }

        if guard.process.is_none() {
            guard.process = Some(self.spawn_process()?);
        }

        let max_attempts = if retry_on_eof { 2 } else { 1 };
        for attempt in 0..max_attempts {
            match self.round_trip(&mut guard, &frame, request_id, timeout) {
                Ok(data) => return Ok(data),
                Err(RoundTripErr::Eof(err)) => {
                    discard_process(&mut guard.process);
                    if attempt + 1 < max_attempts {
                        guard.process = Some(self.spawn_process()?);
                        continue;
                    }
                    return Err(err);
                }
                Err(RoundTripErr::Fatal(err)) => return Err(err),
            }
        }
        unreachable!()
    }

    pub fn close(&self) {
        let mut guard = self.inner.lock().expect("client lock");
        discard_process(&mut guard.process);
    }

    fn spawn_process(&self) -> Result<RunningProcess, NativeGatewayError> {
        let mut child = (self.spawn_fn)(&self.binary, &self.data_root).map_err(|e| {
            NativeGatewayError::unavailable(format!("failed to spawn native gateway: {e}"))
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            NativeGatewayError::unavailable("native gateway missing stdin pipe")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            NativeGatewayError::unavailable("native gateway missing stdout pipe")
        })?;
        let stderr = child.stderr.take();

        let (write_tx, write_rx) = mpsc::sync_channel::<WriteReq>(1);
        let writer = thread::spawn(move || {
            let mut stdin = stdin;
            while let Ok((payload, ack)) = write_rx.recv() {
                let res = stdin.write_all(&payload).and_then(|()| stdin.flush());
                let ok = res.is_ok();
                let _ = ack.send(res);
                if !ok {
                    break;
                }
            }
        });

        let (tx, rx) = mpsc::channel::<Option<Vec<u8>>>();
        let reader = thread::spawn(move || {
            let mut buf_reader = BufReader::new(stdout);
            let limit = MAX_FRAME_BYTES + 2;
            loop {
                let mut line = Vec::new();
                match read_bounded_line(&mut buf_reader, &mut line, limit) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Some(line)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(None);
        });

        let stderr_drainer = stderr.map(|pipe| {
            thread::spawn(move || {
                let mut sink = std::io::sink();
                let mut reader = BufReader::new(pipe);
                let _ = std::io::copy(&mut reader, &mut sink);
            })
        });

        Ok(RunningProcess {
            child,
            write_tx: Some(write_tx),
            writer: Some(writer),
            lines: rx,
            reader: Some(reader),
            stderr_drainer,
        })
    }

    fn round_trip(
        &self,
        guard: &mut Inner,
        frame: &[u8],
        request_id: u64,
        timeout: Duration,
    ) -> Result<Value, RoundTripErr> {
        let deadline = Instant::now() + timeout;
        let mut payload = Vec::with_capacity(frame.len() + 1);
        payload.extend_from_slice(frame);
        payload.push(b'\n');

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        {
            let proc = guard.process.as_mut().ok_or_else(|| {
                RoundTripErr::Eof(NativeGatewayError::unavailable(
                    "native gateway process is unavailable",
                ))
            })?;
            let Some(tx) = proc.write_tx.as_ref() else {
                return Err(RoundTripErr::Eof(NativeGatewayError::unavailable(
                    "native gateway process is unavailable",
                )));
            };
            if tx.send((payload, ack_tx)).is_err() {
                return Err(RoundTripErr::Eof(NativeGatewayError::unavailable(
                    "native gateway process is unavailable",
                )));
            }
        }

        let write_remaining = deadline.saturating_duration_since(Instant::now());
        match ack_rx.recv_timeout(write_remaining) {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                return Err(RoundTripErr::Eof(NativeGatewayError::unavailable(
                    "native gateway process is unavailable",
                )));
            }
            Err(RecvTimeoutError::Timeout) => {
                kill_and_discard_process(&mut guard.process);
                return Err(RoundTripErr::Fatal(NativeGatewayError::from_envelope(
                    serde_json::json!({
                        "error": {
                            "code": "CS-LOCK-001",
                            "category": "timeout",
                            "message": "native gateway request timed out",
                        }
                    }),
                )));
            }
        }

        let read_remaining = deadline.saturating_duration_since(Instant::now());
        let line = {
            let proc = guard.process.as_mut().ok_or_else(|| {
                RoundTripErr::Eof(NativeGatewayError::unavailable(
                    "native gateway process is unavailable",
                ))
            })?;
            match proc.lines.recv_timeout(read_remaining) {
                Ok(Some(line)) => line,
                Ok(None) => {
                    return Err(RoundTripErr::Eof(NativeGatewayError::unavailable(
                        "native gateway process closed its output",
                    )));
                }
                Err(RecvTimeoutError::Timeout) => {
                    kill_and_discard_process(&mut guard.process);
                    return Err(RoundTripErr::Fatal(NativeGatewayError::from_envelope(
                        serde_json::json!({
                            "error": {
                                "code": "CS-LOCK-001",
                                "category": "timeout",
                                "message": "native gateway request timed out",
                            }
                        }),
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RoundTripErr::Eof(NativeGatewayError::unavailable(
                        "native gateway process closed its output",
                    )));
                }
            }
        };

        if line.len() > MAX_FRAME_BYTES + 1
            || (line.len() == MAX_FRAME_BYTES + 1 && !line.ends_with(b"\n"))
        {
            kill_and_discard_process(&mut guard.process);
            return Err(RoundTripErr::Fatal(NativeGatewayError::resource_limit(
                "the Studio JSON frame limit",
            )));
        }
        if !line.ends_with(b"\n") {
            kill_and_discard_process(&mut guard.process);
            return Err(RoundTripErr::Fatal(NativeGatewayError::unavailable(
                "native gateway returned a truncated frame",
            )));
        }

        let envelope: Value = match serde_json::from_slice(&line) {
            Ok(val) => val,
            Err(_) => {
                kill_and_discard_process(&mut guard.process);
                return Err(RoundTripErr::Fatal(NativeGatewayError::unavailable(
                    "native gateway returned a malformed frame",
                )));
            }
        };

        let Some(obj) = envelope.as_object() else {
            kill_and_discard_process(&mut guard.process);
            return Err(RoundTripErr::Fatal(NativeGatewayError::unavailable(
                "native gateway returned a malformed envelope",
            )));
        };
        if !obj.contains_key("ok") {
            kill_and_discard_process(&mut guard.process);
            return Err(RoundTripErr::Fatal(NativeGatewayError::unavailable(
                "native gateway returned a malformed envelope",
            )));
        }
        if obj.get("id").and_then(Value::as_u64) != Some(request_id) {
            kill_and_discard_process(&mut guard.process);
            return Err(RoundTripErr::Fatal(NativeGatewayError::unavailable(
                "native gateway response id mismatch",
            )));
        }
        if obj.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(obj.get("data").cloned().unwrap_or(Value::Null));
        }

        Err(RoundTripErr::Fatal(NativeGatewayError::from_envelope(
            envelope,
        )))
    }
}

impl Drop for NativeClient {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            discard_process(&mut guard.process);
        }
    }
}

enum RoundTripErr {
    Eof(NativeGatewayError),
    Fatal(NativeGatewayError),
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let remaining = max_bytes.saturating_sub(total);
        if remaining == 0 {
            return Ok(total);
        }
        let slice = &available[..available.len().min(remaining)];
        if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            buf.extend_from_slice(&slice[..take]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let take = slice.len();
        buf.extend_from_slice(slice);
        reader.consume(take);
        total += take;
        if total >= max_bytes {
            return Ok(total);
        }
    }
}

fn discard_process(slot: &mut Option<RunningProcess>) {
    let Some(mut running) = slot.take() else {
        return;
    };
    // Close write channel first so the writer exits and drops stdin (clean EOF).
    drop(running.write_tx.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match running.child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = running.child.kill();
                    let _ = running.child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = running.child.kill();
                let _ = running.child.wait();
                break;
            }
        }
    }
    drop(running.lines);
    if let Some(handle) = running.writer.take() {
        let _ = handle.join();
    }
    if let Some(handle) = running.reader.take() {
        let _ = handle.join();
    }
    if let Some(handle) = running.stderr_drainer.take() {
        let _ = handle.join();
    }
}

fn kill_and_discard_process(slot: &mut Option<RunningProcess>) {
    let Some(mut running) = slot.take() else {
        return;
    };
    // Kill and reap child first so any blocked stdin write or stdout read immediately breaks.
    let _ = running.child.kill();
    let _ = running.child.wait();
    drop(running.write_tx.take());
    drop(running.lines);
    if let Some(handle) = running.writer.take() {
        let _ = handle.join();
    }
    if let Some(handle) = running.reader.take() {
        let _ = handle.join();
    }
    if let Some(handle) = running.stderr_drainer.take() {
        let _ = handle.join();
    }
}

/// Return the persistent `NativeClient` pinned to `data_root` (spawned lazily on first call).
pub fn client_for(data_root: &Path) -> Result<Arc<NativeClient>, NativeGatewayError> {
    let resolved = data_root
        .canonicalize()
        .unwrap_or_else(|_| data_root.to_path_buf());
    let mut guard = root_clients().lock().expect("root_clients lock");
    if let Some(existing) = guard.get(&resolved) {
        return Ok(Arc::clone(existing));
    }
    let binary = resolve_binary()?;
    probe_binary(&binary)?;
    let client = Arc::new(NativeClient::new(binary, resolved.clone()));
    guard.insert(resolved, Arc::clone(&client));
    Ok(client)
}

/// Close and evict the persistent `NativeClient` bound to `data_root`.
pub fn close_data_root(data_root: &Path) {
    let resolved = data_root
        .canonicalize()
        .unwrap_or_else(|_| data_root.to_path_buf());
    let removed = {
        let mut guard = root_clients().lock().expect("root_clients lock");
        guard.remove(&resolved)
    };
    if let Some(client) = removed {
        client.close();
    }
}

/// Close all active native gateway clients (used on server shutdown).
pub fn close_all_clients() {
    let clients: Vec<Arc<NativeClient>> = {
        let mut guard = root_clients().lock().expect("root_clients lock");
        guard.drain().map(|(_, v)| v).collect()
    };
    for client in clients {
        client.close();
    }
}
