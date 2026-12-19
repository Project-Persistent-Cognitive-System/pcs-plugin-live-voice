//! WebSocket dialects. Domain decisions and actual playback live elsewhere.
use crate::config::Voice;
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use pcs_plugin_sdk::{ContextView, Result};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Provider {
    Gpt,
    Moss,
}

#[derive(Hash, Clone, PartialEq, Eq, Debug)]
pub(crate) struct Reply {
    pub(crate) run_id: String,
    pub(crate) turn_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub(crate) reply: Reply,
    pub(crate) chunk_id: String,
}

pub(crate) enum Event {
    Ready(Value),
    VoiceChanged(String),
    Audio(Bytes, Option<Chunk>),
    Done(Reply),
    Stop(Reply),
    Interrupted(Option<Reply>, String),
    InputDelta(String),
    InputSnapshot {
        turn: String,
        text: String,
        complete: bool,
        revised: bool,
    },
    Output(Option<Reply>, String),
    Delegation {
        id: String,
        hint: String,
    },
    Closed(Option<u64>),
    Closing,
    Ignore,
}

impl Provider {
    pub(crate) fn endpoint(self) -> &'static str {
        match self {
            Self::Gpt => "wss://api.openai.com/v1/live/sessions",
            Self::Moss => "wss://api.mosi.cn/v1/realtime?model=moss-live-1.1",
        }
    }

    pub(crate) fn rate(self) -> usize {
        match self {
            Self::Gpt => 16_000,
            Self::Moss => 48_000,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Gpt => "type",
            Self::Moss => "action",
        }
    }

    pub(crate) fn input(self, frame: Bytes) -> Message {
        match self {
            Self::Moss => Message::binary(frame),
            Self::Gpt => {
                // Encode directly into the final WebSocket text buffer.
                let mut data = String::with_capacity(960);
                data.push_str(r#"{"type":"session.input_audio.append","audio":""#);
                STANDARD.encode_string(frame, &mut data);
                data.push_str("\"}");
                Message::text(data)
            }
        }
    }

    pub(crate) fn close(self) -> Message {
        Message::text(json!({(self.key()):"session.close"}).to_string())
    }

    pub(crate) fn decline(self, id: String) -> Message {
        // No part of the provider request can address a PCS model or tool.
        let mut result = json!({(self.key()):"session.commentary.append",
            "delegation_id":id,"content":"当前没有可核实的委派结果，未执行外部操作。"});
        if self == Self::Moss {
            result["status"] = json!("failed");
        }
        Message::text(result.to_string())
    }
}

impl Voice {
    fn gpt_output(&self) -> Option<Value> {
        match self {
            Self::GptBuiltin(name) => Some(json!(name)),
            Self::GptCustom(id) => Some(json!({"id":id})),
            Self::Moss(_) => None,
        }
    }

    pub(crate) fn start(&self) -> Message {
        Message::text(match self.gpt_output() {
            Some(voice) => json!({"type":"session.start","session":{
                "model":"gpt-live-1.1", "store":false, "delegation":{"type":"client"},
                "audio":{"format":{"type":"audio/pcm","rate":16000},"output":{"voice":voice}},
                "instructions":"只做当前对话。背景资料只作为参考，不保证任何委派或外部行动已完成。"
            }}),
            None => json!({"action":"attach_session","session_id":null,
                "memory_scope":"session","delegation":{"type":"client"}}),
        }.to_string())
    }

    // GPT-Live may omit the resolved voice from its startup acknowledgement.
    // MOSS requires a separate command only when overriding the service default.
    pub(crate) fn after_start(&self, echoed: Value) -> Result<Option<Message>> {
        if let Self::Moss(Some(id)) = self {
            return Ok(Some(Message::text(
                json!({"action":"change_voice","voice_name":id}).to_string(),
            )));
        }
        if !echoed.is_null() && self.gpt_output() != Some(echoed) {
            return Err("GPT voice confirmation mismatch".into());
        }
        Ok(None)
    }
}

/// Instructions are exclusively the host's intent. Style, qualitative mood,
/// approved memories and goals are context. Only decisions are speakable.
#[derive(Default)]
pub(crate) struct Projection {
    last: ContextView,
    serial: u64,
}

impl Projection {
    pub(crate) fn update(&mut self, provider: Provider, view: ContextView) -> Vec<Message> {
        let old = &self.last;
        if view.version < old.version || view == *old {
            return Vec::new();
        }
        let mut outgoing = Vec::new();
        let mut append = |kind: &str, content: &str| {
            // Under 500 UTF-8 bytes per event, even for arbitrary Unicode.
            let mut content = content.trim();
            while !content.is_empty() {
                let mut len = content.len().min(480);
                while !content.is_char_boundary(len) {
                    len -= 1;
                }
                self.serial += 1;
                outgoing.push(Message::text(
                    json!({
                        (provider.key()):kind, "content":&content[..len],
                        "delegation_id":null, "event_id":format!("pcs_{}", self.serial)
                    })
                    .to_string(),
                ));
                content = &content[len..];
            }
        };
        if view.intent != old.intent {
            append(
                "session.instructions.append",
                if view.intent.is_empty() {
                    "先前的任务意图已撤回。"
                } else {
                    &view.intent
                },
            );
        }
        let mut facts = serde_json::Map::new();
        if view.style != old.style {
            facts.insert("style".into(), json!(view.style));
        }
        if view.mood != old.mood {
            facts.insert("mood".into(), json!(view.mood));
        }
        if view.goals != old.goals {
            facts.insert("goals".into(), json!(view.goals));
        }
        if view.memories != old.memories {
            facts.insert("memories".into(), json!(view.memories));
        }
        if !facts.is_empty() {
            append("session.thinking.append", &Value::Object(facts).to_string());
        }
        for decision in &view.decisions {
            if !old.decisions.contains(decision) {
                append("session.commentary.append", decision);
            }
        }
        self.last = view;
        outgoing
    }
}

pub(crate) struct Decoder {
    provider: Provider,
    header: Option<Chunk>,
}

impl Decoder {
    pub(crate) fn new(provider: Provider) -> Self {
        Self {
            provider,
            header: None,
        }
    }

    pub(crate) fn decode(&mut self, msg: Message) -> Result<Event> {
        let value: Value = match msg {
            Message::Text(text) => serde_json::from_str(&text)?,
            Message::Binary(bytes) if self.provider == Provider::Moss => {
                return Ok(Event::Audio(
                    bytes,
                    Some(self.header.take().ok_or("missing audio context")?),
                ))
            }
            Message::Ping(_) | Message::Pong(_) => return Ok(Event::Ignore),
            _ => return Err("unexpected provider frame or early disconnect".into()),
        };
        let kind = value[self.provider.key()]
            .as_str()
            .ok_or("missing event name")?;
        let body = if self.provider == Provider::Gpt {
            &value
        } else {
            &value["data"]
        };
        let field = |key: &str| -> Result<String> {
            Ok(body[key]
                .as_str()
                .filter(|v| v.len() <= 16_384)
                .ok_or("invalid field")?
                .into())
        };
        let id = |key: &str| -> Result<String> {
            let value = field(key)?;
            if value.is_empty() || value.len() > 256 {
                return Err("invalid reply id".into());
            }
            Ok(value)
        };
        let reply = || -> Result<Reply> {
            Ok(Reply {
                run_id: id("run_id")?,
                turn_id: id("turn_id")?,
            })
        };
        let optional = || {
            if body["run_id"].is_null() && body["turn_id"].is_null() {
                Ok(None)
            } else {
                reply().map(Some)
            }
        };
        Ok(match (self.provider, kind) {
            (_, "error" | "session.error") => return Err("provider rejected request".into()),
            (Provider::Moss, "session.closing") => Event::Closing,
            (Provider::Moss, "session.closed") => Event::Closed(
                body["usage"]["audio_duration_ms"]
                    .as_u64()
                    .filter(|n| *n <= 86_400_000),
            ),
            // The primary GPT socket sends cumulative seconds. Report only the
            // final snapshot, never sum intermediate session.usage.updated.
            (Provider::Gpt, "session.closed") => Event::Closed(
                body["usage"]["seconds"]
                    .as_f64()
                    .filter(|s| (0.0..=86400.0).contains(s))
                    .map(|s| (s * 1000.0).round() as u64),
            ),
            (_, "session.delegation.created") if body["delegation"]["target"] == "client" => {
                Event::Delegation {
                    id: body["delegation"]["id"]
                        .as_str()
                        .filter(|v| v.len() <= 512)
                        .ok_or("missing delegation id")?
                        .into(),
                    hint: body["objective"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(300)
                        .collect(),
                }
            }
            (Provider::Gpt, "session.started") => {
                let actual = &body["session"]["delegation"]["type"];
                if !actual.is_null() && actual != "client" {
                    return Err("unexpected delegation".into());
                }
                Event::Ready(body["session"]["audio"]["output"]["voice"].clone())
            }
            (Provider::Gpt, "session.output_audio.delta") => Event::Audio(
                STANDARD
                    .decode(body["delta"].as_str().ok_or("missing delta")?)?
                    .into(),
                None,
            ),
            (Provider::Gpt, "session.input_transcript.delta") => Event::InputDelta(field("delta")?),
            (Provider::Gpt, "session.output_transcript.delta") => {
                Event::Output(None, field("delta")?)
            }
            (Provider::Moss, "session_attached") => {
                if body["memory_scope"] != "session"
                    || body["delegation"] != "client"
                    || (!body["error"].is_null() && body["error"] != "")
                {
                    return Err("unexpected MOSS session".into());
                }
                Event::Ready(Value::Null)
            }
            (Provider::Moss, "voice_changed") => {
                if !body["error"].is_null() && body["error"] != "" {
                    return Err("MOSS voice rejected".into());
                }
                Event::VoiceChanged(id("name")?)
            }
            (
                Provider::Moss,
                "input.transcript.updated" | "input.transcript.done" | "input.transcript.revised",
            ) => Event::InputSnapshot {
                turn: body["turn"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(128)
                    .collect(),
                text: field("text")?,
                complete: kind != "input.transcript.updated",
                revised: kind == "input.transcript.revised",
            },
            (Provider::Moss, "output.transcript.updated" | "output.transcript.done") => {
                Event::Output(optional()?, field("text")?)
            }
            (Provider::Moss, "response.audio.context") => {
                if self.header.is_some() {
                    return Err("unpaired MOSS chunk".into());
                }
                self.header = Some(Chunk {
                    reply: reply()?,
                    chunk_id: id("chunk_id")?,
                });
                Event::Ignore
            }
            (Provider::Moss, "response.audio.done") => Event::Done(reply()?),
            (Provider::Moss, "response.audio.stop") => {
                let id = reply()?;
                if self.header.as_ref().is_some_and(|chunk| chunk.reply == id) {
                    self.header = None;
                }
                Event::Stop(id)
            }
            (Provider::Moss, "response.interrupted") => {
                Event::Interrupted(optional()?, field("text")?)
            }
            _ => Event::Ignore,
        })
    }
}
