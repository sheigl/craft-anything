//! The browser's WebSocket transport: one message is one JSON-RPC message.
//!
//! The daemon speaks MCP, which is line-delimited over a pipe and one message per WebSocket
//! frame, so a text frame in is a message in and a message out is a text frame. Callbacks only
//! queue what arrived; the frame reads the queue, so nothing in the UI waits on the network.

use crate::client::{Status, Transport};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use wasm_bindgen::JsCast as _;
use wasm_bindgen::closure::Closure;
use web_sys::{CloseEvent, Event, MessageEvent, WebSocket};

struct Shared {
    status: Status,
    incoming: VecDeque<String>,
}

pub struct BrowserSocket {
    socket: WebSocket,
    shared: Rc<RefCell<Shared>>,
    // The callbacks must outlive the socket; dropping them would silence it.
    _open: Closure<dyn FnMut(Event)>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _error: Closure<dyn FnMut(Event)>,
    _close: Closure<dyn FnMut(CloseEvent)>,
}

/// Connect; the socket opens in the background and `status` says when.
pub fn connect(url: &str) -> Box<dyn Transport> {
    let shared = Rc::new(RefCell::new(Shared { status: Status::Connecting, incoming: VecDeque::new() }));
    let socket = match WebSocket::new(url) {
        Ok(socket) => socket,
        Err(_) => {
            if let Ok(mut s) = shared.try_borrow_mut() {
                s.status = Status::Closed(format!("{url} is not a WebSocket address."));
            }
            return Box::new(Dead { shared });
        }
    };
    let open = {
        let shared = shared.clone();
        Closure::<dyn FnMut(Event)>::new(move |_| {
            if let Ok(mut s) = shared.try_borrow_mut() {
                s.status = Status::Open;
            }
        })
    };
    let message = {
        let shared = shared.clone();
        Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            let Some(text) = event.data().as_string() else { return };
            if let Ok(mut s) = shared.try_borrow_mut() {
                s.incoming.push_back(text);
            }
        })
    };
    let error = {
        let shared = shared.clone();
        Closure::<dyn FnMut(Event)>::new(move |_| {
            if let Ok(mut s) = shared.try_borrow_mut()
                && s.status != Status::Open
            {
                s.status = Status::Closed("The browser couldn't reach the daemon.".to_string());
            }
        })
    };
    let close = {
        let shared = shared.clone();
        Closure::<dyn FnMut(CloseEvent)>::new(move |event: CloseEvent| {
            if let Ok(mut s) = shared.try_borrow_mut()
                && !matches!(s.status, Status::Closed(_))
            {
                let why = if event.reason().is_empty() { format!("closed ({})", event.code()) } else { event.reason() };
                s.status = Status::Closed(why);
            }
        })
    };
    socket.set_onopen(Some(open.as_ref().unchecked_ref()));
    socket.set_onmessage(Some(message.as_ref().unchecked_ref()));
    socket.set_onerror(Some(error.as_ref().unchecked_ref()));
    socket.set_onclose(Some(close.as_ref().unchecked_ref()));
    Box::new(BrowserSocket { socket, shared, _open: open, _message: message, _error: error, _close: close })
}

impl Transport for BrowserSocket {
    fn send(&mut self, text: &str) -> Result<(), String> {
        if self.socket.ready_state() != WebSocket::OPEN {
            return Err("not connected".to_string());
        }
        self.socket.send_with_str(text).map_err(|_| "the browser couldn't send".to_string())
    }

    fn drain(&mut self) -> Vec<String> {
        let Ok(mut s) = self.shared.try_borrow_mut() else { return Vec::new() };
        s.incoming.drain(..).collect()
    }

    fn status(&self) -> Status {
        self.shared.try_borrow().map(|s| s.status.clone()).unwrap_or(Status::Closed("the connection is unavailable".into()))
    }
}

/// A socket the browser refused to create: it only ever says why.
struct Dead {
    shared: Rc<RefCell<Shared>>,
}

impl Transport for Dead {
    fn send(&mut self, _text: &str) -> Result<(), String> {
        Err("not connected".to_string())
    }

    fn drain(&mut self) -> Vec<String> {
        Vec::new()
    }

    fn status(&self) -> Status {
        self.shared.try_borrow().map(|s| s.status.clone()).unwrap_or(Status::Closed("the connection is unavailable".into()))
    }
}
