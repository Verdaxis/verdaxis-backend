//! A deterministic live voice model for tests. It never opens a network
//! connection: each session plays scripted turns and records what the
//! gateway sent, so tests can check the audio, the end of each turn and the
//! tool results.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::time::{Instant, sleep_until};

use super::{
    BoxFuture, LiveVoiceSession, ToolResult, UpstreamError, UpstreamEvent, UpstreamInput,
    VoiceSessionFactory, VoiceSetup,
};

/// When a scripted turn starts to play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// As soon as the session is open.
    Connect,
    /// When the gateway ends the user's audio (`end_turn`).
    AudioEnd,
    /// When the gateway sends the first audio frame after the previous turn.
    Audio,
}

/// One step of a scripted turn.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Event(UpstreamEvent),
    /// Play nothing more until the gateway answered every tool call that
    /// this session sent.
    AwaitToolResults,
    /// Play nothing more for this long, as a model that is slow to answer.
    Wait(Duration),
    /// End the session with this failure.
    Fail(UpstreamError),
    /// Close the session normally.
    Close,
}

/// A turn of the scripted model.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptedTurn {
    pub trigger: Trigger,
    pub steps: Vec<Step>,
}

impl ScriptedTurn {
    pub fn new(trigger: Trigger, steps: Vec<Step>) -> Self {
        Self { trigger, steps }
    }
}

/// What the gateway sent, without the audio bytes.
#[derive(Clone, Debug, PartialEq)]
pub enum Recorded {
    Audio { bytes: usize },
    AudioEnd,
    ToolResults(Vec<ToolResult>),
}

#[derive(Default)]
struct Shared {
    turns: Mutex<VecDeque<ScriptedTurn>>,
    setups: Mutex<Vec<VoiceSetup>>,
    inputs: Mutex<Vec<Recorded>>,
    refuse: Mutex<Option<UpstreamError>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The scripted model. Clones share their script and their records.
#[derive(Clone, Default)]
pub struct ScriptedVoice {
    shared: Arc<Shared>,
}

impl ScriptedVoice {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue turns. Every session of this model takes turns from one queue.
    pub fn push(&self, turns: Vec<ScriptedTurn>) {
        locked(&self.shared.turns).extend(turns);
    }

    /// Refuse every new session with `error`, or accept them again.
    pub fn refuse_connections(&self, error: Option<UpstreamError>) {
        *locked(&self.shared.refuse) = error;
    }

    /// The setups of every session, in order.
    pub fn setups(&self) -> Vec<VoiceSetup> {
        locked(&self.shared.setups).clone()
    }

    /// What the gateway sent to every session, in order.
    pub fn inputs(&self) -> Vec<Recorded> {
        locked(&self.shared.inputs).clone()
    }

    /// The tool results that the gateway sent, in order.
    pub fn tool_results(&self) -> Vec<ToolResult> {
        self.inputs()
            .into_iter()
            .filter_map(|input| match input {
                Recorded::ToolResults(results) => Some(results),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// The audio bytes that the gateway forwarded.
    pub fn audio_bytes(&self) -> usize {
        self.inputs()
            .iter()
            .map(|input| match input {
                Recorded::Audio { bytes } => *bytes,
                _ => 0,
            })
            .sum()
    }
}

impl VoiceSessionFactory for ScriptedVoice {
    fn connect(
        &self,
        setup: VoiceSetup,
    ) -> BoxFuture<'_, Result<Box<dyn LiveVoiceSession>, UpstreamError>> {
        Box::pin(async move {
            if let Some(error) = *locked(&self.shared.refuse) {
                return Err(error);
            }
            locked(&self.shared.setups).push(setup);
            let mut session = ScriptedSession {
                shared: Arc::clone(&self.shared),
                pending: VecDeque::new(),
                unanswered_calls: 0,
                wait_until: None,
            };
            session.start(Trigger::Connect);
            Ok(Box::new(session) as Box<dyn LiveVoiceSession>)
        })
    }

    fn model(&self) -> &str {
        "scripted-live-model"
    }
}

struct ScriptedSession {
    shared: Arc<Shared>,
    pending: VecDeque<Step>,
    /// Tool call events sent without tool results yet.
    unanswered_calls: usize,
    /// The end of the `Wait` step in progress. It is kept outside the
    /// future, so a dropped wait resumes with the same end.
    wait_until: Option<Instant>,
}

impl ScriptedSession {
    /// Start the next queued turn when `trigger` is its trigger and no turn
    /// is still playing.
    fn start(&mut self, trigger: Trigger) {
        if !self.pending.is_empty() {
            return;
        }
        let mut turns = locked(&self.shared.turns);
        if turns.front().is_some_and(|turn| turn.trigger == trigger)
            && let Some(turn) = turns.pop_front()
        {
            self.pending.extend(turn.steps);
        }
    }
}

impl LiveVoiceSession for ScriptedSession {
    fn send(&mut self, input: UpstreamInput) -> BoxFuture<'_, Result<(), UpstreamError>> {
        Box::pin(async move {
            match input {
                UpstreamInput::Audio(audio) => {
                    locked(&self.shared.inputs).push(Recorded::Audio { bytes: audio.len() });
                    self.start(Trigger::Audio);
                }
                UpstreamInput::AudioEnd => {
                    locked(&self.shared.inputs).push(Recorded::AudioEnd);
                    self.start(Trigger::AudioEnd);
                }
                UpstreamInput::ToolResults(results) => {
                    locked(&self.shared.inputs).push(Recorded::ToolResults(results));
                    self.unanswered_calls = self.unanswered_calls.saturating_sub(1);
                }
            }
            Ok(())
        })
    }

    /// Waits forever while nothing is due, like a quiet model. The wait
    /// holds no event, so dropping it loses nothing.
    fn next_event(&mut self) -> BoxFuture<'_, Option<Result<UpstreamEvent, UpstreamError>>> {
        Box::pin(async move {
            loop {
                if let Some(Step::Wait(wait)) = self.pending.front() {
                    let wait = *wait;
                    let until = *self.wait_until.get_or_insert_with(|| Instant::now() + wait);
                    sleep_until(until).await;
                    self.wait_until = None;
                    self.pending.pop_front();
                    continue;
                }
                let blocked = matches!(self.pending.front(), Some(Step::AwaitToolResults))
                    && self.unanswered_calls > 0;
                if blocked {
                    return std::future::pending().await;
                }
                match self.pending.pop_front() {
                    Some(Step::Event(event)) => {
                        if matches!(event, UpstreamEvent::ToolCalls(_)) {
                            self.unanswered_calls += 1;
                        }
                        return Some(Ok(event));
                    }
                    // A wait is handled before the match.
                    Some(Step::AwaitToolResults | Step::Wait(_)) => {}
                    Some(Step::Fail(error)) => return Some(Err(error)),
                    Some(Step::Close) => return None,
                    None => return std::future::pending().await,
                }
            }
        })
    }
}
