//! A quick answer names the specific request and card it answers. A label
//! alone can fit several offers. Only the small, verified reference survives
//! in the event log. Model messages use local numbers within this read.
use super::*;

impl ClarificationGuard {
    /// A card may have one live or completed answer. Different options
    /// have different client IDs, so ordinary replay protection is not
    /// enough. The caller holds the same lock used to complete the turn.
    /// Every admitted answer had its question inside the history window.
    /// Search forward from that question so even a much later retry can
    /// find the winning answer without reading the rest of the thread.
    /// Before admitting a replacement, retire any expired alternatives.
    pub(super) async fn claimed_elsewhere(
        &self,
        conn: &mut PgConnection,
        actor: &DeskActor,
        thread_id: Uuid,
        event_id: Uuid,
    ) -> Result<bool, ApiError> {
        let alternatives: Vec<(Uuid, bool)> = sqlx::query_as(
            "WITH following AS (SELECT id, content FROM public.desk_events \
             WHERE thread_id = $1 AND user_id = $2 AND organization_id = $3 \
             AND seq > (SELECT seq FROM public.desk_events WHERE id = $4 AND thread_id = $1) \
             AND kind IN ('user_text', 'user_voice', 'user_forwarded', 'assistant_turn') \
             ORDER BY seq LIMIT $5) \
             SELECT e.id, a.status = 'completed' OR a.lease_expires_at > clock_timestamp() \
             FROM following e \
             JOIN public.desk_turn_attempts a ON a.user_event_id = e.id \
             WHERE e.id <> $6 AND e.content->'clarification' @> $7::jsonb \
             AND a.status IN ('completed', 'running')",
        )
        .bind(thread_id)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(self.event_id)
        .bind(HISTORY_EVENTS)
        .bind(event_id)
        .bind(json!({"event_id":self.event_id,"artifact_id":self.artifact_id}))
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
        if alternatives.iter().any(|(_, claimed)| *claimed) {
            return Ok(true);
        }
        // Only expired running attempts remain. All guarded answers are
        // typed. Recheck the lease and withdraw any unpublished proposals
        // in the same transaction as the replacement's claim.
        for (other, _) in alternatives {
            release_stale_attempts(conn, actor, thread_id, other, ActorMode::Type).await?;
        }
        Ok(false)
    }

    pub(super) fn question<'a>(&self, cards: &'a Value, label: &str) -> Option<&'a str> {
        let id = self.artifact_id.to_string();
        let mut matches = cards
            .as_array()?
            .iter()
            .filter(|card| card["artifact_id"] == id);
        let card = matches.next()?;
        let question = card["question"].as_str()?;
        (matches.next().is_none()
            && card["artifact_type"] == "clarification"
            && card["options"]
                .as_array()?
                .get(self.option_index)?
                .as_str()?
                == label
            && is_bounded_text_allowing_lines(question, MAX_TEXT_CHARS))
        .then_some(question)
    }

    fn resolve<'a>(
        &self,
        earlier: &'a [HistoryEvent],
        label: &str,
    ) -> Option<(usize, &'a str, bool)> {
        let index = earlier
            .iter()
            .position(|e| e.id == self.event_id && e.kind == "assistant_turn")?;
        let card = &earlier[index];
        let question = self.question(&card.shown_cards, label)?;
        let parent = Uuid::parse_str(card.content["reply_to"].as_str()?).ok()?;
        let source = earlier[..index]
            .iter()
            .position(|e| e.id == parent && TurnMode::from_event_kind(&e.kind).is_some())?;
        let ambiguous = card
            .shown_cards
            .as_array()?
            .iter()
            .filter(|item| item["artifact_type"] == "clarification" && item["question"] == question)
            .flat_map(|item| item["options"].as_array().into_iter().flatten())
            .filter(|option| *option == label)
            .nth(1)
            .is_some();
        Some((source, question, ambiguous))
    }
}

#[derive(Default)]
pub(super) struct Selections {
    pub(super) current: Option<Value>,
    for_verifier: Option<Value>,
    earlier: Vec<Value>,
}

impl Selections {
    pub(super) fn any(&self) -> bool {
        self.current.is_some() || !self.earlier.is_empty()
    }

    // The verifier sees separate lists of quotes, texts and evidence. It
    // cannot interpret a position from the chat model's message sequence.
    pub(super) fn add_to_verifier(self, context: &mut Value) {
        if let Some(choice) = self.for_verifier {
            context["card_selection"] = choice;
        }
        if !self.earlier.is_empty() {
            context["earlier_card_selections"] = Value::Array(self.earlier);
        }
    }
}

// Preserve each speaker, the final voice transcript and existing quote
// boundaries. No question, option or copied user terms enter a system prompt.
pub(super) fn conversation(
    events: &[HistoryEvent],
    current: Option<(ClarificationGuard, String)>,
) -> (Vec<ChatMessage>, Selections) {
    let final_speech = final_speech(events);
    let mut linked = vec![false; events.len()];
    let mut answer = |earlier: &[HistoryEvent], guard: ClarificationGuard, text: &str| {
        let mut data = json!({"selected_option": text});
        // Older selections may lose either side of the pair at the history
        // boundary. Keep them identified as choices without inferring a link.
        let Some((source, question, ambiguous)) = guard.resolve(earlier, text) else {
            return (data.clone(), data);
        };
        linked[source] = true;
        data["question"] = json!(question);
        if ambiguous {
            data["ambiguous"] = json!(true);
        }
        let mut verifier = data.clone();
        if let Some(text) = trusted_text(&earlier[source], &final_speech) {
            verifier["source_user_text"] = json!(text);
        }
        data["request"] = json!(source + 1);
        (data, verifier)
    };
    let mut selections = Selections::default();
    if let Some((guard, text)) = current {
        let (chat, verifier) = answer(events, guard, &text);
        selections.current = Some(chat);
        selections.for_verifier = Some(verifier);
    }
    let mut history = Vec::with_capacity(events.len());
    let mut positions = Vec::with_capacity(events.len());
    for (index, (event, limit)) in history_with_limits(events).enumerate() {
        // A failed choice can be superseded. Keep its history slot for
        // numbering, without telling either model it was accepted. If a
        // saved answer existed before this turn, its reply must also fall
        // inside the same contiguous window after the user event.
        if event.kind == "user_text" && event.content.get("clarification").is_some() {
            let id = event.id.to_string();
            if !events[index + 1..]
                .iter()
                .any(|next| next.kind == "assistant_turn" && next.content["reply_to"] == id)
            {
                positions.push(None);
                continue;
            }
        }
        let mut messages = history_event_messages(event, &final_speech, limit);
        if event.kind == "user_text"
            && let Some(reference) = event.content.get("clarification")
            && let Ok(guard) = ClarificationGuard::deserialize(reference)
            && let Some(ChatMessage::User(text)) = messages.first_mut()
        {
            let (chat, verifier) = answer(&events[..index], guard, text);
            *text = chat.to_string();
            selections.earlier.push(verifier);
        }
        positions.push((!messages.is_empty()).then_some(history.len()));
        history.extend(messages);
    }
    for (index, referenced) in linked.into_iter().enumerate() {
        if referenced
            && let Some(position) = positions[index]
            && let ChatMessage::User(text) = &mut history[position]
        {
            text.insert_str(0, &format!("[Request {}]\n", index + 1));
        }
    }
    (history, selections)
}
