//! Capabilities a client may declare in the `x-tamma-client-capabilities` header.

use tamma_brain_protocol::{
    client_declares, merge_header_capabilities_all, IssueContext, StartRunRequest,
    CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_READS_STAGES,
};

fn request(capabilities: Option<Vec<String>>) -> StartRunRequest {
    StartRunRequest {
        workflow_id: "w".into(),
        issue: IssueContext {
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
