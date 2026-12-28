//! Spoken cost corrections can arrive after a model has called a tool.
//! Never show its interim comparison or keep the interim prices in history.
use super::*;
use crate::desk::tools::port_comparison::Terms;

pub(super) fn changes_state(tool: ToolName) -> bool {
    tool.writes() || tool == ToolName::DraftVoyage
}

pub(super) fn separate_request() -> Value {
    tool_error(
        "separate_request",
        "Check the detour first. Ask separately to prepare a draft.",
    )
}

fn matches_current(card: Option<&DeskArtifact>, terms: &Terms, now: DateTime<Utc>) -> bool {
    let Some(DeskArtifact::PortComparison { comparison, .. }) = card else {
        return false;
    };
    comparison.terms == *terms
        && comparison.as_of <= now
        && [&comparison.planned, &comparison.alternate]
            .into_iter()
            .flatten()
            .all(|offer| now < offer.expires_at)
}

impl<C: ClientChannel> Session<'_, C> {
    pub(super) fn port_request(&self) -> Option<port_chat::Request> {
        let policy = self.desk.port_policy()?;
        if self.mode != VoiceMode::Call
            || self.turn.heard_cut
            || self.turn.interrupted
            || self.turn.opened.is_some_and(|turn| turn.untrusted)
        {
            return None;
        }
        port_chat::resolve(policy, &self.turn.heard, self.port_prompt.as_ref())
    }

    pub(super) fn hold_port_quote(&mut self, mut output: ToolOutput) -> Value {
        if let [DeskArtifact::PortComparison { comparison, .. }] = output.artifacts.as_slice() {
            // The model needs only the line to speak. Keep quotes and
            // assumptions on the checked card, out of future tool context.
            let reply = port_chat::spoken_reply(
                comparison,
                self.turn.prefer_zh(),
                self.port_prompt.as_ref(),
            );
            self.turn.port_quote = output.artifacts.pop();
            return json!({"read_verbatim":reply});
        }
        output.content
    }

    /// Resolve the final utterance independently of the model, even if it
    /// never called the tool. The only card the client receives is the one
    /// saved with the answer, after the attempt successfully commits.
    pub(super) async fn complete_ports(
        &mut self,
    ) -> Result<Option<(GuardedReply, Option<DeskArtifact>)>, Ending> {
        let request = self.port_request();
        let attempted = self
            .turn
            .tool_names
            .iter()
            .any(|n| n == ToolName::ComparePortOffers.as_str());
        if !self.turn.artifacts.is_empty()
            || !self.turn.proposal_ids.is_empty()
            || self.turn.heard_cut
            || self.turn.interrupted
            || (request.is_none() && !attempted)
        {
            self.port_prompt = None;
            return Ok(None);
        }
        let opened = self.open_turn().await?;
        if opened.untrusted || self.desk.port_policy().is_none() {
            self.port_prompt = None;
            return Ok(None);
        }
        let mut card = None;
        let (prompt, reply) = match request {
            Some(port_chat::Request::Ask(prompt, reply)) => (Some(prompt), reply),
            Some(port_chat::Request::Check(terms, zh)) => {
                if !matches_current(self.turn.port_quote.as_ref(), &terms, Utc::now())
                    && self.turn.tool_requests < MAX_TOOL_CALLS_PER_TURN
                {
                    self.turn.tool_requests += 1;
                    // run_tool re-parses the final words. No provider-supplied arguments.
                    self.run_tool(&ToolInvocation {
                        id: String::new(),
                        name: ToolName::ComparePortOffers.as_str().to_owned(),
                        arguments: Value::Null,
                    })
                    .await?;
                }
                let next = port_chat::Prompt::checked(&terms, zh);
                let reply = if matches_current(self.turn.port_quote.as_ref(), &terms, Utc::now())
                    && let Some(value @ DeskArtifact::PortComparison { .. }) =
                        self.turn.port_quote.take()
                {
                    let DeskArtifact::PortComparison { comparison, .. } = &value else {
                        unreachable!()
                    };
                    let reply = port_chat::spoken_reply(comparison, zh, self.port_prompt.as_ref());
                    self.turn.artifacts.push(value.clone());
                    card = Some(value);
                    reply
                } else if zh {
                    "我没能核对两港的最新卖单，请再查一次。".to_owned()
                } else {
                    "I couldn’t refresh both offers. Try asking me to recheck both ports."
                        .to_owned()
                };
                (next, reply)
            }
            None => (None, port_chat::clarify(&self.turn.heard).to_owned()),
        };
        self.port_prompt = prompt;
        // The normal voice client reads the trusted transcript when the
        // generated audio does not exactly match the checked words.
        let replaced = self.turn.structural_unchecked().is_some() || self.turn.said.trim() != reply;
        Ok(Some((
            GuardedReply {
                reply,
                replaced,
                unverified: Vec::new(),
            },
            card,
        )))
    }
}
