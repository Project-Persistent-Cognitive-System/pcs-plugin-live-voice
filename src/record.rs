//! Explicit opt-in, append-free files. Only simulated consumption reaches PCM.
//! The recorder does not persist bearer keys, intents or the caller's speech.
use bytes::Bytes;
use pcs_plugin_sdk::Result;
use serde_json::Value;
use std::path::Path;
use tokio::{
    fs::File,
    io::{AsyncWriteExt, BufWriter},
    sync::mpsc,
};

pub(crate) enum Entry {
    Samples(Bytes),
    Audit(Value),
}

pub(crate) struct Recorder(Option<mpsc::Sender<Entry>>);

impl Recorder {
    pub(crate) async fn open(
        dir: Option<&Path>,
        task: &str,
    ) -> Result<(Self, impl std::future::Future<Output = Result<()>>)> {
        let files = if let Some(dir) = dir {
            if !dir.is_absolute()
                || !tokio::fs::symlink_metadata(dir).await?.is_dir()
                || task.is_empty()
                || task.len() > 128
                || !task.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
            {
                return Err("invalid recording location or id".into());
            }
            let pcm = File::create_new(dir.join(format!("{task}.pcm"))).await?;
            let log = File::create_new(dir.join(format!("{task}.jsonl"))).await?;
            Some((BufWriter::new(pcm), BufWriter::new(log)))
        } else {
            None
        };
        let (tx, mut rx) = mpsc::channel(128);
        let recorder = Self(files.is_some().then_some(tx));
        let worker = async move {
            if let Some((mut pcm, mut log)) = files {
                while let Some(event) = rx.recv().await {
                    match event {
                        Entry::Samples(bytes) => pcm.write_all(&bytes).await?,
                        Entry::Audit(value) => {
                            log.write_all(serde_json::to_string(&value)?.as_bytes())
                                .await?;
                            log.write_all(b"\n").await?;
                            pcm.flush().await?;
                            log.flush().await?;
                        }
                    }
                }
                pcm.flush().await?;
                log.flush().await?;
            }
            Ok(())
        };
        Ok((recorder, worker))
    }

    pub(crate) fn record(&self, event: Entry) -> Result<()> {
        if let Some(tx) = &self.0 {
            tx.try_send(event)
                .map_err(|_| "recording queue unavailable")?;
        }
        Ok(())
    }
}
