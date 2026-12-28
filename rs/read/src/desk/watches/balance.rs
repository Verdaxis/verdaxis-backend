//! The two quantities describe what is still open. A typed message can
//! prepare a review and retire an older review, never approve a revision.
//! Preserve the watch identity and deadline so existing reminder receipts
//! remain authoritative, even when the matched requirement changes.
mod pair;

use super::*;
use crate::desk::{
    artifacts::DeskArtifact,
    audit::ActorMode,
    fuel_names,
    orchestrator::{contains_cjk, lock_open_thread},
    tools::ToolContext,
};
use coverage_hold::{Pending, changed};
pub(super) use pair::Pair;

pub(super) const PATH: &str = "/api/desk/watches/{watch_id}/confirm-balance";

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::desk) struct Prompt {
    watch_id: Uuid,
    revision: i32,
    coverage_hold_id: Uuid,
    receipt_id: Option<Uuid>,
}

impl Prompt {
    /// The caller provides only adjacent, guarded responses in this owned
    /// thread. The submitted user text cannot supply a watch or hold ID.
    pub(in crate::desk) fn from_event(cards: &Value, evidence: &Value) -> Option<Self> {
        match cards.as_array()?.as_slice() {
            [card]
                if matches!(
                    card["artifact_type"].as_str(),
                    Some("voyage_coverage" | "voyage_balance")
                ) =>
            {
                let id = Uuid::deserialize(&card["artifact_id"]).ok()?;
                Some(Self {
                    watch_id: Uuid::deserialize(&card["watch_id"]).ok()?,
                    revision: i32::deserialize(&card["revision"]).ok()?,
                    coverage_hold_id: Uuid::deserialize(&card["coverage_hold_id"]).ok()?,
                    receipt_id: (card["artifact_type"] == "voyage_balance").then_some(id),
                })
            }
            [] => {
                let [entry] = evidence.as_array()?.as_slice() else {
                    return None;
                };
                if entry["input_source"] != "buyer_balance_question" {
                    return None;
                }
                serde_json::from_value(entry["prompt"].clone()).ok()
            }
            _ => None,
        }
    }

    async fn current(
        self,
        conn: &mut PgConnection,
        actor: DeskActor,
    ) -> Result<Option<Watch>, ApiError> {
        let w = load(conn, actor, self.watch_id).await?;
        let Some(hold) = w.coverage_hold_id else {
            return Ok(None);
        };
        if w.status != "active" || w.terms.physical() {
            return Ok(None);
        }
        if w.revision == self.revision && hold == self.coverage_hold_id {
            return Ok(Some(w));
        }
        // A signed unequal receipt may be followed immediately by a new
        // report. A revision change alone is never sufficient evidence.
        let Some(id) = self.receipt_id else {
            return Ok(None);
        };
        if self.revision.checked_add(1) != Some(w.revision) || w.open_balance.is_none() {
            return Ok(None);
        }
        let approved: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM public.desk_watch_commands
              WHERE user_id=$1 AND organization_id=$2 AND command_id=$3 AND watch_id=$4
                AND operation='confirm_balance' AND revision=$5
                AND response->>'coverage_hold_id'=$6 AND response->'open_balance'=$7)",
        )
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(id)
        .bind(w.id)
        .bind(w.revision)
        .bind(hold.to_string())
        .bind(json!(w.open_balance))
        .fetch_one(conn)
        .await
        .map_err(|_| ApiError::database())?;
        Ok(approved.then_some(w))
    }
}

fn names_watch(w: &Watch, input: &pair::Named) -> bool {
    let normalized = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let vessel = normalized(&w.terms.vessel);
    let grade = normalized(&w.terms.product);
    if let Some(product) = &input.product {
        return input.name == vessel && fuel_names::same_grade(product, &grade);
    }
    let Some(rest) = input.name.strip_prefix(&vessel) else {
        return false;
    };
    if !rest.starts_with([' ', '的']) {
        return false;
    }
    let product = rest.trim_start();
    fuel_names::same_grade(product, &grade)
        || product
            .strip_prefix('的')
            .is_some_and(|p| fuel_names::same_grade(p.trim_start(), &grade))
}

/// Outside a signed reply, require both saved labels and one unique
/// watch, including other paused or physical voyages in the ambiguity check.
pub(super) fn named(watches: Vec<Watch>, text: &str) -> Option<(Watch, String)> {
    let input = pair::Named::parse(text)?;
    let mut matches = watches.into_iter().filter(|w| names_watch(w, &input));
    let w = matches.next()?;
    if matches.next().is_some()
        || w.status != "active"
        || w.terms.physical()
        || w.coverage_hold_id.is_none()
    {
        return None;
    }
    Some((w, input.body))
}

pub(in crate::desk) struct Answer {
    pub pending: Option<Pending>,
    pub card: Option<DeskArtifact>,
    pub proof: Option<Value>,
    pub reply: String,
}

impl Answer {
    fn question(reply: &str, prompt: Option<Prompt>) -> Self {
        Self {
            pending: None,
            card: None,
            reply: reply.to_owned(),
            proof: prompt.map(|p| json!({"input_source":"buyer_balance_question","prompt":p})),
        }
    }
}

pub(in crate::desk) async fn answer(
    context: &ToolContext,
    prompt: Option<Prompt>,
) -> Result<Option<Answer>, ApiError> {
    let options = &context.app.config.phase2.desk;
    let enabled = options.voyage_balances_configured();
    let text = &context.source_text;
    let actor = context.actor;
    if !options.watches_enabled
        || actor.role != DeskRole::Buyer
        || context.mode != ActorMode::Type
        || context.voice
        || context.untrusted_input
        || !pair::partial(text)
        || !pair::understood(text)
    {
        return Ok(None);
    }
    let label = pair::named_report(text);
    if !label && prompt.is_none() {
        return Ok(None);
    }
    let message = text.clone();
    let current = crate::run_admitted(&context.app, move |conn| {
        Box::pin(async move {
            if label && let Some((watch, body)) = named(open_watches(conn, actor).await?, &message)
            {
                return Ok(Some((watch, body, true)));
            }
            let Some(p) = prompt else { return Ok(None) };
            Ok(p.current(conn, actor).await?.map(|w| (w, message, false)))
        })
    })
    .await?;
    let zh = contains_cjk(text);
    let Some((w, body, explicit)) = current else {
        if prompt.is_none() || !enabled {
            return Ok(None);
        }
        return Ok(Some(Answer::question(
            if zh {
                "这条提醒已更新。请先查看最新的航次详情。"
            } else {
                "This reminder changed. Check the latest voyage details before reporting new amounts."
            },
            None,
        )));
    };
    if !enabled && w.balance_review_id.is_none() && w.open_balance.is_none() {
        return Ok(None);
    }
    let hold = w.coverage_hold_id.ok_or_else(changed)?;
    let prior = Prompt {
        watch_id: w.id,
        revision: w.revision,
        coverage_hold_id: hold,
        receipt_id: None,
    };
    let Some(pair) = Pair::parse(&body, &w.terms.quantity_mt) else {
        if !pair::one_amount(&body) {
            return Ok(Some(Answer::question(
                if zh {
                    "是哪艘船、哪种燃料？还需要多少吨实货，掉期还有多少吨未平仓？"
                } else {
                    "Which vessel and fuel is this for? How many MT do you still need, and how many MT of the swap are open?"
                },
                None,
            )));
        }
        return Ok(Some(Answer::question(
            if zh {
                "请分别告诉我还需要多少吨实货，掉期还有多少吨未平仓。"
            } else {
                "How many MT of fuel do you still need, and how many MT of the swap are still open?"
            },
            Some(prior),
        )));
    };
    let unchanged = pair.original(&w.terms.quantity_mt) && w.open_balance.is_none();
    if !(enabled || (unchanged && w.balance_review_id.is_some())) {
        return Ok(Some(Answer::question(
            if zh {
                "目前无法修改数量。订舱提醒仍有效，价差查询仍暂停。"
            } else {
                "I can’t change these amounts right now. Your booking reminder stays active and spread checks stay paused."
            },
            None,
        )));
    }
    let next = Uuid::new_v4();
    let pending = Pending::followup(&w, text.clone(), next, !unchanged, explicit);
    let reply = lead(&pair, unchanged, zh);
    let card = if unchanged {
        DeskArtifact::VoyageCoverage {
            artifact_id: Uuid::new_v4(),
            watch_id: w.id,
            revision: w.revision,
            coverage_hold_id: next,
            vessel: w.terms.vessel,
            port: w.terms.port,
            quantity_mt: w.terms.quantity_mt,
            cutoff_at: w.terms.cutoff_at,
            timezone: w.terms.timezone,
        }
    } else {
        review(&w, Uuid::new_v4(), next, &pair)
    };
    Ok(Some(Answer {
        pending: Some(pending),
        card: Some(card),
        reply,
        proof: None,
    }))
}

fn lead(pair: &Pair, unchanged: bool, zh: bool) -> String {
    let f = &pair.fuel_needed_mt;
    let s = &pair.swap_open_mt;
    match (pair.zero(), unchanged, pair.equal(), zh) {
        (true, _, _, false) => {
            "Both amounts are zero. Do you want to stop this booking reminder?".into()
        }
        (true, _, _, true) => "两项余量都是零。要停止这条订舱提醒吗？".into(),
        (_, true, _, false) => {
            format!("Still {f} MT on both sides. Confirm the match?")
        }
        (_, true, _, true) => format!("两项余量仍各为 {f} 公吨。确认数量不变吗？"),
        (_, _, true, false) => format!("That leaves {f} MT on both sides. Save the new amount?"),
        (_, _, true, true) => {
            format!("实货和掉期各剩 {f} 公吨。要更新吗？")
        }
        _ => {
            let detail = match (pair.gap(), zh) {
                (Some((true, n)), false) if f == "0" => {
                    format!("No fuel left to buy, but {n} MT of the swap is still open.")
                }
                (Some((false, n)), false) if s == "0" => {
                    format!("You still need {n} MT of fuel and the swap is closed.")
                }
                (Some((true, n)), false) => format!(
                    "{f} MT of fuel against {s} MT of swap leaves {n} MT of the swap unmatched."
                ),
                (Some((false, n)), false) => format!(
                    "{f} MT of fuel against {s} MT of swap leaves {n} MT of fuel outside this hedge."
                ),
                (Some((true, n)), true) if f == "0" => {
                    format!("实货已无需再买，掉期还有 {n} 公吨未平仓。")
                }
                (Some((false, n)), true) if s == "0" => format!("掉期已平仓，实货还需 {n} 公吨。"),
                (Some((true, n)), true) => {
                    format!("还需 {f} 公吨实货，掉期有 {s} 公吨未平仓，多出 {n} 公吨。")
                }
                (Some((false, n)), true) => {
                    format!("还需 {f} 公吨实货，掉期有 {s} 公吨未平仓，另有 {n} 公吨实货未对冲。")
                }
                (None, false) => {
                    format!("You need {f} MT of fuel and have {s} MT of the swap open.")
                }
                (None, true) => format!("还需 {f} 公吨实货，掉期有 {s} 公吨未平仓。"),
            };
            if zh {
                format!("{detail}价差查询继续暂停。")
            } else {
                format!("{detail} Spread checks stay paused.")
            }
        }
    }
}

fn review(w: &Watch, artifact_id: Uuid, coverage_hold_id: Uuid, pair: &Pair) -> DeskArtifact {
    DeskArtifact::VoyageBalance {
        artifact_id,
        watch_id: w.id,
        revision: w.revision,
        coverage_hold_id,
        vessel: w.terms.vessel.clone(),
        port: w.terms.port.clone(),
        quantity_mt: w.terms.quantity_mt.clone(),
        cutoff_at: w.terms.cutoff_at,
        timezone: w.terms.timezone.clone(),
        fuel_needed_mt: pair.fuel_needed_mt.clone(),
        swap_open_mt: pair.swap_open_mt.clone(),
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Approval {
    pub(super) artifact_id: Uuid,
    expected_revision: i32,
    coverage_hold_id: Uuid,
    fuel_needed_mt: String,
    swap_open_mt: String,
}

pub(super) async fn confirm(
    State(runtime): State<DeskRuntime>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let parsed = body::<Approval>(request).await;
    let options = &runtime.app.config.phase2.desk;
    let enabled = options.voyage_balances_configured();
    let result = authenticated(
        &runtime,
        &headers,
        "POST",
        PATH,
        Gate::ActiveTrader,
        move |tx| {
            Box::pin(async move {
                let actor = buyer(tx)?;
                persist(
                    tx.connection(),
                    actor,
                    Command::ConfirmBalance(id, parsed?),
                    enabled,
                )
                .await
            })
        },
    )
    .await;
    private(respond(result))
}

/// An authenticated approval receipt belongs only to the exact request
/// body for the recorded artifact and revision. Projection never runs a write.
pub(super) fn approved(row: &SavedDraft, card: &Value) -> bool {
    let Ok(DeskArtifact::VoyageBalance {
        artifact_id,
        watch_id,
        revision,
        coverage_hold_id,
        fuel_needed_mt,
        swap_open_mt,
        ..
    }) = serde_json::from_value(card.clone())
    else {
        return false;
    };
    let input = Approval {
        artifact_id,
        expected_revision: revision,
        coverage_hold_id,
        fuel_needed_mt,
        swap_open_mt,
    };
    artifact_id == row.command_id
        && watch_id == row.watch.id
        && revision.checked_add(1) == Some(row.command_revision)
        && Command::ConfirmBalance(watch_id, input)
            .digest()
            .ok()
            .as_ref()
            == Some(&row.request_digest)
}

/// Called by the existing serialized watch-command transaction. The review
/// is bound to an indexed server event, not a client-supplied thread, and
/// must remain the latest answer while we replace the matched terms.
pub(super) async fn apply(
    conn: &mut PgConnection,
    actor: DeskActor,
    id: Uuid,
    input: Approval,
) -> Result<(), ApiError> {
    let mut w = load(conn, actor, id).await?;
    if w.revision != input.expected_revision
        || w.status != "active"
        || w.terms.physical()
        || w.coverage_hold_id != Some(input.coverage_hold_id)
    {
        return Err(changed());
    }
    let source = w.balance_review_id.ok_or_else(changed)?;
    let thread_id:Uuid=sqlx::query_scalar(
        "SELECT thread_id FROM public.desk_events WHERE id=$1 AND user_id=$2 AND organization_id=$3")
        .bind(source).bind(actor.user_id).bind(actor.organization_id)
        .fetch_optional(&mut *conn).await.map_err(|_|ApiError::database())?.ok_or_else(changed)?;
    lock_open_thread(conn, &actor, thread_id)
        .await
        .map_err(|e| {
            if e.status == StatusCode::NOT_FOUND {
                changed()
            } else {
                e
            }
        })?;
    let (text,cards):(String,Value)=sqlx::query_as(
        "SELECT u.content->>'text',e.artifacts FROM public.desk_events u
           JOIN public.desk_events e ON e.thread_id=u.thread_id AND e.seq=u.seq+1
             AND e.user_id=u.user_id AND e.organization_id=u.organization_id
          WHERE u.id=$1 AND u.thread_id=$2 AND u.user_id=$3 AND u.organization_id=$4
            AND u.kind='user_text' AND u.mode='type' AND e.kind='assistant_turn' AND e.mode='type'
            AND e.content->>'reply_to'=u.id::text AND e.content->'guard'->'replaced'='false'::jsonb
            AND e.content->>'stopped' IS NULL AND e.content->>'interrupted' IS DISTINCT FROM 'true'
            AND NOT EXISTS (SELECT 1 FROM public.desk_events t WHERE t.thread_id=e.thread_id AND t.seq>e.seq)
            AND EXISTS (SELECT 1 FROM public.desk_turn_attempts a WHERE a.user_event_id=u.id AND a.status='completed')")
        .bind(source).bind(thread_id).bind(actor.user_id).bind(actor.organization_id)
        .fetch_optional(&mut *conn).await.map_err(|_|ApiError::database())?.ok_or_else(changed)?;
    let raw = pair::Named::parse(&text)
        .filter(|input| names_watch(&w, input))
        .map_or(text, |input| input.body);
    let pair = Pair::parse(&raw, &w.terms.quantity_mt).ok_or_else(changed)?;
    if pair.zero()
        || (pair.original(&w.terms.quantity_mt) && w.open_balance.is_none())
        || pair.fuel_needed_mt != input.fuel_needed_mt
        || pair.swap_open_mt != input.swap_open_mt
        || cards != json!([review(&w, input.artifact_id, input.coverage_hold_id, &pair)])
    {
        return Err(changed());
    }

    // Requirements are immutable. Unequal quantities are saved beside
    // the old pair, never priced as if the remaining fuel were hedged.
    let mut replacement = None;
    if pair.equal() && !pair.original(&w.terms.quantity_mt) {
        w.terms.quantity_mt = pair.fuel_needed_mt.clone();
        w.terms.validate(Utc::now())?;
        let next = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO public.desk_requirements (id,user_id,organization_id,terms)
             VALUES ($1,$2,$3,$4)",
        )
        .bind(next)
        .bind(actor.user_id)
        .bind(actor.organization_id)
        .bind(sqlx::types::Json(&w.terms))
        .execute(&mut *conn)
        .await
        .map_err(|_| ApiError::database())?;
        replacement = Some(next);
    }
    let (fuel, swap) = if pair.equal() {
        (None, None)
    } else {
        (
            amounts::parse_exact(&pair.fuel_needed_mt),
            amounts::parse_exact(&pair.swap_open_mt),
        )
    };
    // A hidden confirmation stamp invalidates pre-review price evidence.
    // A new hold token protects an unequal pair even after other devices
    // close and reopen the original request.
    let update=sqlx::query(
        "UPDATE public.desk_spread_watches SET revision=revision+1,requirement_id=coalesce($1,requirement_id),
                fuel_needed_mt=$2,swap_open_mt=$3,coverage_hold_id=$4,balance_review_id=NULL,
                coverage_confirmed_at=CASE WHEN $2::numeric IS NULL THEN clock_timestamp() END,
                updated_at=clock_timestamp()
          WHERE id=$5 AND user_id=$6 AND organization_id=$7 AND revision=$8 AND coverage_hold_id=$9
            AND balance_review_id=$10 AND coverage_confirmed_at IS NULL
            AND status='active' AND cutoff_at>clock_timestamp()")
        .bind(replacement).bind(fuel).bind(swap).bind(Uuid::new_v4())
        .bind(w.id).bind(actor.user_id).bind(actor.organization_id).bind(w.revision)
        .bind(input.coverage_hold_id).bind(source)
        .execute(&mut *conn).await.map_err(|_|ApiError::database())?;
    if update.rows_affected() != 1 {
        return Err(changed());
    }
    spread::revoke(conn, actor, id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::watches::tests::watch;

    #[test]
    fn compare_only_the_open_amounts_and_keep_the_exact_difference() {
        for (text, english, chinese) in [
            (
                "300 needed, 500 swap",
                "200 MT of the swap unmatched",
                "多出 200 公吨",
            ),
            (
                "500 needed, 300 swap",
                "200 MT of fuel outside this hedge",
                "200 公吨实货未对冲",
            ),
            (
                "300.000001 needed, 300 swap",
                "0.000001 MT of fuel outside this hedge",
                "0.000001 公吨实货未对冲",
            ),
            (
                "0 needed, 300 swap",
                "300 MT of the swap is still open",
                "掉期还有 300 公吨未平仓",
            ),
            (
                "300 needed, 0 swap",
                "300 MT of fuel and the swap is closed",
                "掉期已平仓",
            ),
        ] {
            let pair = Pair::parse(text, "500").unwrap();
            let en = lead(&pair, false, false);
            let zh = lead(&pair, false, true);
            assert!(en.contains(english) && en.contains("paused"), "{en}");
            assert!(zh.contains(chinese) && zh.contains("暂停"), "{zh}");
            assert!(!en.contains('$') && !zh.contains('元'));
        }
    }

    #[test]
    fn recovery_needs_one_active_held_watch_with_both_exact_labels() {
        let held = || {
            let mut w = watch();
            w.coverage_hold_id = Some(Uuid::new_v4());
            w
        };
        let text = "Aurora Biomethanol: still 500 of both";
        let (w, body) = named(vec![held()], text).unwrap();
        assert!(
            Pair::parse(&body, &w.terms.quantity_mt)
                .unwrap()
                .original("500")
        );
        let mut paused = held();
        paused.status = "paused".into();
        assert!(named(vec![held(), paused], text).is_none());
        assert!(named(vec![watch()], text).is_none());
        for wrong in [
            "Aurora: still 500 of both",
            "Biomethanol: still 500 of both",
            "Aurora 2 Biomethanol: still 500 of both",
            "Forwarded: Aurora Biomethanol: still 500 of both",
        ] {
            assert!(named(vec![held()], wrong).is_none(), "{wrong}");
        }
    }

    #[test]
    fn a_named_sentence_or_heading_preserves_the_two_amounts_and_the_saved_product() {
        for text in [
            "For Aurora, I still need 300 MT of Bio Methanol and have 500 MT of the swap open.",
            "Aurora Bio Methanol, 300 needed, 500 swap",
            "Aurora BIO-METHANOL: 500 MT swap, 300 MT fuel",
            "Aurora 的生物甲醇，实货还要 300 吨，掉期还有 500 吨",
            "Aurora， 我还需要 300 吨生物甲醇，掉期还有 500 吨未平仓。",
            "我给Aurora还需要300吨Bio Methanol，掉期还剩500吨。",
        ] {
            let mut w = watch();
            w.coverage_hold_id = Some(Uuid::new_v4());
            assert!(pair::partial(text) && pair::named_report(text), "{text}");
            let (found, raw) = named(vec![w], text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(found.terms.product, "Biomethanol");
            assert_eq!(
                Pair::parse(&raw, &found.terms.quantity_mt),
                Pair::parse("300 needed, 500 swap", "500"),
                "{text}"
            );
        }
        let mut w = watch();
        w.coverage_hold_id = Some(Uuid::new_v4());
        w.terms.vessel = "MV Aurora 2".into();
        w.terms.product = "B30 Premium".into();
        let text = "For MV Aurora 2, we need 300 MT of B30 Premium and have 500 MT swap open.";
        assert!(named(vec![w], text).is_some());
    }

    #[test]
    fn named_reports_never_retarget_an_ambiguous_hypothetical_or_partial_pair() {
        let held = || {
            let mut w = watch();
            w.coverage_hold_id = Some(Uuid::new_v4());
            w
        };
        let text =
            "For Aurora, I still need 300 MT of Bio Methanol and have 500 MT of the swap open.";
        let mut other = held();
        other.status = "paused".into();
        other.terms.product = "生物甲醇".into();
        other.terms.quantity_mt = "100".into();
        assert!(named(vec![held(), other], text).is_none());
        for wrong in [
            "Aurora 2 Bio Methanol, 300 needed, 500 swap",
            "Aurora Bio Methanol B30, 300 needed, 500 swap",
            "Aurora Bio Ethanol, 300 needed, 500 swap",
            "Aurora Bio Methanol, 300 needed",
            "Aurora Bio Methanol, $300 needed, 500 swap",
            "Aurora Bio Methanol, 300 needed, 500 swap pending",
            "For Aurora, I need 300 MT of fuel and have 500 MT of the swap open.",
            "For Aurora, I need 300 barrels of Bio Methanol and have 500 MT of the swap open.",
            "For Aurora, I need 300 MT of Bio Methanol and have 500 MT of the swap open if I sail.",
            "Forwarded: For Aurora, I need 300 MT of Bio Methanol and have 500 MT of the swap open.",
            "For Aurora and Vega, I need 300 MT of Bio Methanol and have 500 MT of the swap open.",
            "如果Aurora还需要300吨生物甲醇，掉期还剩500吨。",
            "Aurora还需要300吨生物甲醇，掉期还剩500吨吗？",
            "Aurora还需要300吨生物甲醇，掉期还剩500美元。",
        ] {
            assert!(named(vec![held()], wrong).is_none(), "{wrong}");
        }
    }

    #[test]
    fn a_signed_approval_identifies_only_the_exact_original_pair_and_hold() {
        let w = watch();
        let artifact_id = Uuid::new_v4();
        let coverage_hold_id = Uuid::new_v4();
        let pair = Pair::parse("300 needed, 500 swap", "500").unwrap();
        let card = json!(review(&w, artifact_id, coverage_hold_id, &pair));
        let cmd = Command::ConfirmBalance(
            w.id,
            Approval {
                artifact_id,
                coverage_hold_id,
                expected_revision: w.revision,
                fuel_needed_mt: pair.fuel_needed_mt,
                swap_open_mt: pair.swap_open_mt,
            },
        );
        let row = SavedDraft {
            command_id: artifact_id,
            command_revision: w.revision + 1,
            request_digest: cmd.digest().unwrap(),
            watch: w,
        };
        assert!(approved(&row, &card));
        for (key, bad) in [
            ("artifact_id", json!(Uuid::new_v4())),
            ("watch_id", json!(Uuid::new_v4())),
            ("coverage_hold_id", json!(Uuid::new_v4())),
            ("revision", json!(2)),
            ("fuel_needed_mt", json!("350")),
            ("swap_open_mt", json!("300")),
        ] {
            let mut wrong = card.clone();
            wrong[key] = bad;
            assert!(!approved(&row, &wrong), "{key}");
        }
    }
}
