//! Tamma Desktop GitHub App: webhook, install flow, bindings and the event
//! queue, against a loopback fake of GitHub.

mod common;

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode};
use common::{github::*, Harness, Options};
use serde_json::json;
use tamma_brain_core::github::InMemoryGitHubStore;
use tamma_brain_server::github::client::Secret;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_endpoint_fails_closed_until_configured() {
    let h = Harness::new();
    let c = h.client("t1", "s1").await;
    let r = hook(&h, "issues", &delivery(), &issue_event(1, 2, 3)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    let r = seat_get(&c, "/v2/github/install", true).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    let r = h
        .get("/v2/github/callback?code=x&state=y&installation_id=1")
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(&r).contains("Couldn't confirm this installation"));
    let r = bind(&c, 1, 2).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    // The queue itself needs no GitHub secrets.
    let r = poll(&c, "").await;
    assert_eq!(r.body["events"], json!([]));
    assert_eq!(r.body["gap"], json!(false));
}

/// A signed payload that names a key twice is refused (`400`,
/// `duplicate_key`) after the signature check and before anything reads
/// it: the delivery id is not used up, so GitHub's redelivery of a good
/// payload still goes through. An unsigned one is still `401`.
#[tokio::test]
async fn webhook_refuses_a_repeated_key_after_the_signature() {
    let (h, _) = harness().await;
    let good = issue_event(INSTALLATION, REPO, 1).to_string();
    let twice = good.replacen("\"installation\":{", "\"installation\":{\"id\":1,", 1);
    assert_ne!(twice, good, "the installation object comes first");
    let id = delivery();
    let r = hook_raw(&h, "issues", &id, twice.as_bytes(), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    let r = hook_raw(
        &h,
        "issues",
        &id,
        twice.as_bytes(),
        Some(sign(twice.as_bytes(), WEBHOOK_SECRET)),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(
        r.body["message"], "bad request: duplicate_key",
        "{}",
        r.body
    );
    let r = hook_raw(
        &h,
        "issues",
        &id,
        good.as_bytes(),
        Some(sign(good.as_bytes(), WEBHOOK_SECRET)),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.body);
}

#[tokio::test]
async fn webhook_checks_the_signature_first_and_rejects_replays() {
    let (h, _) = harness().await;
    let body = issue_event(INSTALLATION, REPO, 1).to_string();
    let id = delivery();
    // Missing, malformed, wrong-secret and wrong-body signatures.
    for sig in [
        None,
        Some("sha256=zz".to_string()),
        Some(sign(body.as_bytes(), "another-secret")),
        Some(sign(b"other body", WEBHOOK_SECRET)),
        Some(sign(body.as_bytes(), WEBHOOK_SECRET).replace("sha256=", "sha1=")),
    ] {
        let r = hook_raw(&h, "issues", &id, body.as_bytes(), sig).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    }
    // Garbage that is validly signed is refused without echoing it.
    let junk = format!("{{\"installation\": {{\"id\": \"{CANARY}\"}}}}");
    let r = hook_raw(
        &h,
        "issues",
        &delivery(),
        junk.as_bytes(),
        Some(sign(junk.as_bytes(), WEBHOOK_SECRET)),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(!text(&r).contains(CANARY));
    // A bad delivery id.
    let r = hook_raw(
        &h,
        "issues",
        "not a guid!",
        body.as_bytes(),
        Some(sign(body.as_bytes(), WEBHOOK_SECRET)),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // First delivery accepted, the replay refused.
    let r = hook_raw(
        &h,
        "issues",
        &id,
        body.as_bytes(),
        Some(sign(body.as_bytes(), WEBHOOK_SECRET)),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.body);
    let r = hook_raw(
        &h,
        "issues",
        &id,
        body.as_bytes(),
        Some(sign(body.as_bytes(), WEBHOOK_SECRET)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    // ping and events we do not handle.
    let r = hook(
        &h,
        "ping",
        &delivery(),
        &json!({"zen": CANARY, "hook_id": 1}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = hook(&h, "push", &delivery(), &json!({"installation": {"id": 1}})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(r.body["status"], "ignored");
}

#[tokio::test]
async fn rotation_accepts_the_previous_secret() {
    let (fake, base) = spawn_fake().await;
    drop(fake);
    let mut s = configured(&base, Arc::new(InMemoryGitHubStore::default()));
    s.webhook_secrets = vec![Secret::new("new-secret"), Secret::new(WEBHOOK_SECRET)];
    let h = Harness::with(Options {
        github: s,
        ..Options::default()
    });
    let body = issue_event(1, 2, 3).to_string();
    for secret in ["new-secret", WEBHOOK_SECRET] {
        let r = hook_raw(
            &h,
            "issues",
            &delivery(),
            body.as_bytes(),
            Some(sign(body.as_bytes(), secret)),
        )
        .await;
        assert_eq!(r.status, StatusCode::ACCEPTED);
    }
}

#[tokio::test]
async fn install_link_bind_and_receive_ids_only() {
    let (h, fake) = harness().await;
    let a = h.client("t1", "s1").await;
    let b = h.client("t1", "s2").await;
    let outsider = h.client("t2", "s9").await;

    // Without JSON the install endpoint redirects to GitHub.
    let r = seat_get(&a, "/v2/github/install", false).await;
    assert_eq!(r.status, StatusCode::FOUND);
    let loc = r.headers["location"].to_str().expect("location");
    assert!(loc.contains("/apps/tamma-desktop-test/installations/new?state="));

    // Binding before the installation is linked is refused.
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );

    // The callback links nothing: it redirects the ticket to Desktop's
    // loopback port, privately.
    let state = start(&a, Some(PORT)).await;
    let cb = callback(&h, "good", INSTALLATION, &state).await;
    assert_eq!(cb.status, StatusCode::FOUND, "{}", text(&cb));
    assert_eq!(cb.headers["referrer-policy"], "no-referrer");
    assert_eq!(cb.headers["cache-control"], "no-store");
    let ticket = ticket_of(&cb).expect("ticket");
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        seat_get(&a, "/v2/github/installations", false).await.body["installation_ids"],
        json!([])
    );
    // Only the seat that started the flow can confirm, once.
    assert_eq!(
        confirm(&outsider, &ticket).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        confirm(&a, &ticket).await.status,
        StatusCode::NOT_FOUND,
        "the ticket was spent"
    );
    let state = start(&a, Some(PORT)).await;
    let ticket = ticket_of(&callback(&h, "good", INSTALLATION, &state).await).expect("ticket");
    assert_eq!(
        confirm(&b, &ticket).await.status,
        StatusCode::FORBIDDEN,
        "another seat of the tenant"
    );
    let state = start(&a, Some(PORT)).await;
    let ticket = ticket_of(&callback(&h, "good", INSTALLATION, &state).await).expect("ticket");
    let r = confirm(&a, &ticket.to_lowercase().replace('-', " ")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["installation_id"], json!(INSTALLATION));
    assert_eq!(r.body["repo_ids"], json!([REPO, REPO_2]));
    assert_eq!(
        fake.calls.lock().expect("lock").revoked_user_tokens,
        vec![USER_TOKEN.to_string(); 3],
        "the user token is revoked right after the check"
    );

    // Every seat of the tenant sees the linked installation; others do not.
    for (c, want) in [
        (&a, json!([INSTALLATION])),
        (&b, json!([INSTALLATION])),
        (&outsider, json!([])),
    ] {
        let r = seat_get(c, "/v2/github/installations", false).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["installation_ids"], want);
    }

    // Any seat of the tenant can bind; GitHub confirms the repo.
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        bind(&b, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        bind(&a, INSTALLATION, 9_999).await.status,
        StatusCode::NOT_FOUND
    );
    // Another tenant has not linked the installation.
    assert_eq!(
        bind(&outsider, INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        bind(&a, OTHER_INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );
    {
        let calls = fake.calls.lock().expect("lock");
        assert_eq!(calls.bad_jwts, 0);
        // 9_999 is not among the user's repos: refused before calling GitHub.
        assert_eq!(calls.installation_tokens, 2);
        assert_eq!(calls.revoked_installation_tokens, 2);
    }

    let r = hook(
        &h,
        "issues",
        &delivery(),
        &issue_event(INSTALLATION, REPO, 7),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.body);
    // An unbound repo reaches nobody.
    hook(
        &h,
        "issues",
        &delivery(),
        &issue_event(INSTALLATION, REPO_2, 8),
    )
    .await;

    for c in [&a, &b] {
        let r = poll(c, "").await;
        assert!(
            !text(&r).contains(CANARY),
            "content reached the queue: {}",
            r.body
        );
        let events = r.body["events"].as_array().expect("events");
        assert_eq!(events.len(), 1, "{}", r.body);
        let e = &events[0];
        assert_eq!(e["event"], "issues");
        assert_eq!(e["action"], "assigned");
        assert_eq!(
            (
                e["installation_id"].as_u64(),
                e["repo_id"].as_u64(),
                e["number"].as_u64()
            ),
            (Some(INSTALLATION), Some(REPO), Some(7))
        );
        assert_eq!(e["assignee_id"], json!(GITHUB_USER));
        assert_eq!(e["seq"], r.body["cursor"]);
        // Acknowledge: the event is gone.
        let cursor = r.body["cursor"].as_str().expect("cursor").to_string();
        let r = poll(c, &cursor).await;
        assert_eq!(r.body["events"], json!([]));
        assert_eq!(r.body["cursor"], json!(cursor));
    }
    assert_eq!(poll(&outsider, "").await.body["events"], json!([]));

    // Unbinding stops delivery to that seat only.
    let r = seat_delete(
        &b,
        &format!("/v2/github/bindings?installation_id={INSTALLATION}&repo_id={REPO}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["bound"], json!(false));
    hook(
        &h,
        "issues",
        &delivery(),
        &issue_event(INSTALLATION, REPO, 9),
    )
    .await;
    assert_eq!(
        poll(&a, "").await.body["events"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(poll(&b, "").await.body["events"], json!([]));
}

#[tokio::test]
async fn callback_refuses_spoofed_or_reused_links() {
    let (h, fake) = harness().await;
    let a = h.client("t1", "s1").await;

    // An installation the GitHub user cannot access is not linked, and the
    // token is still revoked.
    let r = connect(&a, "good", OTHER_INSTALLATION).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", text(&r));
    assert!(text(&r).contains("Couldn't confirm this installation"));
    assert_eq!(
        fake.calls.lock().expect("lock").revoked_user_tokens.len(),
        1
    );
    assert_eq!(
        bind(&a, OTHER_INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );

    // A bad code links nothing.
    let r = connect(&a, "bad", INSTALLATION).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );

    // A made-up or reused state links nothing.
    let r = h
        .get(&format!(
            "/v2/github/callback?code=good&installation_id={INSTALLATION}&state=forged"
        ))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = seat_get(&a, "/v2/github/install", true).await;
    let state = r.body["install_url"]
        .as_str()
        .expect("url")
        .split("state=")
        .nth(1)
        .expect("state")
        .to_string();
    let url = format!("/v2/github/callback?code=good&installation_id={INSTALLATION}&setup_action=install&state={state}");
    assert_eq!(h.get(&url).await.status, StatusCode::OK);
    let r = h.get(&url).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(text(&r).contains("expired or was already used"));

    // A state expires after 10 minutes.
    let r = seat_get(&a, "/v2/github/install", true).await;
    let state = r.body["install_url"]
        .as_str()
        .expect("url")
        .split("state=")
        .nth(1)
        .expect("state")
        .to_string();
    h.advance(10 * 60_000 + 1);
    let r = h
        .get(&format!(
            "/v2/github/callback?code=good&installation_id={INSTALLATION}&state={state}"
        ))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // An install request awaiting an org owner's approval.
    let r = seat_get(&a.refreshed(), "/v2/github/install", true).await;
    let state = r.body["install_url"]
        .as_str()
        .expect("url")
        .split("state=")
        .nth(1)
        .expect("state")
        .to_string();
    let r = h
        .get(&format!(
            "/v2/github/callback?setup_action=request&state={state}"
        ))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(text(&r).contains("Installation requested"));
}

#[tokio::test]
async fn uninstall_and_removed_repos_clean_up_bindings() {
    let (h, _) = harness().await;
    let a = h.client("t1", "s1").await;
    assert_eq!(
        connect(&a, "good", INSTALLATION).await.status,
        StatusCode::OK
    );
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        bind(&a, INSTALLATION, REPO_2).await.status,
        StatusCode::CREATED
    );

    // REPO_2 leaves the installation: the seat hears it, then the binding goes.
    let r = hook(
        &h,
        "installation_repositories",
        &delivery(),
        &json!({"action": "removed", "installation": {"id": INSTALLATION},
                "repositories_added": [], "repositories_removed": [{"id": REPO_2, "full_name": CANARY}],
                "sender": {"id": 1}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let r = poll(&a, "").await;
    assert_eq!(r.body["events"][0]["event"], "installation_repositories");
    assert_eq!(r.body["events"][0]["repos_removed"], json!([REPO_2]));
    let cursor = r.body["cursor"].as_str().expect("cursor").to_string();
    hook(
        &h,
        "issues",
        &delivery(),
        &issue_event(INSTALLATION, REPO_2, 1),
    )
    .await;
    assert_eq!(poll(&a, &cursor).await.body["events"], json!([]));

    // Uninstall: the seat hears it, then every binding and the link go.
    hook(
        &h,
        "installation",
        &delivery(),
        &json!({"action": "deleted", "installation": {"id": INSTALLATION, "account": {"login": CANARY}}, "sender": {"id": 1}}),
    )
    .await;
    let r = poll(&a, &cursor).await;
    assert_eq!(r.body["events"][0]["event"], "installation");
    assert_eq!(r.body["events"][0]["action"], "deleted");
    let cursor = r.body["cursor"].as_str().expect("cursor").to_string();
    hook(
        &h,
        "issues",
        &delivery(),
        &issue_event(INSTALLATION, REPO, 1),
    )
    .await;
    assert_eq!(poll(&a, &cursor).await.body["events"], json!([]));
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );
    let r = seat_get(&a, "/v2/github/installations", false).await;
    assert_eq!(r.body["installation_ids"], json!([]));
}

#[tokio::test]
async fn long_poll_wakes_when_an_event_arrives() {
    let (h, _) = harness().await;
    let a = h.client("t1", "s1").await;
    assert_eq!(
        connect(&a, "good", INSTALLATION).await.status,
        StatusCode::OK
    );
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
    let started = std::time::Instant::now();
    let (r, _) = tokio::join!(seat_get(&a, "/v2/events?wait=20", false), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        hook(
            &h,
            "issues",
            &delivery(),
            &issue_event(INSTALLATION, REPO, 3),
        )
        .await
    });
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["events"][0]["number"], json!(3));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // An empty queue holds for `wait` seconds.
    let started = std::time::Instant::now();
    let cursor = r.body["cursor"].as_str().expect("cursor").to_string();
    let r = seat_get(&a, &format!("/v2/events?cursor={cursor}&wait=1"), false).await;
    assert_eq!(r.body["events"], json!([]));
    assert!(started.elapsed() >= Duration::from_millis(900));
    // Bad cursors are refused; the endpoint needs a seat.
    assert_eq!(
        seat_get(&a, "/v2/events?cursor=-1&wait=0", false)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(h.get("/v2/events").await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn full_queue_reports_a_gap() {
    let (h, _) = harness().await;
    let a = h.client("t1", "s1").await;
    connect(&a, "good", INSTALLATION).await;
    bind(&a, INSTALLATION, REPO).await;
    for n in 0..(tamma_brain_protocol::github::QUEUE_CAP as u64 + 5) {
        hook(
            &h,
            "issues",
            &delivery(),
            &issue_event(INSTALLATION, REPO, n),
        )
        .await;
    }
    let r = poll(&a, "").await;
    assert_eq!(r.body["gap"], json!(true));
    assert_eq!(r.body["events"].as_array().map(Vec::len), Some(100));
    assert_eq!(
        r.body["events"][0]["number"],
        json!(5),
        "the oldest were dropped"
    );
    let cursor = r.body["cursor"].as_str().expect("cursor").to_string();
    let r = poll(&a, &cursor).await;
    assert_eq!(
        r.body["gap"],
        json!(false),
        "the gap is acknowledged with the cursor"
    );
}

#[tokio::test]
async fn seat_erasure_removes_github_state() {
    let (h, _) = harness().await;
    let a = h.client("t1", "s1").await;
    connect(&a, "good", INSTALLATION).await;
    bind(&a, INSTALLATION, REPO).await;
    hook(
        &h,
        "issues",
        &delivery(),
        &issue_event(INSTALLATION, REPO, 1),
    )
    .await;
    let r = h
        .admin(
            Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "t1", "seat_id": "s1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let store = h.state.github.store();
    let seat = tamma_brain_core::github::SeatRef::new("t1", "s1").expect("seat");
    assert!(store
        .read(&seat, 0, 10, h.now())
        .expect("read")
        .events
        .is_empty());
    assert!(store
        .repo_seats(INSTALLATION, REPO, h.now())
        .expect("seats")
        .is_empty());
    assert!(!store.is_linked(INSTALLATION, "t1").expect("linked"));
}

/// Disconnecting deletes what this seat connected; another account's
/// connection to the same installation stays.
#[tokio::test]
async fn disconnecting_deletes_the_link_the_bindings_and_the_queue() {
    let (h, _) = harness().await;
    let a = h.client("t1", "s1").await;
    let mate = h.client("t1", "s2").await;
    let b = h.client("t2", "s1").await;
    for c in [&a, &b] {
        connect(c, "good", INSTALLATION).await;
        assert_eq!(
            bind(c, INSTALLATION, REPO).await.status,
            StatusCode::CREATED
        );
    }
    let event = issue_event(INSTALLATION, REPO, 1);
    hook(&h, "issues", &delivery(), &event).await;
    let store = h.state.github.store();

    // A colleague who did not connect it takes only their own things away.
    let r = seat_delete(&mate, "/v2/github/installations").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(store.is_linked(INSTALLATION, "t1").expect("linked"));

    for _ in 0..2 {
        let r = seat_delete(&a, "/v2/github/installations").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        // `logged` is the edge router's to set.
        assert_eq!(
            r.body,
            json!({"disconnected": true, "tenant_id": "t1", "seat_id": "s1"})
        );
    }
    assert!(!store.is_linked(INSTALLATION, "t1").expect("linked"));
    assert!(!store.link_allows(INSTALLATION, "t1", REPO).expect("allows"));
    assert_eq!(poll(&a, "").await.body["events"], json!([]));
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );
    assert!(store.is_linked(INSTALLATION, "t2").expect("linked"));
    assert_eq!(
        poll(&b, "").await.body["events"].as_array().map(Vec::len),
        Some(1)
    );
    // Connecting again works.
    connect(&a, "good", INSTALLATION).await;
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
}

/// On the user's own account no repo numbers are kept with the link. An
/// organization's installation, or someone else's account, keeps the list.
#[tokio::test]
async fn no_repo_list_is_kept_for_the_users_own_account() {
    for (account, own) in [
        ((GITHUB_USER, "User"), true),
        ((GITHUB_USER, "Organization"), false),
        ((GITHUB_USER + 1, "User"), false),
    ] {
        let (h, fake) = harness().await;
        *fake.account.lock().expect("lock") = account;
        *fake.user_repos.lock().expect("lock") = vec![REPO];
        let a = h.client("t1", "s1").await;
        connect(&a, "good", INSTALLATION).await;
        let link = h
            .state
            .github
            .store()
            .installation_links(INSTALLATION)
            .expect("links")
            .remove(0);
        assert_eq!((link.own_account, link.repo_ids.is_empty()), (own, own));
        assert_eq!(
            bind(&a, INSTALLATION, REPO).await.status,
            StatusCode::CREATED
        );
        // Another repo of the installation: the owner's for sure.
        let other = bind(&a, INSTALLATION, REPO_2).await.status;
        let want = if own {
            StatusCode::CREATED
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(other, want);
    }
}

/// The clean-up removes links nobody used for 30 days, links to
/// installations GitHub no longer knows and repos no longer in one, and
/// only when told to.
#[tokio::test]
async fn cleanup_removes_idle_and_uninstalled_links() {
    use tamma_brain_core::github::{InstallationLink, SeatRef, LINK_IDLE_MS};
    use tamma_brain_server::github::cleanup::{check_links, Mode, Report};
    let (h, fake) = harness().await;
    let store = h.state.github.store();
    let now = h.now();
    let link = |inst: u64, tenant: &str, at: u64| {
        let link = InstallationLink {
            seat: SeatRef::new(tenant, "s").expect("seat"),
            github_user_id: 1,
            linked_at_ms: at,
            repo_ids: vec![REPO, 3_333],
            own_account: false,
        };
        store.link_installation(inst, &link).expect("link");
    };
    let long_ago = now - LINK_IDLE_MS;
    link(INSTALLATION, "live", now);
    link(INSTALLATION, "idle", long_ago);
    link(INSTALLATION, "renewed", long_ago);
    let seat = SeatRef::new("renewed", "s").expect("seat");
    store
        .bind_repo(INSTALLATION, REPO, &seat, now)
        .expect("bind");
    link(OTHER_INSTALLATION, "uninstalled", now);
    let linked = |inst: u64, tenant: &str| store.is_linked(inst, tenant).expect("linked");
    let settings = &h.state.github.settings;

    let expected = Report {
        links: 4,
        idle: 1,
        gone: 1,
        repos_gone: 1,
        unused_days: vec![30, 0, 0, 0],
        ..Report::default()
    };
    let r = check_links(settings, now, Mode::Report)
        .await
        .expect("check");
    assert_eq!(r, expected);
    assert!(linked(INSTALLATION, "idle") && linked(OTHER_INSTALLATION, "uninstalled"));

    // GitHub's "no such installation" for another app's key means nothing.
    *fake.app_client_id.lock().expect("lock") = "Iv23other";
    let r = check_links(settings, now, Mode::Report)
        .await
        .expect("check");
    assert_eq!((r.gone, r.repos_gone, r.unchecked), (0, 0, 3));
    *fake.app_client_id.lock().expect("lock") = common::github::CLIENT_ID;

    // One of GitHub's answers alone does not say that it is gone.
    fake.known.lock().expect("lock").push(OTHER_INSTALLATION);
    // A repo count that does not match the list: one could look gone.
    *fake.extra_count.lock().expect("lock") = 1;
    let r = check_links(settings, now, Mode::RemoveGone)
        .await
        .expect("check");
    assert_eq!((r.gone, r.repos_gone, r.unchecked, r.removed), (0, 0, 3, 0));
    *fake.known.lock().expect("lock") = vec![INSTALLATION];
    *fake.extra_count.lock().expect("lock") = 0;
    // A suspended one still exists, and that is no failure.
    fake.suspended.lock().expect("lock").push(INSTALLATION);
    let r = check_links(settings, now, Mode::Report)
        .await
        .expect("check");
    assert_eq!((r.suspended, r.repos_gone, r.unchecked), (2, 0, 0));
    fake.suspended.lock().expect("lock").clear();

    // After a restore: what GitHub no longer knows, not what looks idle.
    let r = check_links(settings, now, Mode::RemoveGone)
        .await
        .expect("check");
    assert_eq!((r.idle, r.gone, r.removed), (1, 1, 1));
    assert!(linked(INSTALLATION, "idle") && !linked(OTHER_INSTALLATION, "uninstalled"));
    link(OTHER_INSTALLATION, "uninstalled", now);
    link(INSTALLATION, "live", now);

    let r = check_links(settings, now, Mode::Remove)
        .await
        .expect("check");
    assert_eq!(
        r,
        Report {
            removed: 2,
            ..expected
        }
    );
    assert!(linked(INSTALLATION, "live") && linked(INSTALLATION, "renewed"));
    assert!(!linked(INSTALLATION, "idle") && !linked(OTHER_INSTALLATION, "uninstalled"));
    assert!(store
        .link_allows(INSTALLATION, "live", REPO)
        .expect("allows"));
    assert!(!store
        .link_allows(INSTALLATION, "live", 3_333)
        .expect("allows"));
    {
        let calls = fake.calls.lock().expect("lock");
        assert_eq!(
            calls.installation_tokens,
            calls.revoked_installation_tokens + 5,
            "the refused ones"
        );
    }
}

/// A repo that left a user's own account goes with its bindings, and the
/// link goes when that account is no longer theirs alone.
#[tokio::test]
async fn cleanup_checks_own_account_links() {
    use tamma_brain_core::github::SeatRef;
    use tamma_brain_server::github::cleanup::{check_links, Mode};
    let (h, fake) = harness().await;
    *fake.account.lock().expect("lock") = (GITHUB_USER, "User");
    let a = h.client("t1", "s1").await;
    connect(&a, "good", INSTALLATION).await;
    let store = h.state.github.store();
    let seat = SeatRef::new("t1", "s1").expect("seat");
    let now = h.now();
    for repo in [REPO, 3_333] {
        store
            .bind_repo(INSTALLATION, repo, &seat, now)
            .expect("bind");
    }
    let check = || check_links(&h.state.github.settings, now, Mode::Remove);
    let r = check().await.expect("check");
    assert_eq!((r.repos_gone, r.moved, r.removed), (1, 0, 0));
    assert_eq!(store.bound_repos(INSTALLATION).expect("bound"), vec![REPO]);

    *fake.account.lock().expect("lock") = (GITHUB_USER, "Organization");
    let r = check().await.expect("check");
    assert_eq!((r.moved, r.removed), (1, 1));
    assert!(!store.is_linked(INSTALLATION, "t1").expect("linked"));
    assert!(store.bound_repos(INSTALLATION).expect("bound").is_empty());
}

/// A colleague's bindings go with the link they were made through.
#[tokio::test]
async fn a_disconnect_ends_the_bindings_made_through_the_link() {
    let (h, _fake) = harness().await;
    let (a, b) = (h.client("t1", "s1").await, h.client("t1", "s2").await);
    connect(&a, "good", INSTALLATION).await;
    assert_eq!(
        bind(&b, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
    let r = seat_delete(&a, "/v2/github/installations").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let store = h.state.github.store();
    assert!(store
        .repo_seats(INSTALLATION, REPO, h.now())
        .expect("seats")
        .is_empty());
}

#[tokio::test]
async fn redirect_on_update_never_links_without_a_state() {
    let (h, fake) = harness().await;
    let a = h.client("t1", "s1").await;
    let update = |inst: u64, code: &str| {
        format!("/v2/github/callback?code={code}&installation_id={inst}&setup_action=update")
    };
    let revoked = || fake.calls.lock().expect("lock").revoked_user_tokens.len();

    // Not linked yet: the user can access installation 7, but an update
    // redirect links nothing and points to Tamma Desktop.
    let r = h.get(&update(7, "good")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    assert!(text(&r).contains("Connect from Tamma Desktop"));
    assert_eq!(
        revoked(),
        0,
        "no link to update: GitHub is not called at all"
    );
    let store = h.state.github.store();
    assert!(!store.is_linked(7, "t1").expect("linked"));
    assert!(store.installation_links(7).expect("links").is_empty());

    // Linked through the normal flow, then updated: refreshed, "Updated".
    assert_eq!(
        connect(&a, "good", INSTALLATION).await.status,
        StatusCode::OK
    );
    let before = store.installation_links(INSTALLATION).expect("links");
    h.advance(5_000);
    let r = h.get(&update(INSTALLATION, "good")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    assert!(text(&r).contains("Updated"));
    let after = store.installation_links(INSTALLATION).expect("links");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].seat, before[0].seat);
    assert_eq!(after[0].linked_at_ms, before[0].linked_at_ms + 5_000);
    assert_eq!(revoked(), 2, "connect + update, each revoked");

    // A user who cannot access the installation, a bad code, no code:
    // nothing changes.
    fake.user_installations.lock().expect("lock").clear();
    let r = h.get(&update(INSTALLATION, "good")).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(text(&r).contains("Connect from Tamma Desktop"));
    assert_eq!(
        h.get(&update(INSTALLATION, "bad")).await.status,
        StatusCode::BAD_GATEWAY
    );
    let r = h
        .get(&format!(
            "/v2/github/callback?installation_id={INSTALLATION}&setup_action=update"
        ))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        store.installation_links(INSTALLATION).expect("links"),
        after
    );

    // Without a state, an install redirect is refused outright.
    let r = h
        .get(&format!(
            "/v2/github/callback?code=good&installation_id={INSTALLATION}&setup_action=install"
        ))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(text(&r).contains("Connect from Tamma Desktop"));
}

/// An attacker who gets a victim to finish the attacker's install link
/// cannot attach the victim's installation: the ticket reaches only the
/// victim's browser (code page) or the victim's own loopback port.
#[tokio::test]
async fn a_victim_finishing_an_attackers_link_attaches_nothing() {
    let (h, _) = harness().await;
    let attacker = h.client("t-evil", "s-evil").await;
    let victim = h.client("t-victim", "s-victim").await;

    // No port: the ticket is a code shown on the (victim's) page.
    let state = start(&attacker, None).await;
    let r = callback(&h, "good", INSTALLATION, &state).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    assert!(text(&r).contains("Enter this code in Tamma Desktop"));
    assert_eq!(r.headers["referrer-policy"], "no-referrer");
    let ticket = ticket_of(&r).expect("code");
    // The attacker does not have the code; guessing finds nothing.
    for guess in ["00000-00000", "ZZZZZ-ZZZZZ"] {
        assert_eq!(
            confirm(&attacker, guess).await.status,
            StatusCode::NOT_FOUND
        );
    }
    // The victim's own Desktop cannot use it either (it was started by the
    // attacker's seat), and the attempt spends it.
    assert_eq!(
        confirm(&victim, &ticket).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        confirm(&attacker, &ticket).await.status,
        StatusCode::NOT_FOUND
    );
    for c in [&attacker, &victim] {
        let r = seat_get(c, "/v2/github/installations", false).await;
        assert_eq!(r.body["installation_ids"], json!([]));
    }
    assert_eq!(
        bind(&attacker, INSTALLATION, REPO).await.status,
        StatusCode::FORBIDDEN
    );

    // The legitimate flow through the code page works.
    let state = start(&victim, None).await;
    let ticket = ticket_of(&callback(&h, "good", INSTALLATION, &state).await).expect("code");
    assert_eq!(confirm(&victim, &ticket).await.status, StatusCode::OK);
    assert_eq!(
        bind(&victim, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
}

/// An outside collaborator on one repo of an org installation can link it,
/// but can bind only the repos their GitHub account can access.
#[tokio::test]
async fn only_repos_the_linking_user_can_access_can_be_bound() {
    let (h, fake) = harness().await;
    *fake.user_repos.lock().expect("lock") = vec![REPO];
    let a = h.client("t1", "s1").await;
    let r = connect(&a, "good", INSTALLATION).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["repo_ids"], json!([REPO]));
    assert_eq!(
        bind(&a, INSTALLATION, REPO).await.status,
        StatusCode::CREATED
    );
    let r = bind(&a, INSTALLATION, REPO_2).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);

    // Access granted later is picked up by "Redirect on update".
    *fake.user_repos.lock().expect("lock") = vec![REPO, REPO_2];
    let r = h
        .get(&format!(
            "/v2/github/callback?code=good&installation_id={INSTALLATION}&setup_action=update"
        ))
        .await;
    assert!(text(&r).contains("Updated"), "{}", text(&r));
    assert_eq!(
        bind(&a, INSTALLATION, REPO_2).await.status,
        StatusCode::CREATED
    );

    // A repo removed from the installation leaves the link's list too.
    hook(
        &h,
        "installation_repositories",
        &delivery(),
        &json!({"action": "removed", "installation": {"id": INSTALLATION},
                "repositories_added": [], "repositories_removed": [{"id": REPO_2}]}),
    )
    .await;
    assert_eq!(
        bind(&a, INSTALLATION, REPO_2).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn malformed_callback_queries_get_the_private_page() {
    let (h, _) = harness().await;
    let r = h.get("/v2/github/callback?code=a&code=b&state=s").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(text(&r).contains("Couldn't confirm this installation"));
    assert_eq!(r.headers["referrer-policy"], "no-referrer");
    assert_eq!(r.headers["cache-control"], "no-store");
    // The webhook refuses a missing signature before reading any body.
    let r = hook_raw(&h, "issues", &delivery(), b"{}", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // ping and unsubscribed events are signature-checked too.
    let fake = Some(format!("sha256={}", "0".repeat(64)));
    for event in ["ping", "push"] {
        let r = hook_raw(&h, event, &delivery(), b"{}", fake.clone()).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{event}");
    }
    let r = hook_raw(
        &h,
        "ping",
        &delivery(),
        b"{}",
        Some(sign(b"{}", WEBHOOK_SECRET)),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}
