//! Advisory model observations never create host execution authority.
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub argv: Vec<String>,
    pub cwd: String,
    pub execution_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<Shell>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shell {
    pub family: String,
    pub executable: String,
    pub script_flag: String,
    pub script: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub human_messages: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub argv: Vec<String>,
    pub cwd: String,
    pub output: String,
    pub status: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    #[serde(default)]
    pub worker_bundle_sha256: String,
    pub operation_digest: String,
    pub location: String,
    pub lancet: ModelOutcome,
    pub shellkeeper: ModelOutcome,
}
impl Assessment {
    pub fn valid_for(&self, request: &Request, location: &str, bundle_sha256: &str) -> bool {
        self.schema_version == 1
            && self.worker_bundle_sha256 == bundle_sha256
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
