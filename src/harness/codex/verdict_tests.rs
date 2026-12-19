use super::*;
use crate::codex_fixtures as fx;

const QUOTA: &str = "You\u{2019}ve hit your usage limit. Visit https://chatgpt.com/settings/usage \
to purchase more credits or try again at Dec 10th, 2026 8:49 AM.";

fn span(lines: &[String]) -> Vec<u8> {
    let mut out = String::new();
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out.into_bytes()
}

#[test]
fn the_missing_login_line_is_auth_with_or_without_a_backtrace() {
    for stderr in [
        format!("{NOT_LOGGED_IN}\n"),
        format!("{NOT_LOGGED_IN}\n\nStack backtrace:\n   0: anyhow::error\n"),
        format!("{NOT_LOGGED_IN} Could not remove unused checkout at /x: gone.\n"),
    ] {
        let blocked = login_refusal(&stderr).expect("classified");
        assert_eq!(blocked.kind, BlockKind::Auth);
        assert_eq!(blocked.auth_reason, Some(AuthReason::MissingLogin));
        assert!(
            blocked.text.starts_with("Not logged in."),
            "{}",
            blocked.text
        );
        assert_eq!(blocked.reset, None);
    }
}

#[test]
fn the_forced_method_mismatches_are_auth() {
    for text in LOGIN_METHOD_MISMATCH {
        let blocked = login_refusal(&format!("{text}\n")).expect("classified");
        assert_eq!(blocked.auth_reason, Some(AuthReason::ForcedMethod));
        let failed = format!("{text}. Failed to remove stored credentials: denied\n");
        assert_eq!(
            login_refusal(&failed).expect("classified").text,
            failed.trim_end()
        );
    }
}

#[test]
fn only_an_exact_finished_first_line_classifies() {
    for stderr in [
        // The notice codex prints for an implicit stdin prompt comes first.
        format!("Reading prompt from stdin...\n{NOT_LOGGED_IN}\n"),
        // Cut off before codex finished the line.
        NOT_LOGGED_IN.to_owned(),
        format!("{NOT_LOGGED_IN} and more\n"),
        "Error: Not logged in\n".to_owned(),
        "Login is restricted to workspace(s) a, but current credentials belong to b. Logging out.\n"
            .to_owned(),
        String::new(),
    ] {
        assert_eq!(login_refusal(&stderr), None, "{stderr:?}");
    }
}

#[test]
fn the_dec_8_order_is_quota_with_no_reset_borrowed() {
    let own = span(&[
        fx::turn_started("A", "A"),
        fx::rate_limits("codex", Some(1_796_888_996)),
        fx::rate_limits("premium", None),
        fx::turn_complete("A", "A", Some((QUOTA, "usage_limit_exceeded"))),
        // Bookkeeping after the record changes nothing.
        fx::rate_limits("codex", Some(1_796_888_996)),
    ]);
    let blocked = terminal_refusal(&own, true).expect("quota");
    assert_eq!(blocked.kind, BlockKind::Quota);
    assert_eq!(blocked.text, QUOTA);
    assert_eq!(blocked.reset, None);
}

#[test]
fn each_usage_value_is_quota_and_unauthorized_is_auth() {
    for info in QUOTA_INFO {
        let own = span(&[
            fx::turn_started("A", "A"),
            fx::turn_complete("A", "A", Some(("limit", info))),
        ]);
        assert_eq!(
            terminal_refusal(&own, true).map(|b| b.kind),
            Some(BlockKind::Quota)
        );
    }
    let own = span(&[
        fx::turn_started("A", "A"),
        fx::turn_complete("A", "A", Some(("sign in again", "unauthorized"))),
    ]);
    assert_eq!(
        terminal_refusal(&own, true).and_then(|b| b.auth_reason),
        Some(AuthReason::RefreshRejected)
    );
}

#[test]
fn other_values_and_clean_turns_are_unclassified() {
    for error in [
        Some(("not included", "usage_not_included")),
        Some(("overloaded", "server_overloaded")),
        Some(("x", "other")),
        None,
    ] {
        let own = span(&[
            fx::turn_started("A", "A"),
            fx::turn_complete("A", "A", error),
        ]);
        assert_eq!(terminal_refusal(&own, true), None, "{error:?}");
    }
}

#[test]
fn a_later_top_level_turn_unclassifies_the_refusal() {
    let quota = Some((QUOTA, "usage_limit_exceeded"));
    // Started and never completed, as codex can for late mail at teardown.
    let open = span(&[
        fx::turn_started("A", "A"),
        fx::turn_complete("A", "A", quota),
        fx::turn_started("B", "B"),
    ]);
    assert_eq!(terminal_refusal(&open, true), None);
    let done = span(&[
        fx::turn_started("A", "A"),
        fx::turn_complete("A", "A", quota),
        fx::turn_started("B", "B"),
        fx::turn_complete("B", "B", None),
    ]);
    assert_eq!(terminal_refusal(&done, true), None);
}

#[test]
fn a_subturn_neither_binds_nor_displaces_the_top_level_turn() {
    let quota = Some((QUOTA, "usage_limit_exceeded"));
    let own = span(&[
        fx::turn_started("A", "A"),
        fx::turn_started("S", "A"),
        fx::turn_complete("S", "A", quota),
        fx::turn_complete("A", "A", None),
    ]);
    assert_eq!(terminal_refusal(&own, true), None);
    let own = span(&[
        fx::turn_started("A", "A"),
        fx::turn_started("S", "A"),
        fx::turn_complete("S", "A", None),
        fx::turn_complete("A", "A", quota),
    ]);
    assert!(terminal_refusal(&own, true).is_some());
}

#[test]
fn an_incomplete_or_unreadable_suffix_unclassifies() {
    let own = span(&[
        fx::turn_started("A", "A"),
        fx::turn_complete("A", "A", Some((QUOTA, "usage_limit_exceeded"))),
    ]);
    assert_eq!(terminal_refusal(&own, false), None);
    let mut broken = own.clone();
    broken.extend_from_slice(b"{\"type\":\"event_msg\"\n");
    assert_eq!(terminal_refusal(&broken, true), None);
    // A turn with no id ends classification for everything after it.
    let no_id_last = span(&[
        fx::turn_started("A", "A"),
        fx::turn_complete("A", "A", Some((QUOTA, "usage_limit_exceeded"))),
        fx::turn_started("", ""),
    ]);
    assert_eq!(terminal_refusal(&no_id_last, true), None);
}
