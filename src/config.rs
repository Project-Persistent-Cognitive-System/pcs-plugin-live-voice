//! Settings come exclusively from the operator's binding. Neither action arguments,
//! transcripts nor projections can choose files, credentials or network endpoints.
use crate::provider::Provider;
use bytes::Bytes;
use pcs_plugin_sdk::Result;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use tokio::{fs::File, io::AsyncReadExt};

#[derive(Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    #[default]
    ReplayMoss,
    ReplayGpt,
    MossLive,
    GptLive,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    provider: Mode,
    voice: Option<String>,
    pub(crate) realtime: bool,
    input_pcm: Option<PathBuf>,
    credential_file: Option<PathBuf>,
    pub(crate) record_dir: Option<PathBuf>,
    tail_ms: Option<usize>,
}

impl Settings {
    pub(crate) fn parse(value: serde_json::Value, offline: bool) -> Result<Self> {
        let settings: Self = serde_json::from_value(value).map_err(|_| "invalid voice settings")?;
        if !settings.replay() && offline {
            return Err("live provider disabled offline".into());
        }
        if settings.voice.as_ref().is_some_and(|name| {
            settings.provider() != Provider::Gpt
                || !matches!(
                    name.as_str(),
                    "marin" | "pearl" | "halo" | "meridian" | "harema" | "shida" | "noeul"
                )
        }) || settings.credential_file.is_some() == settings.replay()
            || (!settings.realtime && settings.input_pcm.is_some() == settings.replay())
            || (settings.realtime
                && (settings.input_pcm.is_some() || settings.record_dir.is_some()))
            || settings.tail_ms.is_some_and(|ms| ms > 15_000)
            || [
                &settings.input_pcm,
                &settings.credential_file,
                &settings.record_dir,
            ]
            .into_iter()
            .flatten()
            .any(|p| !p.is_absolute())
        {
            return Err("invalid voice mode, credential or replay path".into());
        }
        Ok(settings)
    }

    pub(crate) fn provider(&self) -> Provider {
        match self.provider {
            Mode::ReplayGpt | Mode::GptLive => Provider::Gpt,
            Mode::ReplayMoss | Mode::MossLive => Provider::Moss,
        }
    }

    pub(crate) fn voice(&self) -> &str {
        self.voice.as_deref().unwrap_or("marin")
    }

    pub(crate) fn replay(&self) -> bool {
        matches!(self.provider, Mode::ReplayMoss | Mode::ReplayGpt)
    }

    pub(crate) async fn credential(&self) -> Result<String> {
        let path = self
            .credential_file
            .as_deref()
            .ok_or("missing credential")?;
        let raw = read_limited(path, 4096).await?;
        let key = std::str::from_utf8(&raw)
            .map_err(|_| "invalid credential")?
            .trim();
        if key.is_empty() || !key.bytes().all(|c| c.is_ascii_graphic()) {
            return Err("invalid credential".into());
        }
        Ok(key.to_owned())
    }

    pub(crate) async fn source(&self) -> Result<ReplaySource> {
        let data = match &self.input_pcm {
            Some(path) => read_limited(path, 64 * 1024 * 1024).await?,
            None => tone(16_000, 1200).to_vec(),
        };
        let tail = self
            .tail_ms
            .unwrap_or(if self.replay() { 100 } else { 4000 });
        ReplaySource::new(data, tail)
    }
}

async fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let meta = tokio::fs::symlink_metadata(path).await?;
    if !meta.is_file() || meta.len() > limit {
        return Err("invalid input file".into());
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    File::open(path)
        .await?
        .take(limit + 1)
        .read_to_end(&mut data)
        .await?;
    if data.is_empty() || data.len() as u64 > limit {
        return Err("invalid input length".into());
    }
    Ok(data)
}

// Deterministic square wave, no capture or playback devices.
pub(crate) fn tone(rate: usize, millis: usize) -> Bytes {
    (0..rate * millis / 1000)
        .flat_map(|i| {
            (if i * 880 / rate % 2 == 0 {
                512i16
            } else {
                -512i16
            })
            .to_le_bytes()
        })
        .collect::<Vec<_>>()
        .into()
}

pub(crate) struct ReplaySource(Bytes);

impl ReplaySource {
    fn new(mut data: Vec<u8>, tail_ms: usize) -> Result<Self> {
        if data.is_empty() || data.len() % 2 != 0 || data.starts_with(b"RIFF") {
            return Err("expected raw mono PCM16LE, 16 kHz".into());
        }
        data.resize(data.len() + tail_ms * 32, 0);
        Ok(Self(data.into()))
    }

    pub(crate) fn next(&mut self) -> Option<Bytes> {
        let bytes = self.0.len().min(640);
        (bytes != 0).then(|| self.0.split_to(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn voice_is_selected_at_session_creation() -> Result<()> {
        let conf = Settings::parse(json!({"provider":"replay-gpt","voice":"halo"}), true)?;
        let start = conf.provider().start(conf.voice());
        let message: serde_json::Value = serde_json::from_str(start.to_text()?)?;
        assert_eq!(message["session"]["audio"]["output"]["voice"], "halo");
        assert!(Settings::parse(json!({"provider":"replay-moss","voice":"halo"}), true).is_err());
        assert!(Settings::parse(json!({"provider":"replay-gpt","voice":"invalid"}), true).is_err());
        Ok(())
    }

    #[test]
    fn only_the_operator_can_use_live_with_explicit_local_files() -> Result<()> {
        let file = std::env::current_exe()?;
        let args = json!({"provider":"gpt-live","input_pcm":file,"credential_file":file});
        assert!(Settings::parse(args.clone(), false).is_ok());
        assert!(Settings::parse(args, true).is_err());
        for args in [
            json!({"provider":"moss-live"}),
            json!({"provider":"replay-gpt","credential_file":file}),
            json!({"provider":"moss-live","credential_file":file,"input_pcm":"relative"}),
            json!({"provider":"moss-live","input_pcm":file,"credential_file":file,"url":"ws://example"}),
            json!({"api_key":"no"}),
            json!({"tail_ms":15001}),
        ] {
            assert!(Settings::parse(args, false).is_err());
        }
        Ok(())
    }

    #[test]
    fn realtime_requires_a_dedicated_credential_and_forbids_capture_or_replay() -> Result<()> {
        let file = std::env::current_exe()?;
        let live = json!({"provider":"gpt-live","credential_file":file,"realtime":true});
        assert!(Settings::parse(live.clone(), false)?.realtime);
        assert!(Settings::parse(live.clone(), true).is_err());
        for key in ["input_pcm", "record_dir"] {
            let mut mixed = live.clone();
            mixed[key] = json!(file);
            assert!(Settings::parse(mixed, false).is_err());
        }
        assert!(Settings::parse(json!({"provider":"moss-live","realtime":true}), false).is_err());
        assert!(Settings::parse(
            json!({"provider":"moss-live","credential_file":file}),
            false
        )
        .is_err());
        assert!(!Settings::parse(json!({}), true)?.realtime);
        Ok(())
    }

    #[test]
    fn replays_whole_samples_and_tail_without_hardware() -> Result<()> {
        let mut source = ReplaySource::new(vec![1; 642], 1)?;
        assert_eq!(source.next().map(|b| b.len()), Some(640));
        assert_eq!(source.next().map(|b| b.len()), Some(34));
        assert!(source.next().is_none());
        assert!(ReplaySource::new(vec![1], 0).is_err());
        assert!(ReplaySource::new(b"RIFF".to_vec(), 0).is_err());
        Ok(())
    }
}
