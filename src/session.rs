//! A single action owns the session and all futures. Cancelling it also drops
//! any pending WebSocket write, audio queue and connection. No autonomous retry.
use crate::{
    config::{ReplaySource, Settings, Voice},
    fixture,
    media::{Input, Media},
    playback::Playback,
    provider::{Decoder, Event, Projection, Provider},
    record::{Entry, Recorder},
    transcript::Transcript,
};
use futures_util::{SinkExt, StreamExt};
use pcs_plugin_sdk::{ContextView, Observation, Result};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::{interval, timeout, Instant, MissedTickBehavior},
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        client::IntoClientRequest, http::HeaderValue, protocol::WebSocketConfig, Message,
    },
    WebSocketStream,
};

pub(crate) trait Host: Clone {
    fn active(&self) -> bool;
    fn current(&self) -> ContextView;
    async fn update(&mut self) -> Result<ContextView>;
    async fn revoked(&self);
    async fn observe_input(&self, observation: Observation) -> bool;
    async fn report_prefix(&self, start: u64, end: u64, text: String) -> Result<()>;
    async fn advance(&mut self, committed: u64) -> Result<bool>;
    async fn account(&self, units: u64) -> Result<()>;
}

fn check(host: &impl Host) -> Result<()> {
    if host.active() {
        Ok(())
    } else {
        Err("no active execution grant".into())
    }
}

pub(crate) async fn run(
    host: impl Host,
    settings: Settings,
    task: &str,
    media: Option<Media>,
) -> Result<Value> {
    check(&host)?;
    if settings.realtime != media.is_some() {
        return Err("media binding mismatch".into());
    }
    let (record, writer) = Recorder::open(settings.record_dir.as_deref(), task).await?;
    let (tx, mut rx) = mpsc::channel::<Observation>(8);
    let observer = host.clone();
    let forward = async move {
        let mut accepted = 0;
        while let Some(observation) = rx.recv().await {
            // An observation is optional. A refusal is not grounds for a
            // retry or a request for additional authority.
            if observer.active() && observer.observe_input(observation).await {
                accepted += 1;
            }
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(accepted)
    };
    let session = LiveSession {
        provider: settings.provider(),
        host: host.clone(),
        record,
        tx,
        sink: Playback::new(settings.provider()),
        committed: 0,
        projections: Projection::default(),
    };
    let action = async move {
        // Validate the entire replay before creating a billable session.
        let source = if settings.realtime {
            None
        } else {
            Some(settings.source().await?)
        };
        check(&session.host)?;
        if settings.replay() {
            let (client, server) = fixture::pair().await;
            let peer = fixture::simulate(server, &settings);
            let client = session.drive(client, &settings, source, media);
            tokio::pin!(client);
            // A yielding host is allowed to finish without opening another
            // effect. Drop the in-memory peer instead of sending a close frame.
            tokio::select! {
                summary = &mut client => summary,
                done = peer => { done?; client.await }
            }
        } else {
            let provider = settings.provider();
            let mut request = provider.endpoint().into_client_request()?;
            let mut credential =
                HeaderValue::from_str(&format!("Bearer {}", settings.credential().await?))
                    .map_err(|_| "invalid credential")?;
            credential.set_sensitive(true);
            request.headers_mut().insert("Authorization", credential);
            let config = WebSocketConfig::default()
                .max_frame_size(Some(1024 * 1024))
                .max_message_size(Some(1024 * 1024));
            check(&session.host)?;
            let (socket, _) = timeout(
                Duration::from_secs(10),
                connect_async_with_config(request, Some(config), true),
            )
            .await?
            .map_err(|_| "live WebSocket handshake failed")?;
            session.drive(socket, &settings, source, media).await
        }
    };
    tokio::select! {
        biased;
        _ = host.revoked() => Err("voice action revoked".into()),
        result = async { tokio::try_join!(action,writer,forward) } => {
            let (mut summary,(),accepted) = result?;
            summary["observations_accepted"] = json!(accepted);
            Ok(summary)
        }
    }
}

struct LiveSession<H> {
    provider: Provider,
    host: H,
    record: Recorder,
    tx: mpsc::Sender<Observation>,
    sink: Playback,
    committed: u64,
    projections: Projection,
}

async fn send<T: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<T>,
    host: &impl Host,
    msg: Message,
) -> Result<()> {
    check(host)?;
    timeout(Duration::from_secs(1), ws.send(msg)).await??;
    Ok(())
}

/// Bound the entire handshake, including any provider-specific voice round trip.
/// No projection, microphone, media readiness or playback before it completes.
pub(crate) async fn startup<T: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<T>,
    host: &impl Host,
    settings: &Settings,
) -> Result<Decoder> {
    send(ws, host, settings.voice.start()).await?;
    let mut decoder = Decoder::new(settings.provider());
    timeout(Duration::from_secs(8), async {
        let mut changing = false;
        loop {
            let event = decoder.decode(ws.next().await.ok_or("disconnected during startup")??)?;
            check(host)?;
            match event {
                Event::Ignore => continue,
                Event::Ready(voice) if !changing => {
                    let Some(command) = settings.voice.after_start(voice)? else {
                        break;
                    };
                    send(ws, host, command).await?;
                    changing = true;
                }
                Event::VoiceChanged(actual) if changing => {
                    if !matches!(&settings.voice, Voice::Moss(Some(expected)) if *expected == actual) {
                        return Err("MOSS voice confirmation mismatch".into());
                    }
                    break;
                }
                _ => return Err("unexpected event during voice startup".into()),
            }
        }
        Ok(decoder)
    })
    .await?
}

impl<H: Host> LiveSession<H> {
    async fn project<T: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ws: &mut WebSocketStream<T>,
        view: ContextView,
    ) -> Result<()> {
        if view.goals.len() > 8
            || view.memories.len() > 8
            || view.decisions.len() > 8
            || view.intent.len()
                + view.style.len()
                + view.mood.len()
                + view
                    .goals
                    .iter()
                    .chain(&view.memories)
                    .chain(&view.decisions)
                    .map(String::len)
                    .sum::<usize>()
                > 16_384
        {
            return Err("oversized voice projection".into());
        }
        let messages = self.projections.update(self.provider, view);
        if messages.len() > 48 {
            return Err("too many voice projection fragments".into());
        }
        for message in messages {
            send(ws, &self.host, message).await?;
        }
        Ok(())
    }

    fn observe(&self, phrase: String) {
        if !phrase.trim().is_empty() {
            let _ = self.tx.try_send(Observation::text(phrase));
        }
    }

    async fn report(&mut self) -> Result<()> {
        let end = self.sink.ledger.consumed;
        if end > self.committed {
            let text = self.sink.caption();
            self.host
                .report_prefix(self.committed, end, text.clone())
                .await?;
            self.record.record(Entry::Audit(
                json!({"event":"prefix","start":self.committed,
                "end":end,"evidence":"simulated","estimated_caption":text}),
            ))?;
            self.committed = end;
        }
        Ok(())
    }

    async fn drive<T: AsyncRead + AsyncWrite + Unpin>(
        mut self,
        mut ws: WebSocketStream<T>,
        settings: &Settings,
        mut source: Option<ReplaySource>,
        mut media: Option<Media>,
    ) -> Result<Value> {
        let provider = self.provider;
        let mut decoder = startup(&mut ws, &self.host, settings).await?;
        let mut text = Transcript::default();
        self.project(&mut ws, self.host.current()).await?;
        if provider == Provider::Moss {
            send(
                &mut ws,
                &self.host,
                Message::text(r#"{"action":"mic_state","enabled":true}"#),
            )
            .await?;
        }
        if let Some(stream) = &media {
            check(&self.host)?;
            stream.ready()?;
        }
        self.record.record(Entry::Audit(
            json!({"event":"start","sample_rate":provider.rate(),
            "format":"mono_s16le","fixture":settings.replay()}),
        ))?;
        let mut changes = self.host.clone();
        let mut frame_clock = interval(Duration::from_millis(20));
        // Keep the 20 ms cadence anchored even with coarse OS timers. Never
        // burst overdue frames or infer consumption for skipped deadlines.
        frame_clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut tick = 0u64;
        let mut next_update = 0u64;
        let mut frames = 0u64;
        let mut closing = None;
        let mut usage_ms = None;
        let mut eof = None;
        let mut yielded = false;
        loop {
            tokio::select! {
                message = ws.next() => {
                    check(&self.host)?;
                    let event = decoder.decode(message.ok_or("missing final receipt")??)?;
                    let ack = match event {
                        Event::Closing => {
                            closing.get_or_insert_with(||Instant::now()+Duration::from_secs(5));
                            None
                        }
                        Event::Closed(usage) => {
                            usage_ms = usage;
                            if let Some(units) = usage.filter(|n| *n>0) { self.host.account(units).await?; }
                            break;
                        }
                        _ if closing.is_some() => None,
                        Event::Ready(_) | Event::VoiceChanged(_) => {
                            return Err("unexpected provider session or voice change".into());
                        }
                        Event::Audio(bytes,id) => { self.sink.enqueue(bytes,id)?; None }
                        Event::Done(id) => self.sink.done(id)?,
                        Event::Stop(id) => {
                            let affected = self.sink.head_matches(&id) || self.sink.drained();
                            let ack = self.sink.stop(id);
                            if affected && ack.is_some() {
                                if let Some(stream) = &mut media { stream.flush()?; }
                            }
                            ack
                        }
                        Event::Interrupted(id,caption) => { self.sink.interrupted(id,caption); None }
                        Event::Output(id,caption) => { self.sink.transcript(provider,id,caption)?; None }
                        Event::InputDelta(delta) => { text.delta(&delta,tick); None }
                        Event::InputSnapshot { turn,text:words,complete,revised } => {
                            if let Some(phrase) = text.snapshot(turn,words,complete,revised) { self.observe(phrase); }
                            None
                        }
                        Event::Delegation{id,hint} => {
                            let _ = self.tx.try_send(Observation::uncertainty(text.uncertainty(&hint)));
                            send(&mut ws,&self.host,provider.decline(id)).await?;
                            None
                        }
                        _ => None,
                    };
                    if let Some(ack) = ack {
                        self.record.record(Entry::Audit(ack.clone()))?;
                        send(&mut ws,&self.host,Message::text(ack.to_string())).await?;
                    }
                }
                event = Media::receive(&mut media), if closing.is_none() => {
                    check(&self.host)?;
                    match event? {
                        Input::Pcm(bytes) => {
                            send(&mut ws, &self.host, provider.input(bytes)).await?;
                            frames += 1;
                        }
                        Input::Consumed(n) => {
                            for ack in self.sink.consume(n, |_| Ok(()))? {
                                send(&mut ws, &self.host, Message::text(ack.to_string())).await?;
                            }
                        }
                        Input::Closed => {
                            self.sink.discard_pending();
                            eof = Some(Instant::now());
                            send(&mut ws,&self.host,provider.close()).await?;
                            closing = Some(Instant::now()+Duration::from_secs(5));
                        }
                    }
                }
                update = changes.update(), if closing.is_none() && tick >= next_update => {
                    // A burst coalesces on the SDK watch, at most five pushes per second.
                    next_update = tick + 10;
                    self.project(&mut ws,update?).await?;
                }
                _ = frame_clock.tick() => {
                    check(&self.host)?;
                    tick += 1;
                    if let Some(at) = closing {
                        if Instant::now() >= at { return Err("missing session.closed".into()); }
                        continue;
                    } else if let Some(stream) = &mut media {
                        stream.tick(provider,&self.sink)?;
                    } else if let Some(frame) = source.as_mut().and_then(ReplaySource::next) {
                        send(&mut ws,&self.host,provider.input(frame)).await?;
                        frames += 1;
                    } else {
                        let deadline = eof.get_or_insert_with(||Instant::now()+Duration::from_secs(12));
                        if self.sink.drained() || Instant::now() >= *deadline {
                            send(&mut ws,&self.host,provider.close()).await?;
                            closing = Some(Instant::now()+Duration::from_secs(5));
                            continue;
                        }
                    }
                    if let Some(phrase) = text.phrase(tick,false) { self.observe(phrase); }
                    if media.is_none() {
                        let acks = self.sink.tick(|bytes| {
                            check(&self.host)?;
                            self.record.record(Entry::Samples(bytes))
                        })?;
                        for ack in acks {
                            self.record.record(Entry::Audit(ack.clone()))?;
                            send(&mut ws,&self.host,Message::text(ack.to_string())).await?;
                        }
                    }
                    if tick % 50 == 0 && closing.is_none() {
                        self.report().await?;
                        // The SDK pauses the grant during this boundary. It
                        // renews leases separately without interrupting media.
                        if !self.host.advance(self.committed).await? { yielded = true; break; }
                        self.project(&mut ws,self.host.current()).await?;
                    }
                }
            }
        }
        self.sink.discard_pending();
        if !yielded {
            if let Some(phrase) = text.phrase(tick, true) {
                self.observe(phrase);
            }
            self.report().await?;
        }
        let summary = json!({"fixture":settings.replay(),"yielded":yielded,"input_frames":frames,
            "input_complete":eof.is_some(),"provider_usage_ms":usage_ms,
            "output_rate":provider.rate(),"samples":self.sink.ledger,
            "evidence":if !settings.realtime {"simulated"} else if self.sink.ledger.consumed>0 {"endpoint_acknowledged"} else {"none"}});
        self.record
            .record(Entry::Audit(json!({"event":"finish","summary":summary})))?;
        Ok(summary)
    }
}
