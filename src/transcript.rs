//! GPT deltas form phrases. MOSS snapshots replace the current turn, and
//! corrections are separate low-trust observations, never privileged commands.
use crate::playback::bounded_append;
use std::collections::VecDeque;

#[derive(Default)]
pub(crate) struct Transcript {
    delta: String,
    started: u64,
    last_delta: u64,
    current_turn: String,
    pending: String,
    recent: VecDeque<(String, String)>,
    latest: String,
}

impl Transcript {
    pub(crate) fn delta(&mut self, text: &str, tick: u64) {
        if self.delta.is_empty() {
            self.started = tick;
        }
        self.last_delta = tick;
        bounded_append(&mut self.delta, text);
    }

    pub(crate) fn phrase(&mut self, tick: u64, finalizing: bool) -> Option<String> {
        if self.delta.is_empty()
            || (!finalizing
                && tick - self.started < 75
                && tick - self.last_delta < 25
                && !self.delta.ends_with(['。', '！', '？', '.', '!', '?']))
        {
            return None;
        }
        let phrase = std::mem::take(&mut self.delta);
        self.latest = phrase.clone();
        Some(phrase)
    }

    pub(crate) fn snapshot(
        &mut self,
        mut turn: String,
        mut text: String,
        complete: bool,
        revised: bool,
    ) -> Option<String> {
        if turn.is_empty() {
            turn.clone_from(&self.current_turn);
        }
        if !complete {
            self.current_turn = turn;
            self.pending = text;
            return None;
        }
        if turn == self.current_turn {
            if text.is_empty() && !revised {
                text = std::mem::take(&mut self.pending);
            }
            self.pending.clear();
        }
        if text.trim().is_empty() {
            return None;
        }
        if let Some((_, previous)) = self.recent.iter_mut().find(|(key, _)| *key == turn) {
            if *previous == text || !revised {
                return None;
            }
            previous.clone_from(&text);
        } else if !turn.is_empty() {
            if self.recent.len() == 16 {
                self.recent.pop_front();
            }
            self.recent.push_back((turn, text.clone()));
        }
        self.latest = text.chars().take(1000).collect();
        Some(if revised {
            format!("语音转写修订：{}", self.latest)
        } else {
            self.latest.clone()
        })
    }

    pub(crate) fn uncertainty(&self, hint: &str) -> String {
        let context = if hint.is_empty() {
            if !self.delta.is_empty() {
                &self.delta
            } else {
                &self.latest
            }
        } else {
            hint
        };
        format!(
            "当前语音会话缺少可核实的资料。相关语境（外部转写）{}",
            context.chars().take(300).collect::<String>()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_observation_per_phrase_or_snapshot_revision() {
        let mut t = Transcript::default();
        t.delta("年", 2);
        t.delta("会", 3);
        assert!(t.phrase(4, false).is_none());
        t.delta("？", 5);
        assert_eq!(t.phrase(5, false).as_deref(), Some("年会？"));
        assert!(t.phrase(28, true).is_none());
        assert!(t.uncertainty("").contains("年会？"));
        assert!(t
            .snapshot("1".into(), "去年".into(), false, false)
            .is_none());
        assert_eq!(
            t.snapshot("1".into(), "去年的活动".into(), true, false)
                .as_deref(),
            Some("去年的活动")
        );
        assert!(t
            .snapshot("1".into(), "去年的活动".into(), true, false)
            .is_none());
        assert!(t
            .snapshot("1".into(), "今年的活动".into(), true, true)
            .is_some_and(|s| s.contains("修订")));
        assert!(t
            .snapshot("1".into(), "去年的活动".into(), true, false)
            .is_none());
    }
}
