//! Capabilities a client may declare in the `x-tamma-client-capabilities` header.

use tamma_brain_protocol::{
    client_declares, merge_header_capabilities_all, IssueContext, StartRunRequest,
    CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READS_STAGES,
};

fn request(capabilities: Option<Vec<String>>) -> StartRunRequest {
    StartRunRequest {
        measured_failure: None,
        workflow_id: "w".into(),
        issue: IssueContext {
            assumptions: None,
            title: "t".into(),
            summary: String::new(),
            labels: vec![],
            language: None,
        },
        client_request_id: None,
        protocol_version: None,
        run_context: None,
        capabilities,
        inputs: None,
    }
}

#[test]
fn header_capabilities_merge_in_a_fixed_order_without_duplicates() {
    let mut req = request(None);
    merge_header_capabilities_all(
        &mut req,
        ["reads_stages, unknown", "optional_max_turns,reads_stages"],
    )
    .expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_OPTIONAL_MAX_TURNS.to_string(),
            CAPABILITY_READS_STAGES.to_string()
        ])
    );

    // Already in the body: kept once, body order first.
    let mut req = request(Some(vec!["reads_stages".into(), "acceptance".into()]));
    merge_header_capabilities_all(&mut req, ["optional_max_turns, reads_stages"]).expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            "reads_stages".to_string(),
            "acceptance".to_string(),
            "optional_max_turns".to_string()
        ])
    );
    assert!(client_declares(
        req.capabilities.as_deref(),
        CAPABILITY_READS_STAGES
    ));
    assert!(!client_declares(None, CAPABILITY_READS_STAGES));
}

/// Tamma #799: Desktop declares `for_each` in the header too.
#[test]
fn for_each_is_negotiable_in_the_header() {
    use tamma_brain_protocol::CAPABILITY_FOR_EACH;
    assert_eq!(CAPABILITY_FOR_EACH, "for_each");
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["for_each"]).expect("merge");
    assert_eq!(req.capabilities, Some(vec!["for_each".to_string()]));
    // Fixed order: after the two older ones.
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["for_each, reads_stages, optional_max_turns"])
        .expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_OPTIONAL_MAX_TURNS.to_string(),
            CAPABILITY_READS_STAGES.to_string(),
            CAPABILITY_FOR_EACH.to_string(),
        ])
    );
}

/// Tamma #803: Desktop declares `calls_and_fill` in the header too, after
/// the older ones.
#[test]
fn calls_and_fill_is_negotiable_in_the_header() {
    use tamma_brain_protocol::{CAPABILITY_CALLS_AND_FILL, CAPABILITY_FOR_EACH};
    assert_eq!(CAPABILITY_CALLS_AND_FILL, "calls_and_fill");
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["calls_and_fill, for_each, optional_max_turns"])
        .expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_OPTIONAL_MAX_TURNS.to_string(),
            CAPABILITY_FOR_EACH.to_string(),
            CAPABILITY_CALLS_AND_FILL.to_string(),
        ])
    );
}

/// Tamma #805: Desktop declares `seats` in the header too, after the older
/// ones.
#[test]
fn seats_is_negotiable_in_the_header() {
    use tamma_brain_protocol::{CAPABILITY_CALLS_AND_FILL, CAPABILITY_FOR_EACH, CAPABILITY_SEATS};
    assert_eq!(CAPABILITY_SEATS, "seats");
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["seats, calls_and_fill, for_each"]).expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_FOR_EACH.to_string(),
            CAPABILITY_CALLS_AND_FILL.to_string(),
            CAPABILITY_SEATS.to_string(),
        ])
    );
}

/// Tamma #806: Desktop declares `for_each_flows` in the header too, after
/// the older ones.
#[test]
fn for_each_flows_is_negotiable_in_the_header() {
    use tamma_brain_protocol::{CAPABILITY_FOR_EACH, CAPABILITY_FOR_EACH_FLOWS, CAPABILITY_SEATS};
    assert_eq!(CAPABILITY_FOR_EACH_FLOWS, "for_each_flows");
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["for_each_flows, seats, for_each"]).expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_FOR_EACH.to_string(),
            CAPABILITY_SEATS.to_string(),
            CAPABILITY_FOR_EACH_FLOWS.to_string(),
        ])
    );
}

/// Tamma engine 13: Desktop declares `stage_prompts` in the header too,
/// after the older ones. The token is within the capability bounds, and in
/// the body it passes as any other.
#[test]
fn stage_prompts_is_negotiable_in_the_header_and_the_body() {
    use tamma_brain_protocol::{
        check_capabilities, limits, CAPABILITY_FOR_EACH, CAPABILITY_FOR_EACH_FLOWS,
        CAPABILITY_STAGE_PROMPTS,
    };
    assert_eq!(CAPABILITY_STAGE_PROMPTS, "stage_prompts");
    assert!(CAPABILITY_STAGE_PROMPTS.chars().count() <= limits::MAX_CAPABILITY_CHARS);
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["stage_prompts, for_each_flows, for_each"])
        .expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_FOR_EACH.to_string(),
            CAPABILITY_FOR_EACH_FLOWS.to_string(),
            CAPABILITY_STAGE_PROMPTS.to_string(),
        ])
    );
    assert!(client_declares(
        req.capabilities.as_deref(),
        CAPABILITY_STAGE_PROMPTS
    ));
    // Every header capability at once stays within the header's bounds.
    let mut req = request(None);
    merge_header_capabilities_all(
        &mut req,
        ["optional_max_turns, reads_stages, for_each, calls_and_fill, seats, for_each_flows, stage_prompts"],
    )
    .expect("merge all");
    assert_eq!(req.capabilities.as_ref().map(Vec::len), Some(7));
    // In the body, kept as sent.
    let req = request(Some(vec!["stage_prompts".into()]));
    check_capabilities(&req).expect("body");
    let mut merged = req.clone();
    merge_header_capabilities_all(&mut merged, ["stage_prompts"]).expect("merge");
    assert_eq!(merged.capabilities, Some(vec!["stage_prompts".to_string()]));
}

/// Tamma engine 14: Desktop declares `data_calls` in the header too, after
/// the older ones. The token is within the capability bounds, and in the
/// body it passes as any other.
#[test]
fn data_calls_is_negotiable_in_the_header_and_the_body() {
    use tamma_brain_protocol::{
        check_capabilities, limits, CAPABILITY_CALLS_AND_FILL, CAPABILITY_DATA_CALLS,
        CAPABILITY_STAGE_PROMPTS,
    };
    assert_eq!(CAPABILITY_DATA_CALLS, "data_calls");
    assert!(CAPABILITY_DATA_CALLS.chars().count() <= limits::MAX_CAPABILITY_CHARS);
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["data_calls, stage_prompts, calls_and_fill"])
        .expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_CALLS_AND_FILL.to_string(),
            CAPABILITY_STAGE_PROMPTS.to_string(),
            CAPABILITY_DATA_CALLS.to_string(),
        ])
    );
    assert!(client_declares(
        req.capabilities.as_deref(),
        CAPABILITY_DATA_CALLS
    ));
    // Every header capability at once stays within the header's bounds.
    let mut req = request(None);
    merge_header_capabilities_all(
        &mut req,
        ["optional_max_turns, reads_stages, for_each, calls_and_fill, seats, for_each_flows, stage_prompts, data_calls"],
    )
    .expect("merge all");
    assert_eq!(req.capabilities.as_ref().map(Vec::len), Some(8));
    // In the body, kept as sent.
    let req = request(Some(vec!["data_calls".into()]));
    check_capabilities(&req).expect("body");
    let mut merged = req.clone();
    merge_header_capabilities_all(&mut merged, ["data_calls"]).expect("merge");
    assert_eq!(merged.capabilities, Some(vec!["data_calls".to_string()]));
}

/// Tamma engine 16: Desktop declares `release_publish` in the header too,
/// after the older ones. The token is within the capability bounds, and in
/// the body it passes as any other.
#[test]
fn release_publish_is_negotiable_in_the_header_and_the_body() {
    use tamma_brain_protocol::{
        check_capabilities, limits, CAPABILITY_DATA_CALLS, CAPABILITY_RELEASE_PUBLISH,
    };
    assert_eq!(CAPABILITY_RELEASE_PUBLISH, "release_publish");
    assert!(CAPABILITY_RELEASE_PUBLISH.chars().count() <= limits::MAX_CAPABILITY_CHARS);
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["release_publish, data_calls"]).expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_DATA_CALLS.to_string(),
            CAPABILITY_RELEASE_PUBLISH.to_string(),
        ])
    );
    assert!(client_declares(
        req.capabilities.as_deref(),
        CAPABILITY_RELEASE_PUBLISH
    ));
    // In the body, kept as sent.
    let req = request(Some(vec!["release_publish".into()]));
    check_capabilities(&req).expect("body");
    let mut merged = req.clone();
    merge_header_capabilities_all(&mut merged, ["release_publish"]).expect("merge");
    assert_eq!(
        merged.capabilities,
        Some(vec!["release_publish".to_string()])
    );
}

/// Tamma engine 17: Desktop declares `read_only_steps` in the header too,
/// after the older ones. The token is within the capability bounds, and in
/// the body it passes as any other.
#[test]
fn read_only_steps_is_negotiable_in_the_header_and_the_body() {
    use tamma_brain_protocol::{
        check_capabilities, limits, CAPABILITY_READ_ONLY_STEPS, CAPABILITY_RELEASE_PUBLISH,
    };
    assert_eq!(CAPABILITY_READ_ONLY_STEPS, "read_only_steps");
    assert!(CAPABILITY_READ_ONLY_STEPS.chars().count() <= limits::MAX_CAPABILITY_CHARS);
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["read_only_steps, release_publish"]).expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_RELEASE_PUBLISH.to_string(),
            CAPABILITY_READ_ONLY_STEPS.to_string(),
        ])
    );
    assert!(client_declares(
        req.capabilities.as_deref(),
        CAPABILITY_READ_ONLY_STEPS
    ));
    // In the body, kept as sent.
    let req = request(Some(vec!["read_only_steps".into()]));
    check_capabilities(&req).expect("body");
    let mut merged = req.clone();
    merge_header_capabilities_all(&mut merged, ["read_only_steps"]).expect("merge");
    assert_eq!(
        merged.capabilities,
        Some(vec!["read_only_steps".to_string()])
    );
}

/// Desktop's full set: every header capability (engine 16's
/// `release_publish`, engine 17's `read_only_steps` and engine 18's
/// `pr_delivery` and `preview_teardown`, and engine 19's `local_flows`
/// included) and the
/// body-only `acceptance` and
/// `file_issue`. Sent in the body and the header at once, it stays within
/// `MAX_CAPABILITIES` and the header's byte bound, each token at most
/// `MAX_CAPABILITY_CHARS`.
#[test]
fn desktops_full_capability_set_fits_max_capabilities() {
    use tamma_brain_protocol::{check_capabilities, limits};
    // Desktop's set, hard-coded on purpose: update it (and the count below)
    // with each new Desktop capability, together with the list under
    // "Desktop's full capability set" in docs/DESKTOP-CLIENT.md. Per-engine
    // capabilities are described in docs/CELL-ARCHITECTURE.md.
    const HEADER: &str = "optional_max_turns, reads_stages, for_each, calls_and_fill, seats, \
        for_each_flows, stage_prompts, data_calls, release_publish, read_only_steps, \
        pr_delivery, preview_teardown, local_flows";
    const BODY_ONLY: [&str; 2] = ["acceptance", "file_issue"];
    let header: Vec<&str> = HEADER.split(',').map(str::trim).collect();
    let total = header.len() + BODY_ONLY.len();
    assert_eq!(total, 15);
    assert!(
        total <= limits::MAX_CAPABILITIES,
        "{total} > {}",
        limits::MAX_CAPABILITIES
    );
    for c in header.iter().chain(&BODY_ONLY) {
        assert!(c.chars().count() <= limits::MAX_CAPABILITY_CHARS, "{c}");
    }

    // Every header token is negotiable: all of them reach the request.
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, [HEADER]).expect("merge all");
    assert_eq!(
        req.capabilities.as_deref(),
        Some(
            header
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .as_slice()
        )
    );

    // The whole set in the body, and again in the header: kept once each.
    let all: Vec<String> = BODY_ONLY
        .iter()
        .chain(&header)
        .map(|c| c.to_string())
        .collect();
    let req = request(Some(all.clone()));
    check_capabilities(&req).expect("body");
    let mut merged = req.clone();
    merge_header_capabilities_all(&mut merged, [HEADER]).expect("merge");
    assert_eq!(merged.capabilities, Some(all));
}

/// The gateway forwards to a cell only the capabilities it knows: the
/// header ones (engine 20's `marked_answers` and engine 21's four among them), `acceptance`, `file_issue` and `full_v3`. Any other token,
/// from the body or the header, is left out, so a newer client is treated
/// as if it had not declared it, and a cell newer than the gateway never
/// starts a flow whose fields the gateway would drop. Kept in the client's
/// order, once each; an empty list stays an empty list.
#[test]
fn only_known_capabilities_are_forwarded() {
    use tamma_brain_protocol::{known_capabilities, KNOWN_CAPABILITIES};
    for c in [
        "optional_max_turns",
        "reads_stages",
        "for_each",
        "calls_and_fill",
        "seats",
        "for_each_flows",
        "stage_prompts",
        "data_calls",
        "release_publish",
        "read_only_steps",
        "pr_delivery",
        "preview_teardown",
        "local_flows",
        "marked_answers",
        "acceptance",
        "file_issue",
        "full_v3",
        "git_branch_delete_local",
        "forge_pr_comment",
        "forge_pr_review_comment",
        "red_tests_edited",
        "refusal_dispute",
        "refusal_flows",
        "requirements_settled_by",
        "approval_changes",
        "settle_choices",
    ] {
        assert!(KNOWN_CAPABILITIES.contains(&c), "{c}");
    }
    assert_eq!(KNOWN_CAPABILITIES.len(), 26);
    let caps = |v: &[&str]| v.iter().map(|c| c.to_string()).collect::<Vec<_>>();
    assert_eq!(known_capabilities(None), None);
    assert_eq!(known_capabilities(Some(&[])), Some(vec![]));
    assert_eq!(
        known_capabilities(Some(&caps(&[
            "sample_future_capability",
            "acceptance",
            "Acceptance",
            " seats",
            "read_only_steps",
            "acceptance",
        ]))),
        Some(caps(&["acceptance", "read_only_steps"]))
    );
    assert_eq!(
        known_capabilities(Some(&caps(&["sample_future_capability"]))),
        Some(vec![])
    );
}

/// One table, step feature → capability. Engine 17: `read_only: true`
/// needs `read_only_steps`. A step needs every capability any of its
/// features needs; a step with none needs none.
#[test]
fn a_step_needs_the_capabilities_its_features_name() {
    use tamma_brain_protocol::{
        step_capabilities, step_lacks, ExactCall, ModelTier, Role, StepExtras, StepFeature,
        StepLack, STEP_CAPABILITY_RULES, STEP_PARAM_KEYED_ACTIONS,
    };
    assert_eq!(STEP_PARAM_KEYED_ACTIONS, &[("local_flow.run", "flow")]);
    assert_eq!(
        STEP_CAPABILITY_RULES,
        &[
            (StepFeature::ReadOnly, "read_only_steps"),
            (StepFeature::GitAction("merge_pull_request"), "pr_delivery"),
            (
                StepFeature::TrackerAction("forge.pr.checks.wait"),
                "pr_delivery"
            ),
            (
                StepFeature::TrackerAction("preview.teardown"),
                "preview_teardown"
            ),
            (
                StepFeature::TrackerActionParam {
                    action: "local_flow.run",
                    param: "flow",
                    value: "run.worktrees.prepare",
                },
                "local_flows"
            ),
            (
                StepFeature::GitAction("git.branch.delete.local"),
                "git_branch_delete_local"
            ),
            (
                StepFeature::ForgeAction("forge.pr.comment"),
                "forge_pr_comment"
            ),
            (
                StepFeature::ForgeAction("forge.pr.review.comment"),
                "forge_pr_review_comment"
            ),
            (StepFeature::Refusal, "refusal_dispute"),
            (StepFeature::VerifyRefusal, "refusal_dispute"),
            (StepFeature::Rework, "approval_changes"),
        ]
    );
    let turn = ExactCall::ProviderTurn {
        role: Role::Implementer,
        tier: ModelTier::Balanced,
        allowed_tools: vec!["read".into()],
        max_turns: None,
        timeout_ms: None,
        skill: None,
    };
    let sample_git = ExactCall::GitAction {
        action_key: "sample_action".into(),
        base_ref: None,
        allow_detached: None,
        params: None,
    };
    let plain = StepExtras::default();
    let read_only = StepExtras {
        read_only: Some(true),
        ..StepExtras::default()
    };
    let calls = vec![turn, sample_git];
    assert!(step_capabilities(&plain, &calls).is_empty());
    assert_eq!(step_lacks(&plain, &calls, None), None);
    assert_eq!(
        step_capabilities(&read_only, &calls),
        vec!["read_only_steps"]
    );
    assert_eq!(
        step_lacks(&read_only, &calls, None),
        Some(StepLack::Capability("read_only_steps"))
    );
    let some = vec!["seats".to_string()];
    assert_eq!(
        step_lacks(&read_only, &calls, Some(&some)),
        Some(StepLack::Capability("read_only_steps"))
    );
    let has = vec!["seats".to_string(), "read_only_steps".to_string()];
    assert_eq!(step_lacks(&read_only, &calls, Some(&has)), None);
    // Matching by call: a git_action by its action_key, a tracker_action by
    // its action, exactly.
    let git = StepFeature::GitAction("sample_action");
    assert!(git.in_step(&plain, &calls));
    assert!(!StepFeature::GitAction("sample").in_step(&plain, &calls));
    let tracker = ExactCall::TrackerAction {
        action: "sample.tracker.action".into(),
        params: None,
    };
    assert!(StepFeature::TrackerAction("sample.tracker.action")
        .in_step(&plain, std::slice::from_ref(&tracker)));
    assert!(!StepFeature::TrackerAction("sample_action").in_step(&plain, &[tracker]));
}

/// Tamma engine 18: `pr_delivery` and `preview_teardown` are negotiable in
/// the header, after the older ones, and within the capability bounds.
/// A step needs `pr_delivery` for `merge_pull_request` or
/// `forge.pr.checks.wait`, `preview_teardown` for `preview.teardown`, and
/// every one any of its calls needs.
#[test]
fn engine_18_capabilities_are_negotiable_and_each_call_needs_its_own() {
    use tamma_brain_protocol::{
        limits, step_capabilities, ExactCall, StepExtras, CAPABILITY_PREVIEW_TEARDOWN,
        CAPABILITY_PR_DELIVERY, CAPABILITY_READ_ONLY_STEPS,
    };
    assert_eq!(CAPABILITY_PR_DELIVERY, "pr_delivery");
    assert_eq!(CAPABILITY_PREVIEW_TEARDOWN, "preview_teardown");
    for c in [CAPABILITY_PR_DELIVERY, CAPABILITY_PREVIEW_TEARDOWN] {
        assert!(c.chars().count() <= limits::MAX_CAPABILITY_CHARS);
    }
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["preview_teardown, pr_delivery, read_only_steps"])
        .expect("merge");
    assert_eq!(
        req.capabilities,
        Some(vec![
            CAPABILITY_READ_ONLY_STEPS.to_string(),
            CAPABILITY_PR_DELIVERY.to_string(),
            CAPABILITY_PREVIEW_TEARDOWN.to_string(),
        ])
    );
    let merge = ExactCall::GitAction {
        action_key: "merge_pull_request".into(),
        base_ref: None,
        allow_detached: None,
        params: None,
    };
    let tracker = |action: &str| ExactCall::TrackerAction {
        action: action.into(),
        params: None,
    };
    let none = StepExtras::default();
    assert_eq!(
        step_capabilities(&none, std::slice::from_ref(&merge)),
        vec!["pr_delivery"]
    );
    assert_eq!(
        step_capabilities(&none, &[tracker("forge.pr.checks.wait")]),
        vec!["pr_delivery"]
    );
    assert_eq!(
        step_capabilities(&none, &[tracker("preview.teardown")]),
        vec!["preview_teardown"]
    );
    // Every call's, once each.
    let read_only = StepExtras {
        read_only: Some(true),
        ..StepExtras::default()
    };
    assert_eq!(
        step_capabilities(
            &read_only,
            &[
                tracker("preview.teardown"),
                merge,
                tracker("forge.pr.checks.wait"),
            ]
        ),
        vec!["read_only_steps", "pr_delivery", "preview_teardown"]
    );
    // Other action names need nothing.
    assert!(step_capabilities(&none, &[tracker("git.release.publish")]).is_empty());
}

/// A param-keyed rule, on a made-up table: a `tracker_action` whose
/// capability depends on one param's text. A value a row names needs that
/// row's capability; a value no row names, a missing param or one that is
/// not a text is held back whatever the client declares. Other actions are
/// not keyed.
#[test]
fn a_param_keyed_rule_holds_back_unknown_values() {
    use tamma_brain_protocol::{step_lacks_in, ExactCall, StepExtras, StepFeature, StepLack};
    const RULES: &[(StepFeature, &str)] = &[
        (
            StepFeature::TrackerActionParam {
                action: "sample.flow.run",
                param: "flow",
                value: "sample.flow.one",
            },
            "sample_one",
        ),
        (
            StepFeature::TrackerActionParam {
                action: "sample.flow.run",
                param: "flow",
                value: "sample.flow.two",
            },
            "sample_two",
        ),
    ];
    const KEYED: &[(&str, &str)] = &[("sample.flow.run", "flow")];
    let call = |params: Option<serde_json::Value>| ExactCall::TrackerAction {
        action: "sample.flow.run".into(),
        params: params.map(|p| serde_json::from_value(p).expect("params")),
    };
    let none = StepExtras::default();
    let all: Vec<String> = vec!["sample_one".into(), "sample_two".into()];
    let one: Vec<String> = vec!["sample_one".into()];
    let lacks = |calls: &[ExactCall], declared: &[String]| {
        step_lacks_in(RULES, KEYED, &none, calls, Some(declared))
    };
    let flow_one = call(Some(serde_json::json!({"flow": "sample.flow.one"})));
    let flow_two = call(Some(serde_json::json!({"flow": "sample.flow.two"})));
    assert_eq!(lacks(std::slice::from_ref(&flow_one), &one), None);
    assert_eq!(
        lacks(std::slice::from_ref(&flow_one), &[]),
        Some(StepLack::Capability("sample_one"))
    );
    assert_eq!(
        lacks(&[flow_one.clone(), flow_two.clone()], &one),
        Some(StepLack::Capability("sample_two"))
    );
    assert_eq!(lacks(&[flow_one, flow_two], &all), None);
    let unknown = Some(StepLack::UnknownParam {
        action: "sample.flow.run",
    });
    for params in [
        Some(serde_json::json!({"flow": "sample.flow.later"})),
        Some(serde_json::json!({"flow": 3})),
        Some(serde_json::json!({"flow": {"fill": "{a.b}"}})),
        Some(serde_json::json!({"other": "sample.flow.one"})),
        None,
    ] {
        assert_eq!(lacks(&[call(params.clone())], &all), unknown, "{params:?}");
    }
    // Another action is not keyed.
    let other = ExactCall::TrackerAction {
        action: "sample.other".into(),
        params: None,
    };
    assert_eq!(lacks(&[other], &[]), None);
}

/// Tamma engine 19: `local_flows` is negotiable in the header. A
/// `local_flow.run` call needs the capability of its `params.flow`
/// (`run.worktrees.prepare`: `local_flows`); a flow the gateway does not
/// know, a missing `flow` or one that is not a text is held back whatever
/// the client declares.
#[test]
fn engine_19_local_flow_run_needs_the_capability_of_its_flow() {
    use tamma_brain_protocol::{
        step_lacks, ExactCall, StepExtras, StepLack, CAPABILITY_LOCAL_FLOWS, KNOWN_CAPABILITIES,
    };
    assert_eq!(CAPABILITY_LOCAL_FLOWS, "local_flows");
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["local_flows"]).expect("merge");
    assert_eq!(req.capabilities, Some(vec!["local_flows".to_string()]));
    let call = |params: Option<serde_json::Value>| ExactCall::TrackerAction {
        action: "local_flow.run".into(),
        params: params.map(|p| serde_json::from_value(p).expect("params")),
    };
    let none = StepExtras::default();
    let every: Vec<String> = KNOWN_CAPABILITIES.iter().map(|c| c.to_string()).collect();
    let prepare = call(Some(serde_json::json!({
        "flow": "run.worktrees.prepare",
        "repository": {"fill": "{sample.repository}"}
    })));
    assert_eq!(
        step_lacks(&none, std::slice::from_ref(&prepare), Some(&every)),
        None
    );
    assert_eq!(
        step_lacks(
            &none,
            std::slice::from_ref(&prepare),
            Some(&["pr_delivery".to_string()])
        ),
        Some(StepLack::Capability("local_flows"))
    );
    assert_eq!(
        step_lacks(&none, &[prepare], None),
        Some(StepLack::Capability("local_flows"))
    );
    for params in [
        Some(serde_json::json!({"flow": "sample.flow.later"})),
        Some(serde_json::json!({"flow": 7})),
        Some(serde_json::json!({"flow": {"fill": "{sample.flow}"}})),
        Some(serde_json::json!({"repository": {"fill": "{sample.repository}"}})),
        None,
    ] {
        assert_eq!(
            step_lacks(&none, &[call(params.clone())], Some(&every)),
            Some(StepLack::UnknownParam {
                action: "local_flow.run"
            }),
            "{params:?}"
        );
    }
}

/// `n` made-up names of `MAX_CAPABILITY_CHARS` characters each, distinct.
fn made_up(n: usize) -> Vec<String> {
    use tamma_brain_protocol::limits::MAX_CAPABILITY_CHARS;
    (0..n)
        .map(|i| {
            format!(
                "made_up_{i:0>w$}",
                w = MAX_CAPABILITY_CHARS - "made_up_".len()
            )
        })
        .collect()
}

/// 64 capabilities pass in the body and in the header, each at the longest
/// a name may be, and 65 are refused: the body by its count, the header by
/// its byte bound (a name this gateway does not know is not counted, so
/// only the bytes stop it), and a known name repeated by its count.
#[test]
fn sixty_four_capabilities_pass_and_sixty_five_are_refused() {
    use tamma_brain_protocol::limits::MAX_CAPABILITIES;
    assert_eq!(MAX_CAPABILITIES, 64);

    // Body.
    let mut at = request(Some(made_up(64)));
    merge_header_capabilities_all(&mut at, std::iter::empty()).expect("64 in the body");
    assert_eq!(at.capabilities.as_ref().map(Vec::len), Some(64));
    let mut over = request(Some(made_up(65)));
    assert_eq!(
        merge_header_capabilities_all(&mut over, std::iter::empty()),
        Err("too many capabilities")
    );

    // Header, one line or one name a line: unknown names are dropped.
    let line = |n| made_up(n).join(", ");
    for headers in [vec![line(64)], made_up(64)] {
        let mut req = request(None);
        merge_header_capabilities_all(&mut req, headers.iter().map(String::as_str))
            .expect("64 in the header");
        assert_eq!(req.capabilities, None);
    }
    let mut req = request(None);
    assert_eq!(
        merge_header_capabilities_all(&mut req, [line(65).as_str()]),
        Err("capability header too long")
    );

    // A known name named 64 times passes, once; 65 times is refused.
    let known = |n| vec![CAPABILITY_READS_STAGES; n].join(",");
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, [known(64).as_str()]).expect("64 known");
    assert_eq!(
        req.capabilities,
        Some(vec![CAPABILITY_READS_STAGES.to_string()])
    );
    let mut req = request(None);
    assert_eq!(
        merge_header_capabilities_all(&mut req, [known(65).as_str()]),
        Err("too many capabilities")
    );

    // 63 in the body and one more from the header make 64; two more, 65.
    let mut req = request(Some(made_up(63)));
    merge_header_capabilities_all(&mut req, [CAPABILITY_READS_STAGES]).expect("63 + 1");
    assert_eq!(req.capabilities.as_ref().map(Vec::len), Some(64));
    let mut req = request(Some(made_up(63)));
    assert_eq!(
        merge_header_capabilities_all(
            &mut req,
            [format!("{CAPABILITY_READS_STAGES},{CAPABILITY_OPTIONAL_MAX_TURNS}").as_str()]
        ),
        Err("too many capabilities")
    );
}

/// Engine 20 (#861): `marked_answers` is accepted in the body and the
/// header and forwarded. The cell reads it at start only, so it is not one
/// of the capabilities a run keeps in its token.
#[test]
fn marked_answers_is_negotiable_and_not_sealed() {
    use tamma_brain_protocol::{
        check_capabilities, known_capabilities, CAPABILITY_MARKED_ANSWERS, SEALED_STEP_CAPABILITIES,
    };
    assert_eq!(CAPABILITY_MARKED_ANSWERS, "marked_answers");
    assert!(!SEALED_STEP_CAPABILITIES.contains(&CAPABILITY_MARKED_ANSWERS));
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["optional_max_turns, marked_answers"]).expect("merge");
    assert_eq!(
        known_capabilities(req.capabilities.as_deref()),
        Some(vec!["optional_max_turns".into(), "marked_answers".into()])
    );
    let body = request(Some(vec!["marked_answers".into()]));
    check_capabilities(&body).expect("body");
    assert_eq!(
        known_capabilities(body.capabilities.as_deref()),
        Some(vec!["marked_answers".into()])
    );
}

/// `settle_choices` is accepted in the body and the header and forwarded.
/// The cell reads it at start only, so a run does not keep it in its token.
#[test]
fn settle_choices_is_negotiable_and_not_sealed() {
    use tamma_brain_protocol::{
        check_capabilities, known_capabilities, CAPABILITY_SETTLE_CHOICES, SEALED_STEP_CAPABILITIES,
    };
    assert_eq!(CAPABILITY_SETTLE_CHOICES, "settle_choices");
    assert!(!SEALED_STEP_CAPABILITIES.contains(&CAPABILITY_SETTLE_CHOICES));
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["optional_max_turns, settle_choices"]).expect("merge");
    assert_eq!(
        known_capabilities(req.capabilities.as_deref()),
        Some(vec!["optional_max_turns".into(), "settle_choices".into()])
    );
    let body = request(Some(vec!["settle_choices".into()]));
    check_capabilities(&body).expect("body");
    assert_eq!(
        known_capabilities(body.capabilities.as_deref()),
        Some(vec!["settle_choices".into()])
    );
}

/// Tamma engine 25: `requirements_settled_by` is accepted in the body and
/// the header and forwarded. The cell reads it at start only, so a run does
/// not keep it in its token.
#[test]
fn requirements_settled_by_is_negotiable_and_not_sealed() {
    use tamma_brain_protocol::{
        check_capabilities, known_capabilities, CAPABILITY_REQUIREMENTS_SETTLED_BY,
        SEALED_STEP_CAPABILITIES,
    };
    assert_eq!(
        CAPABILITY_REQUIREMENTS_SETTLED_BY,
        "requirements_settled_by"
    );
    assert!(!SEALED_STEP_CAPABILITIES.contains(&CAPABILITY_REQUIREMENTS_SETTLED_BY));
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["requirements_settled_by"]).expect("merge");
    let body = request(Some(vec!["requirements_settled_by".into()]));
    check_capabilities(&body).expect("body");
    for r in [req, body] {
        assert_eq!(
            known_capabilities(r.capabilities.as_deref()),
            Some(vec!["requirements_settled_by".into()])
        );
    }
}

/// Tamma engine 21 (#871): `git_branch_delete_local`, `forge_pr_comment`
/// and `forge_pr_review_comment` are negotiable in the header and the body
/// and forwarded. Each call needs its own: `git_action`
/// `git.branch.delete.local`, `forge_action` `forge.pr.comment` and
/// `forge.pr.review.comment`. The same keys as a `tracker_action` (an older
/// flow's) need nothing. A `forge_action` with any other `action` is held
/// back whatever the client declares: the gateway cannot say what it needs.
/// None of them is kept in the run token.
#[test]
fn engine_21_calls_need_their_own_capabilities() {
    use tamma_brain_protocol::{
        check_capabilities, known_capabilities, step_capabilities, step_lacks, ExactCall,
        StepExtras, StepLack, CAPABILITY_FORGE_PR_COMMENT, CAPABILITY_FORGE_PR_REVIEW_COMMENT,
        CAPABILITY_GIT_BRANCH_DELETE_LOCAL, KNOWN_CAPABILITIES, SEALED_STEP_CAPABILITIES,
    };
    assert_eq!(
        CAPABILITY_GIT_BRANCH_DELETE_LOCAL,
        "git_branch_delete_local"
    );
    assert_eq!(CAPABILITY_FORGE_PR_COMMENT, "forge_pr_comment");
    assert_eq!(
        CAPABILITY_FORGE_PR_REVIEW_COMMENT,
        "forge_pr_review_comment"
    );
    let caps = [
        CAPABILITY_GIT_BRANCH_DELETE_LOCAL,
        CAPABILITY_FORGE_PR_COMMENT,
        CAPABILITY_FORGE_PR_REVIEW_COMMENT,
    ];
    for c in caps {
        assert!(!SEALED_STEP_CAPABILITIES.contains(&c), "{c}");
    }
    let mut req = request(None);
    merge_header_capabilities_all(
        &mut req,
        ["forge_pr_review_comment, git_branch_delete_local, forge_pr_comment"],
    )
    .expect("merge");
    assert_eq!(
        known_capabilities(req.capabilities.as_deref()),
        Some(vec![
            "git_branch_delete_local".into(),
            "forge_pr_comment".into(),
            "forge_pr_review_comment".into(),
        ])
    );
    let body = request(Some(caps.iter().map(|c| c.to_string()).collect()));
    check_capabilities(&body).expect("body");
    assert_eq!(
        known_capabilities(body.capabilities.as_deref()).map(|c| c.len()),
        Some(3)
    );

    let items = || {
        Some(
            serde_json::from_value(serde_json::json!({"items": {"from": "sample.items"}}))
                .expect("params"),
        )
    };
    let delete = ExactCall::GitAction {
        action_key: "git.branch.delete.local".into(),
        base_ref: None,
        allow_detached: None,
        params: items(),
    };
    let forge = |action: &str| ExactCall::ForgeAction {
        action: action.into(),
        params: items(),
    };
    let tracker = |action: &str| ExactCall::TrackerAction {
        action: action.into(),
        params: items(),
    };
    let none = StepExtras::default();
    assert_eq!(
        step_capabilities(&none, std::slice::from_ref(&delete)),
        vec!["git_branch_delete_local"]
    );
    assert_eq!(
        step_capabilities(&none, &[forge("forge.pr.comment")]),
        vec!["forge_pr_comment"]
    );
    assert_eq!(
        step_capabilities(&none, &[forge("forge.pr.review.comment")]),
        vec!["forge_pr_review_comment"]
    );
    assert_eq!(
        step_capabilities(
            &none,
            &[
                forge("forge.pr.review.comment"),
                delete.clone(),
                forge("forge.pr.comment")
            ]
        ),
        vec![
            "git_branch_delete_local",
            "forge_pr_comment",
            "forge_pr_review_comment"
        ]
    );
    // The older tracker_action form of each key needs none of them.
    for key in [
        "git.branch.delete.local",
        "forge.pr.comment",
        "forge.pr.review.comment",
    ] {
        assert!(
            step_capabilities(&none, &[tracker(key)]).is_empty(),
            "{key}"
        );
        assert_eq!(step_lacks(&none, &[tracker(key)], Some(&[])), None, "{key}");
    }
    let every: Vec<String> = KNOWN_CAPABILITIES.iter().map(|c| c.to_string()).collect();
    let only = |c: &str| vec![c.to_string()];
    assert_eq!(
        step_lacks(
            &none,
            std::slice::from_ref(&delete),
            Some(&only("forge_pr_comment"))
        ),
        Some(StepLack::Capability("git_branch_delete_local"))
    );
    assert_eq!(
        step_lacks(
            &none,
            &[forge("forge.pr.comment")],
            Some(&only("forge_pr_review_comment"))
        ),
        Some(StepLack::Capability("forge_pr_comment"))
    );
    assert_eq!(
        step_lacks(&none, &[forge("forge.pr.review.comment")], None),
        Some(StepLack::Capability("forge_pr_review_comment"))
    );
    assert_eq!(
        step_lacks(
            &none,
            &[
                delete,
                forge("forge.pr.comment"),
                forge("forge.pr.review.comment")
            ],
            Some(&every)
        ),
        None
    );
    // A forge action the gateway does not know: held back from every client.
    assert_eq!(
        step_lacks(&none, &[forge("forge.sample.later")], Some(&every)),
        Some(StepLack::UnknownCall {
            call_type: "forge_action"
        })
    );
    // Another git action key needs nothing new.
    let plain = ExactCall::GitAction {
        action_key: "commit".into(),
        base_ref: None,
        allow_detached: None,
        params: None,
    };
    assert_eq!(step_lacks(&none, &[plain], Some(&[])), None);
}

/// Tamma engine 21 (#876): `red_tests_edited` is negotiable in the header
/// and the body and forwarded as the client sent it, never added. The cell
/// reads it at start only, so it is not kept in the run token.
#[test]
fn red_tests_edited_is_negotiable_and_not_sealed() {
    use tamma_brain_protocol::{
        check_capabilities, known_capabilities, CAPABILITY_RED_TESTS_EDITED,
        SEALED_STEP_CAPABILITIES,
    };
    assert_eq!(CAPABILITY_RED_TESTS_EDITED, "red_tests_edited");
    assert!(!SEALED_STEP_CAPABILITIES.contains(&CAPABILITY_RED_TESTS_EDITED));
    let mut req = request(None);
    merge_header_capabilities_all(&mut req, ["optional_max_turns, red_tests_edited"])
        .expect("merge");
    assert_eq!(
        known_capabilities(req.capabilities.as_deref()),
        Some(vec!["optional_max_turns".into(), "red_tests_edited".into()])
    );
    let body = request(Some(vec!["red_tests_edited".into()]));
    check_capabilities(&body).expect("body");
    assert_eq!(
        known_capabilities(body.capabilities.as_deref()),
        Some(vec!["red_tests_edited".into()])
    );
    // Never added: a client without it is forwarded without it.
    let plain = request(Some(vec!["marked_answers".into()]));
    assert_eq!(
        known_capabilities(plain.capabilities.as_deref()),
        Some(vec!["marked_answers".into()])
    );
}
