//! Consumption, acknowledgments and transcript estimates are deliberately separate.
use crate::provider::{Chunk, Provider, Reply};
use bytes::Bytes;
use pcs_plugin_sdk::Result;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};

struct Packet {
    id: Option<Chunk>,
    bytes: Bytes,
    cursor: usize,
}

#[derive(Default)]
struct Response {
    done: bool,
    pending: usize,
    consumed: u64,
    caption: String,
}

#[derive(Default, Serialize, Debug)]
pub(crate) struct Ledger {
    pub(crate) generated: u64,
    pub(crate) consumed: u64,
    pub(crate) discarded: u64,
    pub(crate) acknowledged_chunks: u64,
    pub(crate) completed: u64,
    pub(crate) stopped: u64,
}

pub(crate) struct Playback {
    rate: usize,
    queue: VecDeque<Packet>,
    replies: HashMap<Reply, Response>,
    terminal: VecDeque<Reply>,
    recent: VecDeque<Chunk>,
    interrupted: Option<Reply>,
    gpt_caption: String,
    caption: String,
    pub(crate) ledger: Ledger,
}

impl Playback {
    pub(crate) fn new(provider: Provider) -> Self {
        Self {
            rate: provider.rate(),
            queue: VecDeque::with_capacity(32),
            replies: HashMap::new(),
            terminal: VecDeque::with_capacity(64),
            recent: VecDeque::with_capacity(256),
            interrupted: None,
            gpt_caption: String::new(),
            caption: String::new(),
            ledger: Ledger::default(),
        }
    }

    pub(crate) fn drained(&self) -> bool {
        self.queue.is_empty()
    }

    pub(crate) fn discard_pending(&mut self) {
        if !self.drained() {
            self.queue.clear();
            self.gpt_caption.clear();
            self.ledger.discarded = self.ledger.generated - self.ledger.consumed;
        }
    }

    fn response(&mut self, id: &Reply) -> Result<&mut Response> {
        if self.replies.len() >= 32 && !self.replies.contains_key(id) {
            return Err("too many unfinished replies".into());
        }
        Ok(self.replies.entry(id.clone()).or_default())
    }

    fn seal(&mut self, id: Reply) {
        if self.terminal.len() == 64 {
            self.terminal.pop_front();
        }
        self.terminal.push_back(id);
    }

    pub(crate) fn enqueue(&mut self, bytes: Bytes, id: Option<Chunk>) -> Result<()> {
        let samples = (bytes.len() / 2) as u64;
        let l = &self.ledger;
        if samples == 0
            || bytes.len() % 2 != 0
            || self.queue.len() >= 256
            || l.generated - l.consumed - l.discarded + samples > (12 * self.rate) as u64
        {
            return Err("invalid or excessive buffered audio".into());
        }
        if let Some(part) = &id {
            if self.terminal.contains(&part.reply) || self.recent.contains(part) {
                return Ok(());
            }
            let state = self.response(&part.reply)?;
            if state.done {
                return Err("audio after done".into());
            }
            state.pending += 1;
            if self.recent.len() == 256 {
                self.recent.pop_front();
            }
            self.recent.push_back(part.clone());
        }
        self.ledger.generated += samples;
        self.queue.push_back(Packet {
            id,
            bytes,
            cursor: 0,
        });
        Ok(())
    }

    pub(crate) fn transcript(
        &mut self,
        provider: Provider,
        id: Option<Reply>,
        text: String,
    ) -> Result<()> {
        match id {
            Some(key) if !self.terminal.contains(&key) => self.response(&key)?.caption = text,
            None if provider == Provider::Gpt => bounded_append(&mut self.gpt_caption, &text),
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn interrupted(&mut self, id: Option<Reply>, text: String) {
        // Only the truncation belonging to the last partially consumed stop
        // can qualify. Never use a queued reply's complete transcript.
        if self.interrupted.is_some() && self.interrupted == id {
            self.interrupted = None;
            bounded_append(&mut self.caption, &text);
        }
    }

    pub(crate) fn caption(&mut self) -> String {
        if self.drained() {
            bounded_append(&mut self.caption, &self.gpt_caption);
            self.gpt_caption.clear();
        }
        std::mem::take(&mut self.caption)
    }

    fn finish(&mut self, id: Reply) -> Option<Value> {
        let state = self.replies.get(&id)?;
        if !state.done || state.pending != 0 {
            return None;
        }
        if state.consumed > 0 {
            bounded_append(&mut self.caption, &state.caption);
        }
        self.replies.remove(&id);
        self.ledger.completed += 1;
        let ack = json!({"action":"playback.completed","run_id":id.run_id,"turn_id":id.turn_id});
        self.seal(id);
        Some(ack)
    }

    pub(crate) fn done(&mut self, id: Reply) -> Result<Option<Value>> {
        if self.terminal.contains(&id) {
            return Ok(None);
        }
        self.response(&id)?.done = true;
        Ok(self.finish(id))
    }

    pub(crate) fn stop(&mut self, id: Reply) -> Option<Value> {
        if self.terminal.contains(&id) {
            return None;
        }
        let mut partial = 0;
        self.queue.retain(|packet| {
            if packet.id.as_ref().is_some_and(|part| part.reply == id) {
                partial += packet.cursor / 2;
                self.ledger.discarded += ((packet.bytes.len() - packet.cursor) / 2) as u64;
                false
            } else {
                true
            }
        });
        self.interrupted = self
            .replies
            .remove(&id)
            .filter(|r| r.consumed > 0)
            .map(|_| id.clone());
        self.ledger.stopped += 1;
        let ack = json!({"action":"playback.stopped","run_id":id.run_id,"turn_id":id.turn_id,
            "played_audio_ms":partial * 1000 / self.rate});
        self.seal(id);
        Some(ack)
    }

    /// Peek without committing. A quantum never spans two stoppable replies,
    /// so a stop cannot let a late receipt advance a different reply.
    pub(crate) fn preview(&self, mut outstanding: usize) -> Option<Vec<u8>> {
        let first = self.queue.front()?.id.as_ref().map(|part| &part.reply);
        let limit = self.rate * 2 / 50;
        let mut data = Vec::with_capacity(limit);
        for packet in &self.queue {
            if packet.id.as_ref().map(|part| &part.reply) != first {
                break;
            }
            let remaining = &packet.bytes[packet.cursor..];
            let skip = outstanding.min(remaining.len());
            outstanding -= skip;
            let remaining = &remaining[skip..];
            data.extend_from_slice(&remaining[..remaining.len().min(limit - data.len())]);
            if data.len() == limit {
                break;
            }
        }
        (!data.is_empty()).then_some(data)
    }

    pub(crate) fn head_matches(&self, id: &Reply) -> bool {
        self.queue
            .front()
            .and_then(|packet| packet.id.as_ref())
            .is_some_and(|part| &part.reply == id)
    }

    /// Simulated playback spends exactly one quantum on the replay clock.
    pub(crate) fn tick(&mut self, consume: impl FnMut(Bytes) -> Result<()>) -> Result<Vec<Value>> {
        self.consume(2 * self.rate / 50, consume)
    }

    /// The live path commits exactly the source bytes behind the confirmed
    /// frame, never its zero padding or data enqueued since it was sent.
    pub(crate) fn consume(
        &mut self,
        mut bytes: usize,
        mut consume: impl FnMut(Bytes) -> Result<()>,
    ) -> Result<Vec<Value>> {
        let mut acks = Vec::new();
        while bytes != 0 {
            let Some(packet) = self.queue.front_mut() else {
                break;
            };
            let n = bytes.min(packet.bytes.len() - packet.cursor);
            consume(packet.bytes.slice(packet.cursor..packet.cursor + n))?;
            packet.cursor += n;
            bytes -= n;
            self.ledger.consumed += (n / 2) as u64;
            if let Some(id) = &packet.id {
                self.replies
                    .get_mut(&id.reply)
                    .ok_or("missing reply")?
                    .consumed += (n / 2) as u64;
            }
            if packet.cursor < packet.bytes.len() {
                break;
            }
            if let Some(part) = self.queue.pop_front().and_then(|p| p.id) {
                self.replies
                    .get_mut(&part.reply)
                    .ok_or("missing reply")?
                    .pending -= 1;
                acks.push(
                    json!({"action":"playback.chunk.completed","run_id":part.reply.run_id,
                    "turn_id":part.reply.turn_id,"chunk_id":part.chunk_id}),
                );
                self.ledger.acknowledged_chunks += 1;
                if let Some(end) = self.finish(part.reply) {
                    acks.push(end);
                }
            }
        }
        Ok(acks)
    }
}

pub(crate) fn bounded_append(target: &mut String, value: &str) {
    let mut len = value.len().min(4096 - target.len());
    while !value.is_char_boundary(len) {
        len -= 1;
    }
    target.push_str(&value[..len]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tone;
    fn id(n: &str) -> Reply {
        Reply {
            run_id: n.into(),
            turn_id: "turn".into(),
        }
    }
    fn part(n: &str, c: &str) -> Option<Chunk> {
        Some(Chunk {
            reply: id(n),
            chunk_id: c.into(),
        })
    }

    #[test]
    fn stop_acks_only_the_incomplete_head_and_keeps_other_runs() -> Result<()> {
        let mut sink = Playback::new(Provider::Moss);
        sink.enqueue(tone(48000, 10), part("a", "1"))?;
        sink.enqueue(tone(48000, 10), part("a", "1"))?;
        sink.enqueue(tone(48000, 80), part("a", "2"))?;
        sink.enqueue(tone(48000, 20), part("a", "3"))?;
        sink.enqueue(tone(48000, 20), part("b", "4"))?;
        sink.transcript(Provider::Moss, Some(id("a")), "已播未播".into())?;
        assert!(sink.done(id("b"))?.is_none());
        let ack = sink.tick(|_| Ok(()))?;
        assert_eq!(ack.len(), 1);
        assert_eq!(ack[0]["chunk_id"], "1");
        assert_eq!(sink.stop(id("a")).ok_or("stop")?["played_audio_ms"], 10);
        assert!(sink.stop(id("a")).is_none());
        assert!(sink.caption().is_empty());
        sink.interrupted(Some(id("a")), "已播".into());
        assert_eq!(sink.caption(), "已播");
        assert!(sink.done(id("a"))?.is_none());
        let ack = sink.tick(|_| Ok(()))?;
        assert_eq!(ack[0]["chunk_id"], "4");
        assert_eq!(ack[1]["action"], "playback.completed");
        assert_eq!(sink.ledger.consumed, 1920);
        assert_eq!(sink.ledger.discarded, 4320);
        Ok(())
    }

    #[test]
    fn revocation_and_overflow_never_manufacture_progress() -> Result<()> {
        let mut sink = Playback::new(Provider::Gpt);
        sink.enqueue(tone(16000, 12000), None)?;
        assert!(sink.enqueue(tone(16000, 1), None).is_err());
        assert!(sink.tick(|_| Err("revoked".into())).is_err());
        assert_eq!(sink.ledger.consumed, 0);
        sink.discard_pending();
        assert_eq!(sink.ledger.discarded, sink.ledger.generated);
        assert!(sink.enqueue(Bytes::from_static(&[0]), None).is_err());
        Ok(())
    }
}
