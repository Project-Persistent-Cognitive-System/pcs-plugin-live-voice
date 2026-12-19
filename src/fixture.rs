//! Local deterministic WebSocket peer. Both sides exchange the actual vendor
//! dialect over a bounded in-memory duplex stream, without a listener or key.
use crate::{
    config::{tone, Settings, Voice},
    provider::Provider,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use pcs_plugin_sdk::Result;
use serde_json::{json, Value};
use tokio::io::DuplexStream;
use tokio_tungstenite::{
    tungstenite::{protocol::Role, Message},
    WebSocketStream,
};

pub(crate) type Socket = WebSocketStream<DuplexStream>;

pub(crate) async fn pair() -> (Socket, Socket) {
    let (client, server) = tokio::io::duplex(128 * 1024);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    (client, server)
}

async fn event(ws: &mut Socket, value: Value) -> Result<()> {
    ws.send(Message::text(value.to_string())).await?;
    Ok(())
}

pub(crate) async fn simulate(mut ws: Socket, settings: &Settings) -> Result<()> {
    let provider = settings.provider();
    let realtime = settings.realtime;
    let first: Value = serde_json::from_str(ws.next().await.ok_or("missing start")??.to_text()?)?;
    match &settings.voice {
        Voice::Moss(id) => {
            if first["action"] != "attach_session"
                || first["delegation"]["type"] != "client"
                || first["memory_scope"] != "session"
                || first.get("voice_name").is_some()
            {
                return Err("fixture MOSS attachment mismatch".into());
            }
            event(&mut ws,json!({"action":"session_attached","data":{"delegation":"client","memory_scope":"session"}})).await?;
            if let Some(id) = id {
                let msg = ws.next().await.ok_or("missing voice selection")??;
                let change: Value = serde_json::from_str(msg.to_text()?)?;
                if change != json!({"action":"change_voice","voice_name":id}) {
                    return Err("fixture MOSS voice mismatch".into());
                }
                event(
                    &mut ws,
                    json!({"action":"voice_changed","data":{"name":id}}),
                )
                .await?;
            }
        }
        voice => {
            let output = &first["session"]["audio"]["output"]["voice"];
            if first["type"] != "session.start"
                || first["session"]["audio"]["format"]["rate"] != 16000
                || first["session"]["delegation"]["type"] != "client"
                || !matches!(voice, Voice::GptBuiltin(name) if output == name)
                    && !matches!(voice, Voice::GptCustom(id) if *output == json!({"id":id}))
            {
                return Err("fixture GPT start mismatch".into());
            }
            event(&mut ws,json!({"type":"session.started","session":{"delegation":{"type":"client"},"audio":{"output":{"voice":output}}}})).await?;
        }
    }
    let mut enabled = provider == Provider::Gpt;
    let mut frames = 0;
    let mut ack = Vec::new();
    let mut declined = false;
    while let Some(msg) = ws.next().await {
        let msg = msg?;
        let audio = if msg.is_binary() && provider == Provider::Moss {
            msg.into_data()
        } else {
            let object: Value = serde_json::from_str(msg.to_text()?)?;
            match object[provider.key()]
                .as_str()
                .ok_or("invalid fixture event")?
            {
                "session.input_audio.append" if provider == Provider::Gpt => STANDARD
                    .decode(object["audio"].as_str().ok_or("fixture audio")?)?
                    .into(),
                "mic_state" => {
                    enabled = object["enabled"] == true;
                    continue;
                }
                "session.close" => {
                    // A remote party can leave at any time, even without
                    // confirming a single frame. File replay is deterministic.
                    if !realtime
                        && (frames < 60
                            || !declined
                            || (provider == Provider::Moss
                                && ack
                                    != [
                                        "playback.chunk.completed",
                                        "playback.completed",
                                        "playback.stopped",
                                    ]))
                    {
                        return Err("incomplete offline scenario".into());
                    }
                    event(&mut ws, json!({(provider.key()):"session.closed"})).await?;
                    return Ok(());
                }
                "session.thinking.append"
                | "session.instructions.append"
                | "session.commentary.append" => {
                    if object["delegation_id"] == "d1" {
                        if provider == Provider::Moss && object["status"] != "failed" {
                            return Err("delegation not declined".into());
                        }
                        declined = true;
                    } else if provider == Provider::Gpt && frames != 0 {
                        // A deterministic response to mid-session changes makes
                        // control routing observable without modeling an LLM.
                        let delta = match object["type"].as_str() {
                            Some("session.instructions.append") => "意图更新。",
                            Some("session.thinking.append") => "背景更新。",
                            _ => "信息更新。",
                        };
                        event(
                            &mut ws,
                            json!({"type":"session.output_transcript.delta","delta":delta}),
                        )
                        .await?;
                        event(&mut ws,json!({"type":"session.output_audio.delta","delta":STANDARD.encode(tone(16000,40))})).await?;
                    }
                    continue;
                }
                name if name.starts_with("playback.") => {
                    if name == "playback.stopped" {
                        let millis = object["played_audio_ms"]
                            .as_u64()
                            .ok_or("missing partial progress")?;
                        if (!realtime && millis == 0) || millis >= 400 {
                            return Err("bad partial head".into());
                        }
                        event(
                            &mut ws,
                            json!({"action":"response.interrupted","data":{
                            "run_id":"r2","turn_id":"t","text":"回"}}),
                        )
                        .await?;
                    }
                    ack.push(name.to_owned());
                    continue;
                }
                _ => return Err("unrecognized fixture request".into()),
            }
        };
        if !enabled || audio.len() > 640 || audio.len() % 2 != 0 || (realtime && audio.len() != 640)
        {
            return Err("bad replay input".into());
        }
        frames += 1;
        match (provider, frames) {
            (Provider::Gpt, 2 | 3) => {
                event(
                    &mut ws,
                    json!({"type":"session.input_transcript.delta",
                    "delta":if frames == 2 {"离线模拟，"} else {"测试语音回放。"}}),
                )
                .await?
            }
            (Provider::Gpt, 6) => {
                event(
                    &mut ws,
                    json!({"type":"session.output_transcript.delta","delta":"回放测试。"}),
                )
                .await?;
                // A synthetic response only. Never reflect the caller's
                // private PCM, even while exercising the transport offline.
                event(&mut ws,json!({"type":"session.output_audio.delta","delta":STANDARD.encode(tone(16000,200))})).await?;
            }
            (Provider::Moss, 2 | 3) => {
                event(&mut ws,json!({"action":if frames == 2 {"input.transcript.updated"} else {"input.transcript.done"},
                    "data":{"turn":"1","text":if frames == 2 {"离线模拟"} else {"离线模拟，测试语音回放。"}}})).await?;
            }
            (Provider::Moss, 6 | 24) => {
                let id = if frames == 6 { "r1" } else { "r2" };
                event(
                    &mut ws,
                    json!({"action":"output.transcript.done",
                    "data":{"run_id":id,"turn_id":"t","text":"回放测试。"}}),
                )
                .await?;
                event(
                    &mut ws,
                    json!({"action":"response.audio.context",
                    "data":{"run_id":id,"turn_id":"t","chunk_id":"c"}}),
                )
                .await?;
                ws.send(Message::binary(tone(
                    48000,
                    if frames == 6 { 120 } else { 400 },
                )))
                .await?;
                if frames == 6 {
                    event(&mut ws,json!({"action":"response.audio.done","data":{"run_id":"r1","turn_id":"t"}})).await?;
                }
            }
            (Provider::Moss, 28) => {
                event(
                    &mut ws,
                    json!({"action":"response.audio.stop","data":{"run_id":"r2","turn_id":"t"}}),
                )
                .await?
            }
            (_, 34) => {
                let mut data = json!({"delegation":{"id":"d1","target":"client"}});
                let message = if provider == Provider::Moss {
                    json!({"action":"session.delegation.created","data":data})
                } else {
                    data["type"] = json!("session.delegation.created");
                    data
                };
                event(&mut ws, message).await?;
            }
            _ => {}
        }
    }
    Err("fixture disconnected".into())
}
