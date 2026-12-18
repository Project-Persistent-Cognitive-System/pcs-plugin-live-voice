//! One action, one host-owned session. The data lane carries 20 ms of mono
//! PCM16LE per packet. Neither JSON metadata nor PCM enters a projection.
use crate::{playback::Playback, provider::Provider};
use bytes::Bytes;
use pcs_plugin_sdk::{Port, Ports, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::VecDeque, future::pending, time::Duration};
use tokio::{sync::broadcast, time::Instant};

pub(crate) const CHANNEL: &str = "media.v1";
const FRAME: usize = 640;
const WINDOW: usize = 3;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    session: String,
    op: String,
    seq: Option<u64>,
}

pub(crate) enum Input {
    Pcm(Bytes),
    Consumed(usize),
    Closed,
}

struct Outstanding {
    seq: u64,
    source_bytes: usize,
    sent: Instant,
    confirmed: bool,
}

pub(crate) struct Media {
    session: String,
    rx: broadcast::Receiver<Port>,
    tx: Box<dyn Fn(Port) -> Result<()> + Send + Sync>,
    received: u64,
    sent: u64,
    pending: VecDeque<Outstanding>,
    filter: Decimator,
}

impl Media {
    pub(crate) fn bind(realtime: bool, id: Option<&Value>, ports: &Ports) -> Result<Option<Self>> {
        if !realtime && id.is_none() {
            return Ok(None);
        }
        if !realtime || !ports.enabled(CHANNEL) {
            return Err("media not enabled".into());
        }
        let session = id
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or("missing or invalid media session")?;
        // The host must wait for ready before routing the first media packet.
        // Subscribe before opening any connection, so startup cannot miss closed.
        let ports = ports.clone();
        Ok(Some(Self::new(session, ports.subscribe(), move |frame| {
            ports.try_send(frame)
        })))
    }

    pub(crate) fn new(
        session: &str,
        rx: broadcast::Receiver<Port>,
        tx: impl Fn(Port) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            session: session.to_owned(),
            rx,
            tx: Box::new(tx),
            received: 0,
            sent: 0,
            pending: VecDeque::with_capacity(WINDOW),
            filter: Decimator::default(),
        }
    }

    fn send(&self, op: &str, seq: Option<u64>, data: Bytes) -> Result<()> {
        let mut header = json!({"op":op,"session":self.session});
        if let Some(seq) = seq {
            header["seq"] = json!(seq);
        }
        (self.tx)(Port {
            channel: CHANNEL.into(),
            id: 0,
            json: serde_json::to_vec(&header)?.into(),
            data,
        })
    }

    pub(crate) fn ready(&self) -> Result<()> {
        self.send("ready", None, Bytes::new())
    }

    pub(crate) fn flush(&mut self) -> Result<()> {
        self.pending.clear();
        self.filter.reset();
        self.send("flush", None, Bytes::new())
    }

    /// Permit 60 ms of outstanding sends so a 20 ms endpoint render loop
    /// need not complete a round trip before each frame. Never replay on delay.
    pub(crate) fn tick(&mut self, provider: Provider, playback: &Playback) -> Result<()> {
        if self
            .pending
            .front()
            .is_some_and(|frame| frame.sent.elapsed() >= Duration::from_secs(2))
        {
            return Err("media acknowledgement timeout".into());
        }
        if self.pending.len() == WINDOW {
            return Ok(());
        }
        let outstanding = self.pending.iter().map(|p| p.source_bytes).sum();
        let Some(mut data) = playback.preview(outstanding) else {
            self.filter.reset();
            return Ok(());
        };
        let source_bytes = data.len();
        data.resize(2 * provider.rate() / 50, 0);
        let pcm = match provider {
            Provider::Gpt => data.into(),
            Provider::Moss => self.filter.convert(&data),
        };
        self.sent = self.sent.checked_add(1).ok_or("media sequence exhausted")?;
        self.send("pcm", Some(self.sent), pcm)?;
        self.pending.push_back(Outstanding {
            seq: self.sent,
            source_bytes,
            sent: Instant::now(),
            confirmed: false,
        });
        Ok(())
    }

    pub(crate) async fn receive(stream: &mut Option<Self>) -> Result<Input> {
        let Some(media) = stream else {
            return pending().await;
        };
        loop {
            let port = media
                .rx
                .recv()
                .await
                .map_err(|_| "media lane closed or lagged")?;
            if port.channel != CHANNEL || port.id != 0 {
                continue;
            }
            let header: Header =
                serde_json::from_slice(&port.json).map_err(|_| "invalid media header")?;
            if header.session != media.session {
                continue;
            }
            match (header.op.as_str(), header.seq, port.data.len()) {
                ("pcm", Some(n), FRAME) if n > 0 => {
                    if n <= media.received {
                        continue;
                    }
                    if n != media.received + 1 {
                        return Err("media input sequence gap".into());
                    }
                    media.received = n;
                    return Ok(Input::Pcm(port.data));
                }
                ("consumed", Some(n), 0) if n > 0 && n <= media.sent => {
                    let Some(frame) = media.pending.iter_mut().find(|p| p.seq == n) else {
                        continue; // Duplicate, or a late receipt after flush.
                    };
                    frame.confirmed = true;
                    // Effects describe a contiguous prefix. A later receipt
                    // never implies confirmation of missing earlier frames.
                    let count = media.pending.iter().take_while(|p| p.confirmed).count();
                    if count > 0 {
                        let bytes = media.pending.drain(..count).map(|p| p.source_bytes).sum();
                        return Ok(Input::Consumed(bytes));
                    }
                }
                ("closed", None, 0) => return Ok(Input::Closed),
                _ => return Err("invalid media event".into()),
            }
        }
    }
}

// A causal 49-tap Hann-windowed low-pass at 7 kHz, then 3:1 decimation.
// Keep 48 samples across 20 ms packets; reset on discontinuity or interruption.
const TAPS: usize = 49;
struct Decimator {
    coefficients: [f64; TAPS],
    history: [i16; TAPS - 1],
}

impl Default for Decimator {
    fn default() -> Self {
        use std::f64::consts::PI;
        let mut coefficients = std::array::from_fn(|i| {
            let x = i as f64 - (TAPS / 2) as f64;
            let cutoff = 2.0 * 7000.0 / 48000.0;
            let sinc = if x == 0.0 {
                cutoff
            } else {
                (PI * x * cutoff).sin() / (PI * x)
            };
            sinc * (0.5 + 0.5 * (PI * x / (TAPS / 2) as f64).cos())
        });
        let gain = coefficients.iter().sum::<f64>();
        coefficients.iter_mut().for_each(|v| *v /= gain);
        Self {
            coefficients,
            history: [0; TAPS - 1],
        }
    }
}

impl Decimator {
    fn reset(&mut self) {
        self.history.fill(0);
    }

    fn convert(&mut self, pcm: &[u8]) -> Bytes {
        let mut data = [0i16; TAPS - 1 + FRAME * 3 / 2];
        data[..TAPS - 1].copy_from_slice(&self.history);
        for (sample, pair) in data[TAPS - 1..].iter_mut().zip(pcm.chunks_exact(2)) {
            *sample = i16::from_le_bytes([pair[0], pair[1]]);
        }
        self.history.copy_from_slice(&data[FRAME * 3 / 2..]);
        let mut output = Vec::with_capacity(FRAME);
        for span in data.windows(TAPS).skip(2).step_by(3) {
            let sample = span
                .iter()
                .zip(&self.coefficients)
                .map(|(&n, k)| f64::from(n) * k)
                .sum::<f64>();
            output.extend_from_slice(&(sample.round() as i16).to_le_bytes());
        }
        output.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimation_preserves_continuity_rejects_aliases_and_clears_on_flush() {
        let mut filter = Decimator::default();
        let dc = [1234i16.to_le_bytes(); 960].concat();
        filter.convert(&dc);
        assert_eq!(
            filter.convert(&dc),
            Bytes::from([1234i16.to_le_bytes(); 320].concat())
        );
        filter.reset();
        assert_eq!(filter.convert(&[0; 1920]), Bytes::from_static(&[0; 640]));
        // 12 kHz would alias to 4 kHz if we simply picked every third sample.
        let high = [0i16, 12000, 0, -12000]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .cycle()
            .take(1920)
            .collect::<Vec<_>>();
        filter.convert(&high);
        let result = filter.convert(&high);
        assert!(result
            .chunks_exact(2)
            .all(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs() < 40));
    }
}
