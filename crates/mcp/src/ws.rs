//! A WebSocket transport for the JSON-RPC server that stdio serves on stdin and stdout.
//!
//! [`crate::serve`] reads one message per line and writes one message per line, and a WebSocket
//! message carries exactly one message, so the server needs no idea this exists: a frame becomes a
//! line on the way in, and a line becomes a frame on the way out. Every rule it enforces — the
//! response budget, toolsets, consent, cancellation, Clean room — applies here unchanged.
//!
//! TLS is deliberately not this module's job. It binds loopback, and a reverse proxy (Tailscale
//! Serve, a local nginx) terminates TLS and does the sign-in. That keeps certificates out of the
//! app and gives a phone an `https://` origin, which a browser needs for WebGPU and the clipboard.
//!
//! ## Shape of one connection
//!
//! `tungstenite` 0.30 has no way to split a `WebSocket` into a reader and a writer, and its `read()`
//! returns on a socket read timeout but spins on a non-blocking socket that has nothing to say. So
//! each direction gets its own handle on the same connection ([`TcpStream::try_clone`]):
//!
//! - a **reader thread** owns the handle the handshake came from. It blocks in `read()` — no
//!   polling, no timeout — and hands each frame to [`crate::serve`] as one line.
//! - the **writer** is the handle [`crate::serve`] and its worker threads send on, behind one lock.
//!   They contend only with each other, for the length of one frame, which is what makes a reply
//!   and a progress notification about the same call arrive as two whole frames.
//!
//! The reader's handle writes too, in one case: `tungstenite` answers a client's Ping (and Close)
//! from inside `read()`, with one small frame. Browsers cannot send Ping at all — the web API has
//! no way to — so in practice this is a non-browser client sending a keepalive.

use crate::ServerOptions;
use craft_anything_engine::Engine;
use craft_anything_platform::sync::Mutex;
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use tungstenite::Message;
use tungstenite::WebSocket;
use tungstenite::protocol::WebSocketConfig;

/// Connections served at once. Each holds two threads, so this is the flood guard: a person's own
/// devices are a handful, and anything past that is refused rather than queued.
const MAX_CONNECTIONS: usize = 8;

/// Longest message in either direction. The same budget the line protocol gives a request, so a
/// call behaves the same over a pipe and over a socket; tungstenite's own frame limit is smaller
/// (16 MB), which would silently refuse a large request that stdio accepts.
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// The framing limits of one connection, matching the line protocol's.
fn framing() -> WebSocketConfig {
    let mut c = WebSocketConfig::default();
    c.max_message_size = Some(MAX_MESSAGE_BYTES);
    c.max_frame_size = Some(MAX_MESSAGE_BYTES);
    c
}

/// Serve the MCP protocol over WebSocket connections accepted on `bind`, until the process ends.
///
/// `bind` is a `host:port` such as `127.0.0.1:8770`. Give a loopback host: a server that runs
/// tools on this computer must not wake up on a public interface by accident.
pub fn serve_ws(engine: Arc<Engine>, opts: ServerOptions, bind: &str) -> io::Result<()> {
    let listener = TcpListener::bind(bind)?;
    serve_ws_on(engine, opts, listener)
}

/// Serve on an already-bound listener. Split from [`serve_ws`] so a test can bind port 0 and learn
/// the port it got.
pub fn serve_ws_on(engine: Arc<Engine>, opts: ServerOptions, listener: TcpListener) -> io::Result<()> {
    let addr = listener.local_addr()?;
    // stdout carries the protocol on a connection, so the notice belongs on stderr.
    eprintln!("craft-anything serve: MCP over WebSocket on ws://{addr} — TLS and sign-in are the reverse proxy's job");
    let open = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                log::warn!("a connection failed before it opened: {e}");
                continue;
            }
        };
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            open.fetch_sub(1, Ordering::SeqCst);
            log::warn!("refusing a connection: {MAX_CONNECTIONS} are already open");
            drop(stream);
            continue;
        }
        let (engine, opts, open) = (engine.clone(), opts.clone(), open.clone());
        std::thread::spawn(move || {
            let _counted = Counted(open);
            if let Err(e) = serve_conn(engine, opts, stream) {
                log::debug!("a WebSocket connection ended: {e}");
            }
        });
    }
    Ok(())
}

/// Puts the connection count back when a connection's thread ends, however it ends.
struct Counted(Arc<AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Handshake one connection and serve it until it closes.
fn serve_conn(engine: Arc<Engine>, opts: ServerOptions, stream: TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    // The handshake reads with no timeout: a client that is slow to send its request is not a
    // client we want to break, and the handshake is a few hundred bytes.
    let mut reading = tungstenite::accept_with_config(stream.try_clone()?, Some(framing()))
        .map_err(|e| io::Error::new(ErrorKind::InvalidInput, format!("not a WebSocket handshake: {e}")))?;
    // A server that has handshaken and is used only to write frames out.
    let writing: WebSocket<TcpStream> = WebSocket::from_raw_socket(stream.try_clone()?, tungstenite::protocol::Role::Server, Some(framing()));
    let writing = Arc::new(Mutex::new(writing));

    // In: a frame is a line. The sender dropping is how the reader says "the connection is over".
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader: JoinHandle<()> = std::thread::spawn(move || {
        loop {
            let frame = match reading.read() {
                Ok(Message::Text(t)) => t.as_str().as_bytes().to_vec(),
                // A client may send the JSON as bytes; the line protocol reads it the same.
                Ok(Message::Binary(b)) => b.to_vec(),
                // tungstenite answers these itself while reading, so there is nothing to forward.
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                Ok(Message::Close(_)) | Err(_) => break,
            };
            if tx.send(frame).is_err() {
                break; // the connection is being torn down
            }
        }
    });

    let out = SendFrames { ws: writing, pending: Vec::new() };
    let served = crate::serve(engine, opts, Frames { rx, buf: Vec::new(), pos: 0 }, Box::new(out));

    // `serve` has returned, so nothing will be sent. Closing the socket is what frees the reader
    // from a `read()` that has no frame coming.
    let _ = stream.shutdown(Shutdown::Both);
    let _ = reader.join();
    served
}

/// Incoming frames, one line each.
struct Frames {
    rx: Receiver<Vec<u8>>,
    /// The undelivered part of the current frame, whose end carries the newline.
    buf: Vec<u8>,
    pos: usize,
}

impl Frames {
    /// The next frame's bytes, with the newline the line protocol separates on. `false` at the end
    /// of the connection.
    fn next_frame(&mut self) -> io::Result<bool> {
        match self.rx.recv() {
            Ok(mut bytes) => {
                bytes.push(b'\n');
                self.buf = bytes;
                self.pos = 0;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }
}

impl Read for Frames {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.buf.len() && self.next_frame()? {
            // the frame is in self.buf
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl BufRead for Frames {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.buf.len() && self.next_frame()? {
            return Ok(&self.buf[self.pos..]);
        }
        Ok(&self.buf[self.pos..])
    }

    fn consume(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.buf.len());
    }
}

/// Outgoing lines, one frame each.
struct SendFrames {
    ws: Arc<Mutex<WebSocket<TcpStream>>>,
    /// The line being assembled; `serve` writes a message then flushes it.
    pending: Vec<u8>,
}

impl Write for SendFrames {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        // The newline is the line protocol's separator; a WebSocket frame needs none.
        while self.pending.last() == Some(&b'\n') {
            self.pending.pop();
        }
        let line = std::mem::take(&mut self.pending);
        // Text, not binary: the message is JSON, and a browser WebSocket hands a text frame to
        // `onmessage` as a string, while a binary one arrives as a Blob to read asynchronously.
        let text = String::from_utf8(line).map_err(|_| io::Error::new(ErrorKind::InvalidData, "a reply was not UTF-8"))?;
        let mut ws = self.ws.lock().map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "the connection is gone"))?;
        ws.send(Message::Text(text.into())).map_err(|e| io::Error::new(ErrorKind::BrokenPipe, e.to_string()))?;
        ws.flush().map_err(|e| io::Error::new(ErrorKind::BrokenPipe, e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerOptions;
    use serde_json::{Value, json};
    use std::net::SocketAddr;
    use std::time::Duration;

    /// A daemon on a port the OS chose, so parallel tests can't collide.
    fn daemon() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let engine = Arc::new(Engine::new(craft_anything_engine::testing::session()));
        std::thread::spawn(move || serve_ws_on(engine, ServerOptions::default(), listener).unwrap());
        addr
    }

    /// A client that gives up rather than hanging the test run.
    fn connect(addr: SocketAddr) -> WebSocket<TcpStream> {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        tungstenite::client(format!("ws://{addr}/mcp"), stream).unwrap().0
    }

    fn send(ws: &mut WebSocket<TcpStream>, msg: &Value) {
        ws.send(Message::Text(msg.to_string().into())).unwrap();
    }

    /// The next message, parsed. Control frames are answered by tungstenite and never arrive.
    fn read(ws: &mut WebSocket<TcpStream>) -> Value {
        loop {
            let msg = match ws.read() {
                Ok(m) => m,
                Err(e) => panic!("the connection gave nothing: {e}"),
            };
            match msg {
                Message::Text(t) => return serde_json::from_str(t.as_str()).unwrap(),
                Message::Binary(b) => return serde_json::from_slice(&b).unwrap(),
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
                Message::Close(_) => panic!("the server closed the connection"),
            }
        }
    }

    fn req(id: u64, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    /// The transport's whole contract: a frame in becomes a line in, a line out becomes a frame,
    /// and the server's rules apply unchanged.
    #[test]
    fn a_call_over_a_socket_answers_as_over_a_pipe() {
        let mut ws = connect(daemon());
        send(
            &mut ws,
            &req(1, "initialize", json!({"protocolVersion": crate::PROTOCOL_VERSIONS[0], "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}})),
        );
        let init = read(&mut ws);
        assert_eq!(init["result"]["serverInfo"]["name"], crate::SERVER_NAME, "{init}");
        send(&mut ws, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        send(&mut ws, &req(2, "tools/call", json!({"name": "core_session_view", "arguments": {}, "_meta": {"progressToken": "p1"}})));

        // The notifications that belong to a call arrive before its response, as whole messages:
        // they go out while the call is running, so the socket carries both directions at once.
        let mut saw_progress = false;
        for _ in 0..8 {
            let m = read(&mut ws);
            if m["method"] == "notifications/progress" {
                assert_eq!(m["params"]["progressToken"], "p1");
                saw_progress = true;
                continue;
            }
            assert_eq!(m["id"], json!(2), "a message that isn't the response: {m}");
            assert_eq!(m["result"]["isError"], false, "{m}");
            assert!(m["result"]["structuredContent"]["result"]["clean_room"].is_boolean(), "{m}");
            assert!(saw_progress, "the response came with no progress notification first");
            return;
        }
        panic!("the call never answered");
    }

    /// A browser sends one message; a front end must never have to stitch a reply together.
    #[test]
    fn one_answer_is_one_frame() {
        let mut ws = connect(daemon());
        send(&mut ws, &req(1, "tools/list", json!({})));
        let list = read(&mut ws);
        assert!(!list["result"]["tools"].as_array().unwrap().is_empty(), "{list}");
        // The next read is the *next* message, not the tail of the last one.
        send(&mut ws, &req(2, "ping", json!({})));
        assert_eq!(read(&mut ws)["result"], json!({}));
    }

    /// A front end that sends several requests without waiting gets exactly one answer to each.
    /// The calls run on their own threads, so the answers come back in completion order.
    #[test]
    fn requests_sent_together_all_answer() {
        const N: u64 = 5;
        let mut ws = connect(daemon());
        for id in 1..=N {
            send(&mut ws, &req(id, "tools/call", json!({"name": "core_session_view", "arguments": {}})));
        }
        let answers: Vec<Value> = (0..N).map(|_| read(&mut ws)).collect();
        for id in 1..=N {
            let mine: Vec<&Value> = answers.iter().filter(|m| m["id"] == json!(id)).collect();
            assert_eq!(mine.len(), 1, "request {id} got {} answers: {answers:?}", mine.len());
            assert_eq!(mine[0]["result"]["isError"], false, "{}", mine[0]);
        }
    }

    /// A port on this computer gets probes. Junk must end one connection, not the daemon.
    #[test]
    fn a_socket_that_isnt_a_websocket_is_refused_and_the_daemon_survives() {
        let addr = daemon();
        let mut junk = TcpStream::connect(addr).unwrap();
        junk.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        junk.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        junk.flush().unwrap();
        // The handshake fails, so the connection is closed with nothing readable on it.
        let mut buf = [0u8; 16];
        let probe = junk.read(&mut buf);
        assert!(matches!(probe, Ok(0) | Err(_)), "a non-WebSocket probe got {probe:?}");

        let mut ws = connect(addr);
        send(&mut ws, &req(1, "ping", json!({})));
        assert_eq!(read(&mut ws)["result"], json!({}), "the daemon still serves");
    }
}
