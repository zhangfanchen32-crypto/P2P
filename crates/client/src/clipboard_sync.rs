use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

pub(crate) const CAPABILITY: [u8; 4] = *b"CLP1";
const MAX_TEXT: usize = 1024 * 1024;

trait Clipboard {
    fn sequence(&self) -> u32;
    fn read(&self) -> Result<Option<String>>;
    fn write(&self, text: &str) -> Result<()>;
}

struct SystemClipboard;

impl Clipboard for SystemClipboard {
    fn sequence(&self) -> u32 {
        agent::clipboard::sequence()
    }
    fn read(&self) -> Result<Option<String>> {
        agent::clipboard::changed_text()
    }
    fn write(&self, text: &str) -> Result<()> {
        agent::clipboard::set_text(text)
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum Message {
    // Odd generations are enabled. A new generation invalidates in-flight text.
    Permission(u64),
    Text {
        sender: u64,
        recipient: u64,
        revision: u64,
        text: String,
    },
}

fn allowed(text: &str) -> bool {
    text.len() <= MAX_TEXT && !text.contains('\0')
}

struct SyncState {
    controller: bool,
    local: u64,
    peer: u64,
    last_sequence: u32,
    latest: (u64, bool),
    written: Option<String>,
    pending: Option<String>,
}

impl SyncState {
    fn new(controller: bool) -> Self {
        Self {
            controller,
            local: 0,
            peer: 0,
            last_sequence: 0,
            latest: (0, false),
            written: None,
            pending: None,
        }
    }

    fn active(&self) -> bool {
        self.local % 2 == 1 && self.peer % 2 == 1
    }

    fn reset(&mut self, clipboard: &impl Clipboard) {
        self.written = None;
        self.pending = None;
        if self.active() {
            self.last_sequence = clipboard.sequence();
        }
    }

    fn poll(&mut self, enabled: bool, clipboard: &impl Clipboard) -> Option<Message> {
        if (self.local % 2 == 1) != enabled {
            self.local += 1;
            self.reset(clipboard);
            return Some(Message::Permission(self.local));
        }
        if !self.active() {
            return None;
        }
        let seq = clipboard.sequence();
        if seq != self.last_sequence {
            // A busy clipboard is retried. Check the sequence again in case the
            // clipboard owner changed while the text was being read.
            let text = clipboard.read().ok()?;
            if clipboard.sequence() != seq {
                return None;
            }
            self.last_sequence = seq;
            let echo = self.written.take();
            // A newer local copy, including an image or a file, supersedes a
            // remote write that was waiting for the clipboard to become free.
            if text != echo || text.is_none() {
                self.pending = None;
            }
            if let Some(text) = text {
                if allowed(&text) && echo.as_ref() != Some(&text) {
                    self.latest = (self.latest.0.checked_add(1)?, self.controller);
                    return Some(Message::Text {
                        sender: self.local,
                        recipient: self.peer,
                        revision: self.latest.0,
                        text,
                    });
                }
            }
        }
        self.apply_pending(clipboard);
        None
    }

    fn receive(&mut self, msg: Message, clipboard: &impl Clipboard) {
        match msg {
            Message::Permission(epoch) if epoch > self.peer => {
                self.peer = epoch;
                self.reset(clipboard);
            }
            Message::Text {
                sender,
                recipient,
                revision,
                text,
            } if self.active()
                && sender == self.peer
                && recipient == self.local
                && allowed(&text) =>
            {
                // Concurrent copies converge on the same value on both machines.
                let stamp = (revision, !self.controller);
                if revision < u64::MAX - 1 && stamp > self.latest {
                    self.latest = stamp;
                    self.pending = Some(text);
                    self.apply_pending(clipboard);
                }
            }
            _ => {}
        }
    }

    fn apply_pending(&mut self, clipboard: &impl Clipboard) {
        if let Some(text) = self.pending.as_deref() {
            if clipboard.write(text).is_ok() {
                self.written = self.pending.take();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[derive(Default)]
    struct Memory {
        text: RefCell<Option<String>>,
        sequence: Cell<u32>,
        reads: Cell<u32>,
        writes: Cell<u32>,
        busy: Cell<bool>,
    }

    impl Memory {
        fn copy(&self, text: Option<&str>) {
            self.text.replace(text.map(str::to_owned));
            self.sequence.set(self.sequence.get() + 1);
        }
    }
    impl Clipboard for Rc<Memory> {
        fn sequence(&self) -> u32 {
            self.sequence.get()
        }
        fn read(&self) -> Result<Option<String>> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.text.borrow().clone())
        }
        fn write(&self, text: &str) -> Result<()> {
            anyhow::ensure!(!self.busy.get(), "busy");
            self.copy(Some(text));
            self.writes.set(self.writes.get() + 1);
            Ok(())
        }
    }

    #[tokio::test]
    async fn two_way_exchange_starts_from_new_copies_and_stops_on_disable() {
        let a = Rc::new(Memory::default());
        let b = Rc::new(Memory::default());
        a.copy(Some("before connection"));
        b.copy(Some("existing text"));
        let on_a = Cell::new(true);
        let on_b = Cell::new(false);
        let (left, right) = tokio::io::duplex(512);
        let (ar, aw) = tokio::io::split(left);
        let (br, bw) = tokio::io::split(right);
        let settle = || tokio::time::sleep(Duration::from_millis(350));
        let scenario = async {
            settle().await;
            assert_eq!((a.reads.get(), b.reads.get()), (0, 0));
            on_b.set(true);
            settle().await;
            assert_eq!((a.reads.get(), b.reads.get()), (0, 0));
            let large = "中文🖥️\r\nhttps://example.test/\n".repeat(4000);
            a.copy(Some(&large));
            settle().await;
            assert_eq!(b.text.borrow().as_deref(), Some(large.as_str()));
            b.copy(Some("返回\n第二行"));
            settle().await;
            assert_eq!(a.text.borrow().as_deref(), Some("返回\n第二行"));
            assert_eq!((a.writes.get(), b.writes.get()), (1, 1));
            b.copy(None);
            settle().await;
            assert_eq!(a.writes.get(), 1);
            on_a.set(false);
            settle().await;
            a.copy(Some("local only"));
            b.copy(Some("remote only"));
            settle().await;
            on_a.set(true);
            settle().await;
            assert_eq!((a.writes.get(), b.writes.get()), (1, 1));
            b.busy.set(true);
            a.copy(Some("retry"));
            settle().await;
            assert_eq!(b.writes.get(), 1);
            b.busy.set(false);
            settle().await;
            assert_eq!(b.text.borrow().as_deref(), Some("retry"));
        };
        tokio::select! {
            _ = scenario => (),
            r = exchange(aw,ar,true,||on_a.get(),a.clone()) => panic!("controller ended: {r:?}"),
            r = exchange(bw,br,false,||on_b.get(),b.clone()) => panic!("host ended: {r:?}"),
        }
    }

    #[test]
    fn simultaneous_edits_converge_and_revoked_messages_are_ignored() {
        let (a, b) = (Rc::new(Memory::default()), Rc::new(Memory::default()));
        let (mut left, mut right) = (SyncState::new(true), SyncState::new(false));
        let l = left.poll(true, &a).unwrap();
        let r = right.poll(true, &b).unwrap();
        left.receive(r, &a);
        right.receive(l, &b);
        a.copy(Some("A"));
        b.copy(Some("B"));
        let l = left.poll(true, &a).unwrap();
        let r = right.poll(true, &b).unwrap();
        left.receive(r, &a);
        right.receive(l, &b);
        assert_eq!(*a.text.borrow(), *b.text.borrow());
        assert!(right.poll(true, &b).is_none());
        a.copy(Some("delayed"));
        let old = left.poll(true, &a).unwrap();
        right.poll(false, &b);
        right.poll(true, &b);
        right.receive(old, &b);
        assert_eq!(b.text.borrow().as_deref(), Some("A"));
        a.copy(Some(&"x".repeat(MAX_TEXT + 1)));
        assert!(left.poll(true, &a).is_none());
    }
}

pub(crate) async fn run(
    tx: impl AsyncWrite + Unpin,
    rx: impl AsyncRead + Unpin,
    controller: bool,
    enabled: impl Fn() -> bool,
) -> Result<()> {
    exchange(tx, rx, controller, enabled, SystemClipboard).await
}

async fn exchange(
    mut tx: impl AsyncWrite + Unpin,
    mut rx: impl AsyncRead + Unpin,
    controller: bool,
    enabled: impl Fn() -> bool,
    clipboard: impl Clipboard,
) -> Result<()> {
    let (inbox, mut messages) = mpsc::channel(2);
    let reader = async {
        loop {
            let msg = transport::recv_ctrl::<Message>(&mut rx).await?;
            if inbox.send(msg).await.is_err() {
                return Ok(());
            }
        }
    };
    let worker = async {
        let mut state = SyncState::new(controller);
        // Send a frame even when disabled so QUIC exposes the new stream.
        let first = state
            .poll(enabled(), &clipboard)
            .unwrap_or(Message::Permission(0));
        transport::send_ctrl(&mut tx, &first).await?;
        let mut timer = tokio::time::interval(Duration::from_millis(75));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let incoming = tokio::select! {
                _ = timer.tick() => None,
                msg = messages.recv() => Some(msg.ok_or_else(|| anyhow::anyhow!("剪贴板通道已关闭"))?),
            };
            if let Some(outbound) = state.poll(enabled(), &clipboard) {
                transport::send_ctrl(&mut tx, &outbound).await?;
            }
            if let Some(msg) = incoming {
                if matches!(msg, Message::Permission(_)) || enabled() {
                    state.receive(msg, &clipboard);
                }
            }
        }
    };
    tokio::select! { result = reader => result, result = worker => result }
}
