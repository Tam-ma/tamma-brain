//! Reduce a verified webhook payload to identifiers, in memory.
//!
//! The payload is deserialised into structs that name only the id fields we
//! keep; serde skips everything else (titles, bodies, comment text, labels,
//! branch names, paths, logins) without copying it anywhere. Every kept
//! string is checked against a strict shape so free text cannot slip
//! through. A parse failure returns [`Unreadable`], which carries nothing
//! from the payload: serde's own error message can quote payload text, so it
//! is dropped unread.

use serde::{de::IgnoredAny, Deserialize};
use tamma_brain_protocol::github::GitHubEvent;

/// Events the app subscribes to, plus the automatic installation events.
pub const EVENTS: [&str; 13] = [
    "issues",
    "issue_comment",
    "sub_issues",
    "issue_dependencies",
    "pull_request",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "check_run",
    "check_suite",
    "workflow_run",
    "installation",
    "installation_repositories",
];

/// At most this many PR numbers / removed repo ids are kept on an event.
const MAX_PULL_NUMBERS: usize = 10;
const MAX_REPOS_REMOVED: usize = 100;

/// The payload could not be read. Deliberately empty.
#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable;

/// A reduced delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reduced {
    pub event: GitHubEvent,
    /// `installation_repositories` `removed`: every removed repo id (the
    /// event itself carries at most 100).
    pub all_repos_removed: Vec<u64>,
}

#[derive(Deserialize)]
struct Id {
    id: u64,
}

#[derive(Deserialize)]
struct Num {
    number: u64,
}

#[derive(Deserialize)]
struct Sha {
    #[serde(default)]
    sha: Option<String>,
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    #[serde(default)]
    pull_request: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct PullRequest {
    number: u64,
    #[serde(default)]
    head: Option<Sha>,
    #[serde(default)]
    merged: Option<bool>,
}

#[derive(Deserialize)]
struct Comment {
    id: u64,
    #[serde(default)]
    pull_request_review_id: Option<u64>,
}

#[derive(Deserialize)]
struct Thread {
    #[serde(default)]
    node_id: Option<String>,
}

#[derive(Deserialize)]
struct Check {
    id: u64,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    head_sha: Option<String>,
    #[serde(default)]
    check_suite: Option<Id>,
    #[serde(default)]
    workflow_id: Option<u64>,
    #[serde(default)]
    pull_requests: Vec<Num>,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(default)]
    action: Option<String>,
    installation: Id,
    #[serde(default)]
    repository: Option<Id>,
    #[serde(default)]
    sender: Option<Id>,
    #[serde(default)]
    issue: Option<Issue>,
    #[serde(default)]
    pull_request: Option<PullRequest>,
    #[serde(default)]
    comment: Option<Comment>,
    #[serde(default)]
    review: Option<Id>,
    #[serde(default)]
    thread: Option<Thread>,
    #[serde(default)]
    check_run: Option<Check>,
    #[serde(default)]
    check_suite: Option<Check>,
    #[serde(default)]
    workflow_run: Option<Check>,
    #[serde(default)]
    assignee: Option<Id>,
    #[serde(default)]
    parent_issue: Option<Num>,
    #[serde(default)]
    parent_issue_repo: Option<Id>,
    #[serde(default)]
    sub_issue: Option<Num>,
    #[serde(default)]
    sub_issue_repo: Option<Id>,
    #[serde(default)]
    blocked_issue: Option<Num>,
    #[serde(default)]
    blocked_issue_repo: Option<Id>,
    #[serde(default)]
    blocking_issue: Option<Num>,
    #[serde(default)]
    blocking_issue_repo: Option<Id>,
    #[serde(default)]
    repositories_removed: Vec<Id>,
}

/// `[a-z_]{1,40}`: GitHub's action / status / conclusion vocabulary.
fn word(s: Option<String>) -> Option<String> {
    s.filter(|s| {
        (1..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    })
}

/// A commit SHA: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
fn sha(s: Option<String>) -> Option<String> {
    s.filter(|s| {
        (s.len() == 40 || s.len() == 64)
            && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// A GraphQL node id: `[A-Za-z0-9_=-]{1,128}`.
fn node_id(s: Option<String>) -> Option<String> {
    s.filter(|s| {
        (1..=128).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'=' | b'-'))
    })
}

/// Whether an `X-GitHub-Event` value is one we handle.
pub fn is_handled(event: &str) -> bool {
    EVENTS.contains(&event)
}

/// Reduce a payload of a handled event (see [`is_handled`]).
pub fn reduce(
    event: &str,
    delivery_id: &str,
    body: &[u8],
    received_at_ms: u64,
) -> Result<Reduced, Unreadable> {
    let p: Payload = serde_json::from_slice(body).map_err(|_| Unreadable)?;
    let mut e = GitHubEvent {
        delivery_id: delivery_id.to_string(),
        installation_id: p.installation.id,
        repo_id: p.repository.as_ref().map(|r| r.id),
        event: event.to_string(),
        action: word(p.action),
        sender_id: p.sender.map(|s| s.id),
        received_at_ms,
        ..GitHubEvent::default()
    };
    let assigned = matches!(e.action.as_deref(), Some("assigned" | "unassigned"));
    let mut all_repos_removed = Vec::new();
    match event {
        "issues" => {
            e.number = p.issue.map(|i| i.number);
            if assigned {
                e.assignee_id = p.assignee.map(|a| a.id);
            }
        }
        "issue_comment" => {
            if let Some(i) = p.issue {
                e.number = Some(i.number);
                e.on_pull_request = Some(i.pull_request.is_some());
            }
            e.comment_id = p.comment.map(|c| c.id);
        }
        "pull_request"
        | "pull_request_review"
        | "pull_request_review_comment"
        | "pull_request_review_thread" => {
            if let Some(pr) = p.pull_request {
                e.number = Some(pr.number);
                e.head_sha = sha(pr.head.and_then(|h| h.sha));
                if event == "pull_request" && e.action.as_deref() == Some("closed") {
                    e.merged = pr.merged;
                }
            }
            match event {
                "pull_request" if assigned => e.assignee_id = p.assignee.map(|a| a.id),
                "pull_request_review" => e.review_id = p.review.map(|r| r.id),
                "pull_request_review_comment" => {
                    if let Some(c) = p.comment {
                        e.comment_id = Some(c.id);
                        e.review_id = c.pull_request_review_id;
                    }
                }
                "pull_request_review_thread" => {
                    e.thread_node_id = node_id(p.thread.and_then(|t| t.node_id));
                }
                _ => {}
            }
        }
        "check_run" | "check_suite" | "workflow_run" => {
            let c = match event {
                "check_run" => p.check_run,
                "check_suite" => p.check_suite,
                _ => p.workflow_run,
            };
            if let Some(c) = c {
                match event {
                    "check_run" => {
                        e.check_run_id = Some(c.id);
                        e.check_suite_id = c.check_suite.map(|s| s.id);
                    }
                    "check_suite" => e.check_suite_id = Some(c.id),
                    _ => {
                        e.workflow_run_id = Some(c.id);
                        e.workflow_id = c.workflow_id;
                    }
                }
                e.status = word(c.status);
                e.conclusion = word(c.conclusion);
                e.head_sha = sha(c.head_sha);
                e.pull_numbers = c
                    .pull_requests
                    .iter()
                    .take(MAX_PULL_NUMBERS)
                    .map(|n| n.number)
                    .collect();
            }
        }
        "sub_issues" => {
            // GitHub names the repo of whichever issue is not in `repository`.
            e.parent_number = p.parent_issue.map(|i| i.number);
            e.parent_repo_id = p.parent_issue_repo.map(|r| r.id).or(e.repo_id);
            e.sub_number = p.sub_issue.map(|i| i.number);
            e.sub_repo_id = p.sub_issue_repo.map(|r| r.id).or(e.repo_id);
        }
        "issue_dependencies" => {
            e.blocked_number = p.blocked_issue.map(|i| i.number);
            e.blocked_repo_id = p.blocked_issue_repo.map(|r| r.id).or(e.repo_id);
            e.blocking_number = p.blocking_issue.map(|i| i.number);
            e.blocking_repo_id = p.blocking_issue_repo.map(|r| r.id).or(e.repo_id);
        }
        "installation_repositories" => {
            all_repos_removed = p.repositories_removed.iter().map(|r| r.id).collect();
            e.repos_removed = all_repos_removed
                .iter()
                .take(MAX_REPOS_REMOVED)
                .copied()
                .collect();
        }
        _ => {}
    }
    Ok(Reduced {
        event: e,
        all_repos_removed,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SECRET_TEXT: &str = "CANARY-do-not-store-7f3a";

    fn run(event: &str, v: serde_json::Value) -> GitHubEvent {
        reduce(event, "d-1", v.to_string().as_bytes(), 5)
            .expect("reduce")
            .event
    }

    fn common() -> serde_json::Value {
        json!({
            "installation": {"id": 11, "account": {"login": SECRET_TEXT}},
            "repository": {"id": 22, "name": SECRET_TEXT, "full_name": SECRET_TEXT, "owner": {"login": SECRET_TEXT}},
            "sender": {"id": 33, "login": SECRET_TEXT},
        })
    }

    fn with(mut base: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
        let (Some(b), Some(x)) = (base.as_object_mut(), extra.as_object()) else {
            panic!("objects");
        };
        for (k, v) in x {
            b.insert(k.clone(), v.clone());
        }
        base
    }

    fn assert_clean(e: &GitHubEvent) {
        let s = serde_json::to_string(e).expect("json");
        assert!(!s.contains(SECRET_TEXT), "content leaked into {s}");
        assert!(!s.contains("feature/"), "branch leaked into {s}");
    }

    #[test]
    fn issue_assigned_keeps_ids_only() {
        let e = run(
            "issues",
            with(
                common(),
                json!({"action": "assigned",
                       "issue": {"number": 7, "title": SECRET_TEXT, "body": SECRET_TEXT,
                                 "labels": [{"name": SECRET_TEXT}], "user": {"login": SECRET_TEXT}},
                       "assignee": {"id": 44, "login": SECRET_TEXT}}),
            ),
        );
        assert_eq!(
            (
                e.installation_id,
                e.repo_id,
                e.number,
                e.assignee_id,
                e.sender_id
            ),
            (11, Some(22), Some(7), Some(44), Some(33))
        );
        assert_eq!(e.action.as_deref(), Some("assigned"));
        assert_eq!(e.received_at_ms, 5);
        assert_clean(&e);
    }

    #[test]
    fn comments_reviews_and_threads() {
        let c = run(
            "issue_comment",
            with(
                common(),
                json!({"action": "created",
                       "issue": {"number": 3, "pull_request": {"url": SECRET_TEXT}, "title": SECRET_TEXT},
                       "comment": {"id": 55, "body": SECRET_TEXT}}),
            ),
        );
        assert_eq!(
            (c.number, c.comment_id, c.on_pull_request),
            (Some(3), Some(55), Some(true))
        );
        assert_clean(&c);

        let sha = "a".repeat(40);
        let pr = json!({"number": 9, "title": SECRET_TEXT, "body": SECRET_TEXT,
                        "head": {"sha": sha, "ref": "feature/secret"}, "base": {"ref": "main"},
                        "merged": true});
        let r = run(
            "pull_request_review",
            with(
                common(),
                json!({"action": "submitted", "pull_request": pr, "review": {"id": 66, "body": SECRET_TEXT}}),
            ),
        );
        assert_eq!((r.number, r.review_id), (Some(9), Some(66)));
        assert_eq!(r.head_sha.as_deref(), Some(sha.as_str()));
        assert_eq!(r.merged, None, "merged is only kept on pull_request closed");
        assert_clean(&r);

        let rc = run(
            "pull_request_review_comment",
            with(
                common(),
                json!({"action": "created", "pull_request": pr,
                                  "comment": {"id": 77, "pull_request_review_id": 66, "body": SECRET_TEXT,
                                              "path": SECRET_TEXT, "diff_hunk": SECRET_TEXT}}),
            ),
        );
        assert_eq!((rc.comment_id, rc.review_id), (Some(77), Some(66)));
        assert_clean(&rc);

        let t = run(
            "pull_request_review_thread",
            with(
                common(),
                json!({"action": "resolved", "pull_request": pr,
                                  "thread": {"node_id": "PRRT_kwDOAbc123", "comments": [{"body": SECRET_TEXT, "path": SECRET_TEXT}]}}),
            ),
        );
        assert_eq!(t.thread_node_id.as_deref(), Some("PRRT_kwDOAbc123"));
        assert_eq!(t.action.as_deref(), Some("resolved"));
        assert_clean(&t);

        let closed = run(
            "pull_request",
            with(common(), json!({"action": "closed", "pull_request": pr})),
        );
        assert_eq!(closed.merged, Some(true));
        assert_clean(&closed);
    }

    #[test]
    fn checks_and_workflow_runs() {
        let sha = "b".repeat(40);
        let cr = run(
            "check_run",
            with(
                common(),
                json!({"action": "completed",
                "check_run": {"id": 1, "name": SECRET_TEXT, "status": "completed", "conclusion": "failure",
                              "head_sha": sha, "output": {"title": SECRET_TEXT, "summary": SECRET_TEXT},
                              "check_suite": {"id": 2, "head_branch": "feature/secret"},
                              "pull_requests": [{"number": 4, "head": {"ref": "feature/secret"}}]}}),
            ),
        );
        assert_eq!((cr.check_run_id, cr.check_suite_id), (Some(1), Some(2)));
        assert_eq!(cr.conclusion.as_deref(), Some("failure"));
        assert_eq!(cr.pull_numbers, vec![4]);
        assert_clean(&cr);

        let wr = run(
            "workflow_run",
            with(
                common(),
                json!({"action": "completed",
                "workflow_run": {"id": 8, "workflow_id": 9, "name": SECRET_TEXT, "display_title": SECRET_TEXT,
                                 "head_branch": "feature/secret", "head_sha": sha, "status": "completed",
                                 "conclusion": "success", "pull_requests": []},
                "workflow": {"name": SECRET_TEXT, "path": SECRET_TEXT}}),
            ),
        );
        assert_eq!((wr.workflow_run_id, wr.workflow_id), (Some(8), Some(9)));
        assert_eq!(wr.conclusion.as_deref(), Some("success"));
        assert_clean(&wr);

        let cs = run(
            "check_suite",
            with(
                common(),
                json!({"action": "completed",
                "check_suite": {"id": 2, "head_branch": "feature/secret", "head_sha": sha, "status": "completed", "conclusion": "neutral"}}),
            ),
        );
        assert_eq!(cs.check_suite_id, Some(2));
        assert_clean(&cs);
    }

    #[test]
    fn sub_issues_and_dependencies_name_both_issues() {
        let s = run(
            "sub_issues",
            with(
                common(),
                json!({"action": "sub_issue_added",
                "parent_issue_id": 100, "parent_issue": {"number": 1, "title": SECRET_TEXT},
                "sub_issue_id": 200, "sub_issue": {"number": 2, "body": SECRET_TEXT},
                "sub_issue_repo": {"id": 23, "name": SECRET_TEXT}}),
            ),
        );
        assert_eq!(
            (
                s.parent_number,
                s.parent_repo_id,
                s.sub_number,
                s.sub_repo_id
            ),
            (Some(1), Some(22), Some(2), Some(23))
        );
        assert_eq!(s.number, None);
        assert_clean(&s);

        let d = run(
            "issue_dependencies",
            with(
                common(),
                json!({"action": "blocked_by_added",
                "blocked_issue": {"number": 5, "title": SECRET_TEXT},
                "blocking_issue": {"number": 6, "title": SECRET_TEXT},
                "blocking_issue_repo": {"id": 24}}),
            ),
        );
        assert_eq!(
            (
                d.blocked_number,
                d.blocked_repo_id,
                d.blocking_number,
                d.blocking_repo_id
            ),
            (Some(5), Some(22), Some(6), Some(24))
        );
        assert_clean(&d);
    }

    #[test]
    fn installation_repositories_keep_every_removed_id() {
        let removed: Vec<_> = (0..150)
            .map(|i| json!({"id": i, "full_name": SECRET_TEXT}))
            .collect();
        let r = reduce(
            "installation_repositories",
            "d",
            with(common(), json!({"action": "removed", "repositories_removed": removed, "repositories_added": []}))
                .to_string()
                .as_bytes(),
            1,
        )
        .expect("reduce");
        assert_eq!(r.all_repos_removed.len(), 150);
        assert_eq!(r.event.repos_removed.len(), 100);
        assert_clean(&r.event);
    }

    #[test]
    fn free_text_in_id_shaped_fields_is_dropped() {
        let e = run(
            "check_run",
            with(
                common(),
                json!({"action": SECRET_TEXT,
                "check_run": {"id": 1, "status": SECRET_TEXT, "conclusion": "Fail ure",
                              "head_sha": SECRET_TEXT}}),
            ),
        );
        assert_eq!(
            (e.action, e.status, e.conclusion, e.head_sha),
            (None, None, None, None)
        );
        let t = run(
            "pull_request_review_thread",
            with(
                common(),
                json!({"action": "resolved", "thread": {"node_id": "has space <script>"}}),
            ),
        );
        assert_eq!(t.thread_node_id, None);
    }

    #[test]
    fn unreadable_payloads_carry_nothing() {
        for body in [
            b"not json".as_slice(),
            br#"{"installation": {"id": "CANARY-do-not-store-7f3a"}}"#,
            br#"{"repository": {"id": 1}}"#,
            br#"{"installation": {"id": 1}, "issue": {"number": "CANARY-do-not-store-7f3a"}}"#,
        ] {
            assert_eq!(reduce("issues", "d", body, 0), Err(Unreadable));
        }
    }
}
