#[cfg(test)]
use crate::domain::models::command_safety::ModelOutcome;
use crate::domain::models::{
    command_safety::Assessment,
    execution::{ExecutionDecision, ExecutionNotice},
};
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
            worker_bundle_sha256: crate::dal::local::command_safety::bundle_fingerprint(),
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
