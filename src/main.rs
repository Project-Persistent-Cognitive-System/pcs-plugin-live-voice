#![forbid(unsafe_code)]
mod config;
mod fixture;
mod media;
mod playback;
mod provider;
mod record;
mod session;
mod transcript;
#[cfg(test)]
mod verification;

use config::Settings;
use pcs_plugin_sdk::{
    ActionSession, ContextView, Effect, Evidence, Observation, Phase, Plugin, PluginContext,
    Result, Runtime,
};
use serde_json::Value;
use session::Host;

struct LiveVoice;

impl Plugin for LiveVoice {
    async fn activate(&self, ctx: PluginContext) -> Result<()> {
        let settings = Settings::parse(ctx.settings, ctx.offline)?;
        if settings.realtime && !ctx.ports.enabled(media::CHANNEL) {
            return Err("media port unavailable".into());
        }
        Ok(())
    }

    async fn execute(&self, session: ActionSession) -> Result<Value> {
        // The host compiles this optional argument into ContextView.intent.
        // Do not forward a raw argument to the provider instruction channel.
        let valid = session.args.as_object().is_some_and(|args| {
            args.iter().all(|(k, v)| {
                matches!(k.as_str(), "instruction" | "media_session") && v.is_string()
            })
        });
        if session.action != "converse" || !session.continuous || !valid {
            return Err("invalid voice action".into());
        }
        let settings = Settings::parse(session.ctx.settings.clone(), session.ctx.offline)?;
        let task = session.task.clone();
        // Only the host can bind this opaque ID. Do not expose it in the
        // published action schema, projections, observations, or result.
        let media = media::Media::bind(
            settings.realtime,
            session.args.get("media_session"),
            &session.ctx.ports,
        )?;
        session::run(session, settings, &task, media).await
    }
}

impl Host for ActionSession {
    fn active(&self) -> bool {
        self.check()
    }
    fn current(&self) -> ContextView {
        self.context()
    }
    async fn update(&mut self) -> Result<ContextView> {
        self.changed().await
    }
    async fn revoked(&self) {
        self.cancelled().await
    }
    async fn observe_input(&self, observation: Observation) -> bool {
        self.ctx.observer.enabled() && self.observe(observation).await.is_ok()
    }
    async fn report_prefix(&self, start: u64, end: u64, text: String) -> Result<()> {
        self.report(Effect {
            start,
            end,
            text,
            estimated: true,
            evidence: Evidence::Executed,
        })
        .await
    }
    async fn advance(&mut self, committed: u64) -> Result<bool> {
        Ok(self.boundary(committed, false).await? == Phase::Running)
    }
    async fn account(&self, units: u64) -> Result<()> {
        self.usage(units).await
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    Runtime::run(LiveVoice).await
}
