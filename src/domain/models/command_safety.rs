//! Advisory model observations never create host execution authority.
use crate::domain::models::execution::{ExecutionDecision, ExecutionNotice};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize)]
pub struct Command {
    pub argv: Vec<String>,
    pub cwd: String,
    pub execution_kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<Shell>,
}
#[derive(Clone, Serialize)]
pub struct Shell {
    pub family: &'static str,
    pub executable: String,
    pub script_flag: String,
    pub script: String,
}
#[derive(Clone, Serialize)]
pub struct Task {
    pub human_messages: Vec<String>,
}
#[derive(Clone, Serialize)]
pub struct Observation {
    pub argv: Vec<String>,
    pub cwd: String,
    pub output: String,
    pub status: String,
}
#[derive(Clone, Serialize)]
pub struct Request {
    pub schema_version: u8,
    pub operation_digest: String,
    pub command: Command,
    pub task: Task,
    pub history: Vec<Observation>,
}
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct ModelOutcome {
    pub status: String,
    pub model_id: String,
    pub revision: String,
    pub verdict: Option<String>,
    pub latency_ms: f64,
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probabilities: Option<std::collections::BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_logit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_logit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsafe_probability: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
#[derive(Clone, Deserialize, Serialize)]
pub struct Assessment {
    pub schema_version: u8,
    pub operation_digest: String,
    pub location: String,
    pub lancet: ModelOutcome,
    pub shellkeeper: ModelOutcome,
}
impl Assessment {
    pub fn valid_for(&self, request: &Request, location: &str) -> bool {
        self.schema_version == 1
            && self.operation_digest == request.operation_digest
            && self.location == location
            && self.lancet.model_id == "fingerthief/lancet-nano"
            && self.lancet.revision == "abcaec3ace31c33f45a142ac9ed982a76888f9da"
            && self.shellkeeper.model_id == "hizkifw/shellkeeper-0.6b"
            && self.shellkeeper.revision == "f18972425907cfaedf9ad6eae8d2606c905b0030"
            && (self.lancet.status != "ok"
                || self.lancet.supported
                    && self
                        .lancet
                        .verdict
                        .as_deref()
                        .is_some_and(|v| ["not_flagged", "review", "risky"].contains(&v)))
            && (self.shellkeeper.status != "ok"
                || self.shellkeeper.supported
                    && self
                        .shellkeeper
                        .verdict
                        .as_deref()
                        .is_some_and(|v| ["safe", "unsafe"].contains(&v)))
            && [&self.lancet, &self.shellkeeper].iter().all(|x| {
                ["ok", "abstain", "unavailable", "timeout"].contains(&x.status.as_str())
                    && x.latency_ms.is_finite()
                    && x.latency_ms >= 0.
                    && [x.risk_logit, x.ask_logit]
                        .into_iter()
                        .flatten()
                        .all(f64::is_finite)
                    && x.unsafe_probability
                        .is_none_or(|p| p.is_finite() && (0. ..=1.).contains(&p))
                    && x.probabilities.as_ref().is_none_or(|m| {
                        m.len() <= 4
                            && m.iter().all(|(k, v)| {
                                ["risk", "ask"].contains(&k.as_str())
                                    && v.is_finite()
                                    && (0. ..=1.).contains(v)
                            })
                    })
                    && x.reason.as_ref().is_none_or(|r| {
                        r.len() <= 80 && r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                    })
            })
    }
    pub fn complete(&self) -> bool {
        [&self.lancet, &self.shellkeeper]
            .iter()
            .all(|x| x.status == "ok" && x.supported)
    }
    pub fn must_stay_local(&self) -> bool {
        // A valid caution/risky verdict must never shop for an easier remote result,
        // including when the other component could not finish.
        self.complete()
            || self.lancet.status == "ok"
                && self
                    .lancet
                    .verdict
                    .as_deref()
                    .is_some_and(|v| ["review", "risky"].contains(&v))
            || self.shellkeeper.status == "ok"
                && self.shellkeeper.verdict.as_deref() == Some("unsafe")
    }
    pub fn summary(&self) -> String {
        let location = match self.location.as_str() {
            "local" => "this device",
            "first_party" => "Cortex server fallback",
            _ => "unknown",
        };
        let effects = match (self.lancet.status.as_str(), self.lancet.verdict.as_deref()) {
            ("ok", Some("not_flagged")) => "not flagged",
            ("ok", Some("review")) => "review requested",
            ("ok", Some("risky")) => "risk flagged",
            _ => "could not assess",
        };
        let context = match (
            self.shellkeeper.status.as_str(),
            self.shellkeeper.verdict.as_deref(),
        ) {
            ("ok", Some("safe")) => "no review flagged",
            ("ok", Some("unsafe")) => "review required",
            _ => "could not assess",
        };
        format!(
            "Command assessment · {location} · effects (LANCET): {effects} · task/approval context (ShellKeeper): {context}. Your permissions still apply."
        )
    }
}
pub fn tighten(base: ExecutionDecision, assessment: Option<&Assessment>) -> ExecutionDecision {
    if matches!(
        base,
        ExecutionDecision::Deny(_) | ExecutionDecision::Ask { .. }
    ) {
        return base;
    }
    if assessment.is_some_and(|a| {
        a.complete()
            && a.lancet.verdict.as_deref() == Some("not_flagged")
            && a.shellkeeper.verdict.as_deref() == Some("safe")
    }) {
        base
    } else {
        ExecutionDecision::Ask {
            notice: Some(ExecutionNotice::CompoundAssessment),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::execution::DenyReason;
    fn pair(lancet: &str, shellkeeper: &str) -> Assessment {
        Assessment {
            schema_version: 1,
            operation_digest: "a".repeat(64),
            location: "local".into(),
            lancet: ModelOutcome {
                status: "ok".into(),
                model_id: "fingerthief/lancet-nano".into(),
                revision: "abcaec3ace31c33f45a142ac9ed982a76888f9da".into(),
                verdict: Some(lancet.into()),
                latency_ms: 1.,
                supported: true,
                ..Default::default()
            },
            shellkeeper: ModelOutcome {
                status: "ok".into(),
                model_id: "hizkifw/shellkeeper-0.6b".into(),
                revision: "f18972425907cfaedf9ad6eae8d2606c905b0030".into(),
                verdict: Some(shellkeeper.into()),
                latency_ms: 1.,
                supported: true,
                ..Default::default()
            },
        }
    }
    #[test]
    fn independent_verdicts_only_tighten_and_denial_always_wins() {
        let allow = ExecutionDecision::Allow { notice: None };
        let ask = ExecutionDecision::Ask { notice: None };
        let safe = pair("not_flagged", "safe");
        assert_eq!(tighten(allow, Some(&safe)), allow);
        assert_eq!(tighten(ask, Some(&safe)), ask);
        for a in [
            pair("review", "safe"),
            pair("not_flagged", "unsafe"),
            pair("risky", "unsafe"),
        ] {
            assert!(matches!(
                tighten(allow, Some(&a)),
                ExecutionDecision::Ask { .. }
            ));
            assert!(a.must_stay_local());
        }
        assert!(matches!(
            tighten(allow, None),
            ExecutionDecision::Ask { .. }
        ));
        let deny = ExecutionDecision::Deny(DenyReason::ProtectedPath);
        assert_eq!(tighten(deny, Some(&safe)), deny);
    }
    #[test]
    fn partial_caution_never_requests_another_verdict() {
        let mut a = pair("review", "safe");
        a.shellkeeper.status = "timeout".into();
        assert!(a.must_stay_local());
        let mut a = pair("not_flagged", "unsafe");
        a.lancet.status = "unavailable".into();
        assert!(a.must_stay_local());
    }
}
