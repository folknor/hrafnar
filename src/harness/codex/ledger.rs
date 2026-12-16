//! What one codex invocation spent, from its own span of the rollout.
//!
//! A codex digest's token figures are not this: the one `turn.completed` it
//! trusts carries the thread's running total as exec saw it, and a resume
//! seeds that total from the rollout, so on a resumed session the digest
//! holds every earlier invocation's spend too.
//! Differencing two digests is not a substitute either, since a run that died
//! before `turn.completed` records none.
//!
//! The rollout carries two accounts. Each model response gets a
//! `token_usage_record` (`response_id`, `model`, that response's `usage`);
//! each sampling step gets a `token_count` event whose `total_token_usage` is
//! the running total. The ledger sums the records in the invocation's span
//! (`super::super::span`), one per response id, per model. The running totals
//! reconcile it: the movement from the last total before the span to the
//! last inside it must equal the records' sums counter by counter, or some
//! spend went unrecorded and the ledger is a lower bound.
//!
//! `complete` needs positive evidence, never the absence of a complaint: a
//! known baseline (zero only for a fresh rollout, which hrafnar never forks),
//! a settled turn (`task_complete` in the span), an attempt that was not
//! interrupted or killed, no conflicting record for one response id, and the
//! reconciliation holding on every counter. A span with equal totals at both
//! ends and no records is complete only on that same evidence; a repeated
//! total alone proves nothing.

use std::collections::BTreeMap;

use crate::harness::{ModelUsage, PartialReason, UsageLedger};

/// Codex's token counters, in its own units: `input` includes the cached
/// part, and `cache_write` is inside the non-cached part
/// (`TokenUsage::non_cached_input` is input minus cached).
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct Counters {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
}

impl Counters {
    fn read(value: &serde_json::Value) -> Option<Self> {
        let get = |k: &str| value.get(k).and_then(serde_json::Value::as_u64);
        Some(Self {
            input: get("input_tokens")?,
            cached: get("cached_input_tokens")?,
            // Older codex versions do not report it.
            cache_write: get("cache_write_input_tokens").unwrap_or(0),
            output: get("output_tokens")?,
            reasoning: get("reasoning_output_tokens").unwrap_or(0),
        })
    }

    fn checked_add(&self, other: &Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_add(other.input)?,
            cached: self.cached.checked_add(other.cached)?,
            cache_write: self.cache_write.checked_add(other.cache_write)?,
            output: self.output.checked_add(other.output)?,
            reasoning: self.reasoning.checked_add(other.reasoning)?,
        })
    }

    /// What each counter rose by since `before`, when none went backwards.
    fn since(&self, before: &Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_sub(before.input)?,
            cached: self.cached.checked_sub(before.cached)?,
            cache_write: self.cache_write.checked_sub(before.cache_write)?,
            output: self.output.checked_sub(before.output)?,
            reasoning: self.reasoning.checked_sub(before.reasoning)?,
        })
    }

    fn model_usage(&self) -> ModelUsage {
        let usage = ModelUsage {
            input: self
                .input
                .saturating_sub(self.cached)
                .saturating_sub(self.cache_write),
            cache_read: self.cached,
            cache_write: self.cache_write,
            output: self.output,
            reasoning_output: self.reasoning,
            cost_usd: 0.0,
            // Codex states no cost.
            cost_unknown: true,
            ..ModelUsage::default()
        };
        if usage.total_input().is_some() {
            usage
        } else {
            unreported_model()
        }
    }
}

fn unreported_model() -> ModelUsage {
    ModelUsage {
        usage_unreported: true,
        cost_unknown: true,
        ..ModelUsage::default()
    }
}

/// Each record, `None` for a line that is not JSON: within the invocation's
/// own span that is a record whose spend cannot be counted.
fn records(bytes: &[u8]) -> impl Iterator<Item = Option<serde_json::Value>> + '_ {
    bytes
        .split(|b| *b == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .map(|line| serde_json::from_slice(line).ok())
}

/// The running total a `token_count` event states, if `rec` is one.
fn running_total(rec: &serde_json::Value) -> Option<Counters> {
    let payload = rec.get("payload")?;
    if payload.get("type").and_then(|t| t.as_str()) != Some("token_count") {
        return None;
    }
    Counters::read(payload.get("info")?.get("total_token_usage")?)
}

/// The ledger of the invocation whose own bytes are `own`, after `before`.
/// `fresh` says the rollout began with this invocation; `ended_cleanly` is
/// false when the attempt was interrupted or killed.
pub(crate) fn ledger(before: &[u8], own: &[u8], fresh: bool, ended_cleanly: bool) -> UsageLedger {
    let baseline = if fresh {
        Some(Counters::default())
    } else {
        records(before)
            .flatten()
            .filter_map(|r| running_total(&r))
            .last()
    };
    let mut seen: BTreeMap<String, Counters> = BTreeMap::new();
    let mut by_model: BTreeMap<String, Option<Counters>> = BTreeMap::new();
    let mut reasons = std::collections::BTreeSet::new();
    // Settlement belongs to the last real turn: a turn started after a
    // completed one must complete too. A turn that opens and aborts with no
    // content is codex's shutdown phantom (see `rollout::fold`), which
    // spends nothing, so the turn before it still stands.
    let mut settled = false;
    let mut before_turn = false;
    let mut turn_has_content = false;
    let mut last_total = None;
    for rec in records(own) {
        let Some(rec) = rec else {
            reasons.insert(PartialReason::UnreadableRecord);
            continue;
        };
        if let Some(total) = running_total(&rec) {
            last_total = Some(total);
            continue;
        }
        let payload = rec.get("payload");
        let ptype = payload.and_then(|p| p.get("type")).and_then(|t| t.as_str());
        match ptype {
            Some("task_started" | "turn_started") => {
                before_turn = settled;
                settled = false;
                turn_has_content = false;
                continue;
            }
            // codex closes a failed turn with `task_complete` too, carrying
            // its terminal `error`: a request that failed may have spent
            // without recording it, so only an error-free close settles.
            Some("task_complete") => {
                settled = payload
                    .and_then(|p| p.get("error"))
                    .is_none_or(serde_json::Value::is_null);
                continue;
            }
            // The UI's mirror of the operator's input: a turn that carries
            // one is real, whatever else survived of it.
            Some("item_completed") => {
                turn_has_content = true;
                continue;
            }
            Some("turn_aborted") => {
                if !turn_has_content {
                    settled = before_turn;
                }
                continue;
            }
            // The phantom carries a synthetic developer-role note; that is
            // not content.
            Some("message")
                if payload.and_then(|p| p.get("role")).and_then(|r| r.as_str())
                    == Some("developer") => {}
            Some("user_message" | "message" | "reasoning") => turn_has_content = true,
            Some(pt) if pt.ends_with("_call") || pt.ends_with("_call_output") => {
                turn_has_content = true;
            }
            _ => {}
        }
        if rec.get("type").and_then(|t| t.as_str()) != Some("token_usage_record") {
            continue;
        }
        turn_has_content = true;
        let Some(payload) = payload else {
            reasons.insert(PartialReason::UnreadableRecord);
            continue;
        };
        let id = payload.get("response_id").and_then(|v| v.as_str());
        let usage = payload.get("usage").and_then(Counters::read);
        let (Some(id), Some(usage)) = (id, usage) else {
            // A record this reader cannot read is spend it cannot count.
            reasons.insert(PartialReason::UnreadableRecord);
            continue;
        };
        match seen.get(id) {
            Some(prior) if *prior == usage => continue,
            Some(_) => {
                reasons.insert(PartialReason::ConflictingRecord);
                continue;
            }
            None => {}
        }
        seen.insert(id.to_owned(), usage);
        let model = payload
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("(model not stated)")
            .to_owned();
        let sum = by_model.entry(model).or_insert(Some(Counters::default()));
        *sum = sum.and_then(|sum| sum.checked_add(&usage));
    }
    let recorded = by_model
        .values()
        .try_fold(Counters::default(), |sum, c| sum.checked_add(c.as_ref()?));
    // The end counter must be observed in the span: substituting the
    // baseline would certify a span with no counters as a complete zero.
    // Each prerequisite the comparison lacks is its own reason, so
    // `Unreconciled` means only that both sides existed and differed.
    if baseline.is_none() {
        reasons.insert(PartialReason::NoBaseline);
    }
    if last_total.is_none() {
        reasons.insert(PartialReason::NoEndCounter);
    }
    let movement = baseline.zip(last_total).and_then(|(start, end)| {
        let movement = end.since(&start);
        if movement.is_none() {
            reasons.insert(PartialReason::CounterWentBackwards);
        }
        movement
    });
    if recorded.is_none() {
        reasons.insert(PartialReason::Overflow);
    }
    if let (Some(movement), Some(recorded)) = (movement, recorded)
        && movement != recorded
    {
        reasons.insert(PartialReason::Unreconciled);
    }
    if !settled {
        reasons.insert(PartialReason::UnsettledTurn);
    }
    if !ended_cleanly {
        reasons.insert(PartialReason::NotEndedCleanly);
    }
    let models: BTreeMap<_, _> = by_model
        .into_iter()
        .map(|(model, c)| (model, c.map_or_else(unreported_model, |c| c.model_usage())))
        .collect();
    // Raw counters that summed and reconciled can still fail to convert into
    // a model's published usage (`model_usage` reconstructs total input).
    if models.values().any(|m| m.usage_unreported) {
        reasons.insert(PartialReason::Overflow);
    }
    UsageLedger::new(models, reasons)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, input: u64, cached: u64, output: u64) -> String {
        serde_json::json!({
            "type": "token_usage_record",
            "payload": {
                "response_id": id, "model": "m",
                "usage": {
                    "input_tokens": input, "cached_input_tokens": cached,
                    "cache_write_input_tokens": 0, "output_tokens": output,
                    "reasoning_output_tokens": 0,
                },
            },
        })
        .to_string()
    }

    fn total(input: u64, cached: u64, output: u64) -> String {
        serde_json::json!({
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": {
                "input_tokens": input, "cached_input_tokens": cached,
                "cache_write_input_tokens": 0, "output_tokens": output,
                "reasoning_output_tokens": 0,
            }}},
        })
        .to_string()
    }

    const DONE: &str = r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#;

    fn lines(parts: &[&str]) -> Vec<u8> {
        parts
            .iter()
            .map(|p| format!("{p}\n"))
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn a_resume_counts_only_its_own_responses() {
        let before = lines(&[&record("a", 100, 40, 5), &total(100, 40, 5), DONE]);
        let own = lines(&[
            &record("b", 150, 100, 7),
            &total(250, 140, 12),
            // A duplicate of the same response is skipped.
            &record("b", 150, 100, 7),
            DONE,
        ]);
        let ledger = ledger(&before, &own, false, true);
        assert!(ledger.complete);
        let m = &ledger.models["m"];
        assert_eq!((m.input, m.cache_read, m.output), (50, 100, 7));
        assert_eq!(
            m.total_input(),
            Some(150),
            "total input is codex's input_tokens"
        );
        assert!(m.cost_unknown);
    }

    /// The failed checks, after asserting `complete` agrees with them.
    fn reasons(ledger: UsageLedger) -> Vec<PartialReason> {
        assert_eq!(ledger.complete, ledger.partial_reasons.is_empty());
        ledger.partial_reasons.into_iter().collect()
    }

    #[test]
    fn unrecorded_spend_or_an_unsettled_turn_is_partial() {
        use PartialReason::*;
        let before = lines(&[&total(100, 0, 5)]);
        // The counters moved by more than the records account for.
        let own = lines(&[&record("b", 10, 0, 1), &total(130, 0, 6), DONE]);
        assert_eq!(reasons(ledger(&before, &own, false, true)), [Unreconciled]);
        // Reconciled but never settled.
        let own = lines(&[&record("b", 10, 0, 1), &total(110, 0, 6)]);
        assert_eq!(reasons(ledger(&before, &own, false, true)), [UnsettledTurn]);
        // Reconciled and settled, but interrupted.
        let own = lines(&[&record("b", 10, 0, 1), &total(110, 0, 6), DONE]);
        assert_eq!(
            reasons(ledger(&before, &own, false, false)),
            [NotEndedCleanly]
        );
        assert!(ledger(&before, &own, false, true).complete);
        // No baseline on a resume: a missing prerequisite, not a mismatch.
        assert_eq!(reasons(ledger(b"", &own, false, true)), [NoBaseline]);
        // Both totals missing: each prerequisite is reported.
        let own = lines(&[&record("b", 10, 0, 1), DONE]);
        assert_eq!(
            reasons(ledger(b"", &own, false, true)),
            [NoBaseline, NoEndCounter]
        );
        // A total that went backwards across the span.
        let own = lines(&[&record("b", 10, 0, 1), &total(90, 0, 6), DONE]);
        assert_eq!(
            reasons(ledger(&before, &own, false, true)),
            [CounterWentBackwards]
        );
    }

    #[test]
    fn one_counter_short_and_another_over_does_not_cancel() {
        let own = lines(&[&record("a", 10, 0, 5), &total(11, 0, 4), DONE]);
        assert_eq!(
            reasons(ledger(b"", &own, true, true)),
            [PartialReason::Unreconciled]
        );
    }

    #[test]
    fn a_reconciled_sum_that_cannot_be_published_is_an_overflow() {
        // The raw counters sum and reconcile, but converting them to a
        // model's usage cannot represent total input.
        let usage = serde_json::json!({
            "input_tokens": 0, "cached_input_tokens": u64::MAX,
            "cache_write_input_tokens": 1, "output_tokens": 0,
        });
        let record = serde_json::json!({
            "type": "token_usage_record",
            "payload": {"response_id": "a", "model": "m", "usage": usage},
        })
        .to_string();
        let end = serde_json::json!({
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage}},
        })
        .to_string();
        let ledger = ledger(b"", &lines(&[&record, &end, DONE]), true, true);
        assert!(ledger.models["m"].usage_unreported);
        assert_eq!(reasons(ledger), [PartialReason::Overflow]);
    }

    #[test]
    fn token_overflow_cannot_reconcile_a_ledger() {
        let max = record("a", u64::MAX, 0, 2);
        let extra = record("b", 1, 0, 1);
        let later = record("c", 1, 0, 1);
        let wrapped = total(1, 0, 4);
        let own = lines(&[&max, &extra, &later, &wrapped, DONE]);
        let overflow = ledger(b"", &own, true, true);
        assert!(!overflow.complete);
        let m = &overflow.models["m"];
        assert!(m.usage_unreported);
        assert_eq!(m.total_input(), None);
        assert_eq!(m.output, 0);

        let other = extra.replace(r#""model":"m""#, r#""model":"other""#);
        let own = lines(&[&max, &other, &total(0, 0, 3), DONE]);
        let overflow = ledger(b"", &own, true, true);
        assert!(!overflow.complete);
        assert_eq!(overflow.models["m"].total_input(), Some(u64::MAX));
        assert_eq!(overflow.models["other"].total_input(), Some(1));
    }

    #[test]
    fn a_conflicting_record_for_one_response_is_partial() {
        let own = lines(&[
            &record("a", 10, 0, 5),
            &record("a", 12, 0, 5),
            &total(10, 0, 5),
            DONE,
        ]);
        assert_eq!(
            reasons(ledger(b"", &own, true, true)),
            [PartialReason::ConflictingRecord]
        );
    }

    #[test]
    fn a_zero_ledger_needs_an_observed_end_counter() {
        let observed = ledger(b"", &lines(&[&total(0, 0, 0), DONE]), true, true);
        assert!(observed.complete);
        assert!(observed.models.is_empty());
        assert_eq!(
            reasons(ledger(b"", &lines(&[DONE]), true, true)),
            [PartialReason::NoEndCounter],
            "no counter in the span proves nothing"
        );
    }

    const STARTED: &str = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;

    #[test]
    fn settlement_belongs_to_the_last_real_turn() {
        let first = [STARTED, &record("a", 10, 0, 1), &total(10, 0, 1), DONE];
        // A second real turn that never completed.
        let mut unsettled = first.to_vec();
        unsettled.extend([
            STARTED,
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"next"}}"#,
        ]);
        assert!(!ledger(b"", &lines(&unsettled), true, true).complete);
        // codex's shutdown phantom: opens, carries a developer note, aborts.
        let mut phantom = first.to_vec();
        phantom.extend([
            STARTED,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer"}}"#,
            r#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#,
        ]);
        assert!(ledger(b"", &lines(&phantom), true, true).complete);
    }

    #[test]
    fn a_failed_turn_or_an_aborted_real_turn_is_not_settled() {
        let failed = lines(&[
            &total(0, 0, 0),
            r#"{"type":"event_msg","payload":{"type":"task_complete","error":{"message":"boom"}}}"#,
        ]);
        assert!(!ledger(b"", &failed, true, true).complete);
        let aborted = lines(&[
            &record("a", 10, 0, 1),
            &total(10, 0, 1),
            DONE,
            STARTED,
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage"}}}"#,
            r#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#,
        ]);
        assert!(!ledger(b"", &aborted, true, true).complete);
    }

    #[test]
    fn a_malformed_line_in_the_span_is_partial() {
        let own = lines(&[&record("a", 10, 0, 1), "{not json", &total(10, 0, 1), DONE]);
        assert_eq!(
            reasons(ledger(b"", &own, true, true)),
            [PartialReason::UnreadableRecord]
        );
    }
}
