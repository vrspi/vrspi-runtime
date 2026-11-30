//! Which Vrspi plan the signed-in account is on (Pro contract P5,
//! `.local/prd/vrspi-pro.md`).
//!
//! Keycloak puts two claims in the access token: `vrspi_plan` and
//! `vrspi_plan_until` (Unix seconds). Keycloak cannot compute expiry in a
//! mapper, so this does: the plan is Pro only while `until` is in the future.
//! The relay applies the same rule from the same claims; what is shown here
//! is information, never what grants access.

use base64::Engine as _;

/// Where pricing and upgrades live.
pub(crate) const PRICING_URL: &str = "https://vrspi.com/pricing";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    Free,
    /// Pro, paid through `until` (Unix seconds, grace included).
    Pro {
        until: u64,
    },
}

/// The effective plan from the token's claims at `now` (Unix seconds).
/// Anything missing or malformed counts as Free.
pub(crate) fn from_claims(claims: &serde_json::Value, now: u64) -> Plan {
    let plan = claims.get("vrspi_plan").and_then(|value| value.as_str());
    let until = claims
        .get("vrspi_plan_until")
        .and_then(|value| match value {
            serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
            serde_json::Value::Number(number) => number.as_u64(),
            _ => None,
        });
    match (plan, until) {
        (Some("pro"), Some(until)) if until > now => Plan::Pro { until },
        _ => Plan::Free,
    }
}

/// The claims of a JWT access token, without checking its signature. This is
/// for display only. In production oauth2-proxy verifies the token, and the
/// relay reads the claims it passes on.
pub(crate) fn claims_of(access_token: &str) -> Option<serde_json::Value> {
    let payload = access_token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn date(unix: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp(i64::try_from(unix).unwrap_or(i64::MAX))
        .map(|at| {
            format!(
                "{:04}-{:02}-{:02}",
                at.year(),
                u8::from(at.month()),
                at.day()
            )
        })
        .unwrap_or_else(|_| unix.to_string())
}

/// Whether plan limits are switched on (phase 3 of `.local/prd/vrspi-pro.md`).
///
/// Off during the beta. Flip it with the relay's `VRSPI_PLAN_ENFORCEMENT`,
/// or replace it with the `enforced` field of the relay's `/api/plan` once
/// P4 provides that endpoint.
pub(crate) const LIMITS_ENFORCED: bool = false;

/// One line for `vrspi account` and `vrspi device status`, worded as in the
/// contract (P2, CLI section).
pub(crate) fn describe(plan: Plan) -> String {
    match plan {
        Plan::Free if LIMITS_ENFORCED => format!("Plan: Free (see {PRICING_URL})"),
        Plan::Free => "Plan: Free (beta: no limits yet)".to_string(),
        Plan::Pro { until } => format!("Plan: Pro until {}", date(until)),
    }
}

/// The plan line for the signed-in account, or `None` when nobody is signed
/// in. Refreshes the token once, so it needs the network. It never starts a
/// sign-in and never signs anyone out.
pub(crate) fn current_line() -> Option<String> {
    crate::account::load()?;
    Some(match crate::account::access_token_quiet() {
        Ok(token) => match claims_of(&token) {
            Some(claims) => describe(from_claims(&claims, now_unix())),
            None => "Plan: unknown (unreadable token)".to_string(),
        },
        Err(crate::account::AccountError::Rejected(reason)) => format!("Plan: unknown ({reason})"),
        Err(_) => "Plan: unknown (vrspi.com not reachable)".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn pro_only_while_paid_through_is_in_the_future() {
        assert_eq!(
            from_claims(
                &json!({"vrspi_plan": "pro", "vrspi_plan_until": "1800000100"}),
                NOW
            ),
            Plan::Pro {
                until: 1_800_000_100
            }
        );
        assert_eq!(
            from_claims(
                &json!({"vrspi_plan": "pro", "vrspi_plan_until": "1799999999"}),
                NOW
            ),
            Plan::Free,
            "expired"
        );
        assert_eq!(
            from_claims(&json!({"vrspi_plan": "pro"}), NOW),
            Plan::Free,
            "no date"
        );
        assert_eq!(
            from_claims(
                &json!({"vrspi_plan": "pro", "vrspi_plan_until": "soon"}),
                NOW
            ),
            Plan::Free,
            "unparsable date"
        );
        assert_eq!(
            from_claims(
                &json!({"vrspi_plan": "enterprise", "vrspi_plan_until": "1900000000"}),
                NOW
            ),
            Plan::Free,
            "unknown plan"
        );
        assert_eq!(from_claims(&json!({}), NOW), Plan::Free);
    }

    #[test]
    fn claims_are_read_from_the_token_payload() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"vrspi_plan":"pro","vrspi_plan_until":"1900000000"}"#);
        let token = format!("eyJhbGciOiJSUzI1NiJ9.{payload}.c2ln");
        let claims = claims_of(&token).expect("claims");
        assert_eq!(
            from_claims(&claims, NOW),
            Plan::Pro {
                until: 1_900_000_000
            }
        );
        assert_eq!(claims_of("not-a-jwt"), None);
    }

    #[test]
    fn the_plan_line_reads_plainly() {
        assert_eq!(describe(Plan::Free), "Plan: Free (beta: no limits yet)");
        assert_eq!(
            describe(Plan::Pro {
                until: 1_801_396_800
            }),
            "Plan: Pro until 2027-01-31"
        );
    }
}
