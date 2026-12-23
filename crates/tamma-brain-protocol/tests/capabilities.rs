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

/// Desktop's full set: every header capability (engine 16's
/// `release_publish` included) and the body-only `acceptance` and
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
        for_each_flows, stage_prompts, data_calls, release_publish";
    const BODY_ONLY: [&str; 2] = ["acceptance", "file_issue"];
    let header: Vec<&str> = HEADER.split(',').map(str::trim).collect();
    let total = header.len() + BODY_ONLY.len();
    assert_eq!(total, 11);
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
