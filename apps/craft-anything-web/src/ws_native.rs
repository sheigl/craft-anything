//! A blocking WebSocket transport for the native probe (never part of the wasm page).
//!
//! The probe reads one request at a time, so a socket with a short read timeout is enough: the
//! frame calls `drain`, which waits at most [`READ_WAIT`] for a message the daemon sent.

use crate::client::{Status, Transport};
use std::collections::VecDeque;
use std::time::Duration;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const READ_WAIT: Duration = Duration::from_millis(20);

pub struct NativeSocket {
    socket: WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    incoming: VecDeque<String>,
    status: Status,
}

/// Connect and fail loudly: a probe that can't reach its daemon has nothing to show.
pub fn connect(url: &str) -> Result<Box<dyn Transport>, String> {
    let (mut socket, _response) = tungstenite::connect(url).map_err(|e| format!("{url}: {e}"))?;
    if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
        stream.set_read_timeout(Some(READ_WAIT)).map_err(|e| e.to_string())?;
    }
    Ok(Box::new(NativeSocket { socket, incoming: VecDeque::new(), status: Status::Open }))
}

impl Transport for NativeSocket {
    fn send(&mut self, text: &str) -> Result<(), String> {
        self.socket.send(Message::Text(text.to_string().into())).map_err(|e| e.to_string())
    }

    fn drain(&mut self) -> Vec<String> {
        loop {
            match self.socket.read() {
                Ok(Message::Text(text)) => self.incoming.push_back(text.to_string()),
                Ok(Message::Binary(bytes)) => self.incoming.push_back(String::from_utf8_lossy(&bytes).into_owned()),
                Ok(Message::Close(_)) => {
                    self.status = Status::Closed("the daemon closed the connection".to_string());
                    break;
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                Err(e) => {
                    self.status = Status::Closed(e.to_string());
                    break;
                }
            }
        }
        self.incoming.drain(..).collect()
    }

    fn status(&self) -> Status {
        self.status.clone()
    }
}
