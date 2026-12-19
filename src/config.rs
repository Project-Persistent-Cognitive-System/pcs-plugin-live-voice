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
struct SettingsInput {
    provider: Mode,
    voice: Option<String>,
    gpt_voice_id: Option<String>,
    moss_voice: Option<String>,
    moss_voice_id: Option<String>,
    realtime: bool,
    input_pcm: Option<PathBuf>,
    credential_file: Option<PathBuf>,
    record_dir: Option<PathBuf>,
    tail_ms: Option<usize>,
}

/// Only the typed selection crosses into the provider protocol. Never forward a
/// display name as a MOSS ID or a custom GPT ID as a built-in voice string.
pub(crate) enum Voice {
    GptBuiltin(String),
    GptCustom(String),
    Moss(Option<String>),
}

pub(crate) struct Settings {
    pub(crate) voice: Voice,
    replay: bool,
    pub(crate) realtime: bool,
    input_pcm: Option<PathBuf>,
    credential_file: Option<PathBuf>,
    pub(crate) record_dir: Option<PathBuf>,
    tail_ms: Option<usize>,
}

fn voice_id(value: Option<String>, max: usize) -> Result<Option<String>> {
    let Some(id) = value.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if id.len() > max
        || id.starts_with("sk-")
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err("invalid provider voice ID".into());
    }
    Ok(Some(id))
}

impl SettingsInput {
    fn resolve(self) -> Result<Settings> {
        let selection = match self.provider {
            Mode::ReplayGpt | Mode::GptLive => {
                if self.moss_voice.is_some() || self.moss_voice_id.is_some() {
                    return Err("MOSS voice supplied for GPT".into());
                }
                let name = self.voice.unwrap_or_else(|| "marin".into());
                // Use the compiled manifest as the allowlist for both UI and CLI.
                let manifest: serde_json::Value =
                    serde_json::from_str(include_str!("../manifest.json"))?;
                if !manifest["settings_schema"]["properties"]["voice"]["enum"]
                    .as_array()
                    .is_some_and(|names| names.iter().any(|v| v == &name))
                {
                    return Err("unknown GPT voice".into());
                }
                match voice_id(self.gpt_voice_id, 128)? {
                    Some(id) if id.starts_with("voice_") && id.len() > 6 => Voice::GptCustom(id),
                    Some(_) => return Err("expected GPT custom voice ID".into()),
                    None => Voice::GptBuiltin(name),
                }
            }
            Mode::ReplayMoss | Mode::MossLive => {
                if self.voice.is_some() || self.gpt_voice_id.is_some() {
                    return Err("GPT voice supplied for MOSS".into());
                }
                let preset = match self.moss_voice.as_deref() {
                    None | Some("服务默认") => None,
                    Some("暖暖") => Some("6c3152b1-1d4f-4e49-ade3-09f447712fec"),
                    Some("沐沐") => Some("6cc93520-3207-4f7a-bca9-2d560b9c306b"),
                    Some(_) => return Err("unknown MOSS voice".into()),
                };
                Voice::Moss(
                    voice_id(self.moss_voice_id, 256)?.or_else(|| preset.map(str::to_owned)),
                )
            }
        };
        Ok(Settings {
            voice: selection,
            replay: matches!(self.provider, Mode::ReplayMoss | Mode::ReplayGpt),
            realtime: self.realtime,
            input_pcm: self.input_pcm,
            credential_file: self.credential_file,
            record_dir: self.record_dir,
            tail_ms: self.tail_ms,
        })
    }
}

impl Settings {
    pub(crate) fn parse(value: serde_json::Value, offline: bool) -> Result<Self> {
        let settings = serde_json::from_value::<SettingsInput>(value)
            .map_err(|_| "invalid voice settings")?
            .resolve()?;
        if !settings.replay() && offline {
            return Err("live provider disabled offline".into());
        }
        if settings.credential_file.is_some() == settings.replay()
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
        match self.voice {
            Voice::GptBuiltin(_) | Voice::GptCustom(_) => Provider::Gpt,
            Voice::Moss(_) => Provider::Moss,
        }
    }

    pub(crate) fn replay(&self) -> bool {
        self.replay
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
        let output = |value| -> Result<serde_json::Value> {
            let conf = Settings::parse(value, true)?;
            let message: serde_json::Value = serde_json::from_str(conf.voice.start().to_text()?)?;
            assert_eq!(message["type"], "session.start");
            Ok(message["session"]["audio"]["output"]["voice"].clone())
        };
        assert_eq!(output(json!({"provider":"replay-gpt"}))?, "marin");
        for name in [
            "halo", "bailin", "tanyang", "meridian", "marin", "pearl", "harema", "shida", "noeul",
        ] {
            assert_eq!(
                output(json!({"provider":"replay-gpt","voice":name,"gpt_voice_id":""}))?,
                name
            );
        }
        assert_eq!(
            output(json!({"provider":"replay-gpt","voice":"halo","gpt_voice_id":"voice_123"}))?,
            json!({"id":"voice_123"})
        );
        Ok(())
    }

    #[test]
    fn moss_presets_select_ids_after_attachment_only() -> Result<()> {
        for (preset, custom, expected) in [
            ("服务默认", "", None),
            ("暖暖", "", Some("6c3152b1-1d4f-4e49-ade3-09f447712fec")),
            ("沐沐", "", Some("6cc93520-3207-4f7a-bca9-2d560b9c306b")),
            ("暖暖", "account-123", Some("account-123")),
        ] {
            let settings = Settings::parse(
                json!({"provider":"replay-moss","moss_voice":preset,"moss_voice_id":custom}),
                true,
            )?;
            let first: serde_json::Value = serde_json::from_str(settings.voice.start().to_text()?)?;
            assert_eq!(
                first,
                json!({"action":"attach_session","session_id":null,"memory_scope":"session","delegation":{"type":"client"}})
            );
            let change = settings.voice.after_start(serde_json::Value::Null)?;
            let actual = change
                .map(|msg| -> Result<serde_json::Value> {
                    Ok(serde_json::from_str(msg.to_text()?)?)
                })
                .transpose()?;
            assert_eq!(
                actual,
                expected.map(|id| json!({"action":"change_voice","voice_name":id}))
            );
        }
        Ok(())
    }

    #[test]
    fn cloud_and_replay_use_identical_voice_requests_without_reading_credentials() -> Result<()> {
        for (mode, replay, options) in [
            ("gpt-live", "replay-gpt", json!({"voice":"tanyang"})),
            (
                "gpt-live",
                "replay-gpt",
                json!({"gpt_voice_id":"voice_custom"}),
            ),
            ("moss-live", "replay-moss", json!({"moss_voice":"沐沐"})),
            (
                "moss-live",
                "replay-moss",
                json!({"moss_voice_id":"sample-123"}),
            ),
        ] {
            let mut input = options;
            input["provider"] = json!(replay);
            input["realtime"] = json!(true);
            let local = Settings::parse(input.clone(), true)?;
            input["provider"] = json!(mode);
            input["credential_file"] = json!(std::env::current_exe()?);
            assert!(Settings::parse(input.clone(), true).is_err());
            let cloud = Settings::parse(input, false)?;
            assert!(local.replay() && !cloud.replay());
            assert_eq!(local.voice.start(), cloud.voice.start());
            assert_eq!(
                local.voice.after_start(json!(null))?,
                cloud.voice.after_start(json!(null))?
            );
        }
        Ok(())
    }

    #[test]
    fn invalid_or_foreign_voice_settings_fail_before_connecting() -> Result<()> {
        let file = std::env::current_exe()?;
        for invalid in [
            json!({"provider":"replay-moss","voice":"halo"}),
            json!({"provider":"replay-moss","gpt_voice_id":"voice_123"}),
            json!({"provider":"replay-gpt","voice":"invalid"}),
            json!({"provider":"replay-gpt","moss_voice":"暖暖"}),
            json!({"provider":"replay-gpt","moss_voice_id":"account-123"}),
            json!({"provider":"replay-gpt","gpt_voice_id":"voice_"}),
            json!({"provider":"replay-gpt","gpt_voice_id":"halo"}),
            json!({"provider":"replay-gpt","gpt_voice_id":format!("voice_{}", "a".repeat(123))}),
            json!({"provider":"replay-moss","moss_voice":"unknown"}),
            json!({"provider":"replay-moss","moss_voice_id":"a".repeat(257)}),
            json!({"provider":"replay-moss","moss_voice_id":"   "}),
            json!({"provider":"moss-live","realtime":true,"credential_file":file,"moss_voice_id":"https://example.org/voice"}),
            json!({"provider":"gpt-live","realtime":true,"credential_file":file,"gpt_voice_id":"voice_123\n"}),
        ] {
            assert!(Settings::parse(invalid, false).is_err());
        }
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
