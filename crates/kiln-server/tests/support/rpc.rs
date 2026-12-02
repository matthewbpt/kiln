//! A small RPC client over [`Ws`](super::Ws): unary calls, stream subscriptions with automatic
//! acks, and buffered stream items.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use serde_json::{Value, json};

use super::Ws;

pub struct Rpc {
    ws: Ws,
    next_id: u64,
    items: HashMap<u64, VecDeque<Value>>,
    exits: HashMap<u64, Value>,
}

impl Rpc {
    pub fn new(ws: Ws) -> Self {
        Rpc {
            ws,
            next_id: 100,
            items: HashMap::new(),
            exits: HashMap::new(),
        }
    }

    pub fn into_ws(self) -> Ws {
        self.ws
    }

    /// Reads one frame and files it.
    async fn pump(&mut self) {
        let frame = self.ws.recv().await;
        match frame["_tag"].as_str() {
            Some("Chunk") => {
                let id = frame["requestId"].as_u64().unwrap();
                self.items
                    .entry(id)
                    .or_default()
                    .extend(frame["values"].as_array().unwrap().iter().cloned());
                self.ws.send(json!({"_tag": "Ack", "requestId": id})).await;
            }
            Some("Exit") => {
                self.exits
                    .insert(frame["requestId"].as_u64().unwrap(), frame["exit"].clone());
            }
            other => panic!("unexpected frame {other:?}: {frame}"),
        }
    }

    fn request(&mut self, tag: &str, payload: Value) -> (u64, Value) {
        let id = self.next_id;
        self.next_id += 1;
        (
            id,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
    }

    /// Sends a request and returns its id without waiting.
    pub async fn start(&mut self, tag: &str, payload: Value) -> u64 {
        let (id, frame) = self.request(tag, payload);
        self.ws.send(frame).await;
        id
    }

    /// The `Exit` of a request.
    pub async fn exit(&mut self, id: u64) -> Value {
        loop {
            if let Some(exit) = self.exits.remove(&id) {
                return exit;
            }
            self.pump().await;
        }
    }

    /// A unary call: the success value, or the failure's typed error (`Err`).
    pub async fn call(&mut self, tag: &str, payload: Value) -> Result<Value, Value> {
        let id = self.start(tag, payload).await;
        let exit = self.exit(id).await;
        match exit["_tag"].as_str() {
            Some("Success") => Ok(exit["value"].clone()),
            _ => Err(exit),
        }
    }

    /// A unary call that must succeed.
    pub async fn ok(&mut self, tag: &str, payload: Value) -> Value {
        self.call(tag, payload)
            .await
            .unwrap_or_else(|exit| panic!("{tag} failed: {exit}"))
    }

    /// Opens a stream.
    pub async fn subscribe(&mut self, tag: &str, payload: Value) -> u64 {
        self.start(tag, payload).await
    }

    /// The next item of a stream.
    pub async fn next(&mut self, stream: u64) -> Value {
        loop {
            if let Some(item) = self.items.get_mut(&stream).and_then(VecDeque::pop_front) {
                return item;
            }
            if let Some(exit) = self.exits.get(&stream) {
                panic!("stream {stream} ended: {exit}");
            }
            self.pump().await;
        }
    }

    /// Items until one satisfies `matches` (earlier ones are dropped); returns it.
    pub async fn next_matching(&mut self, stream: u64, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            let item = self.next(stream).await;
            if matches(&item) {
                return item;
            }
        }
    }

    /// Everything the stream delivers within `window`.
    pub async fn collect(&mut self, stream: u64, window: Duration) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + window;
        let mut out = Vec::new();
        while let Ok(item) = tokio::time::timeout_at(deadline, self.next(stream)).await {
            out.push(item);
        }
        out
    }

    /// A stream that ends by itself: every item it delivered, then its `Exit`.
    pub async fn finish(&mut self, stream: u64) -> (Vec<Value>, Value) {
        let exit = self.exit(stream).await;
        let items = self
            .items
            .remove(&stream)
            .map(Vec::from)
            .unwrap_or_default();
        (items, exit)
    }

    /// Interrupts a stream (client unsubscribes).
    pub async fn interrupt(&mut self, id: u64) {
        self.ws
            .send(json!({"_tag": "Interrupt", "requestId": id}))
            .await;
    }
}
