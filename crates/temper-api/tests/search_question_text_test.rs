#![cfg(feature = "test-db")]
//! The question text both query doors accept: pasted dividers, tables, control characters and long
//! passages are answered like any other question.

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;

struct Caller {
    app: common::TestApp,
    token: String,
}

impl Caller {
    async fn post(&self, path: &str, body: Value) -> Value {
        let resp = self
            .app
            .client
            .post(self.app.url(path))
            .header("Authorization", format!("Bearer {}", self.token))
            .json(&body)
            .send()
            .await
            .expect("request");
        let status = resp.status();
        let answer: Value = resp.json().await.expect("a JSON body");
        assert!(status.is_success(), "{path} answered {status}: {answer}");
        answer
    }

    /// The titles `/api/search`'s exact arm returns.
    async fn search(&self, query: &str) -> Vec<String> {
        // A caller-supplied vector, so the server embeds nothing.
        let body = json!({ "query": query, "embedding": vec![0.1_f32; 768] });
        titles(&self.post("/api/search", body).await["exact"]["hits"])
    }

    /// The titles a one-stage `find-exact` returns.
    async fn query(&self, query: &str) -> Vec<String> {
        let plan = json!({
            "stages": [
                { "name": "hits", "act": "find-exact", "intention": { "query": query } }
            ],
            "outcome": { "returns": [ { "stage": "hits", "with": [] } ] }
        });
        titles(&self.post("/api/query", plan).await["returned"]["hits"]["produced"]["hits"])
    }
}

fn titles(hits: &Value) -> Vec<String> {
    let mut titles: Vec<String> = hits
        .as_array()
        .unwrap_or_else(|| panic!("hits is an array, got {hits}"))
        .iter()
        .map(|h| {
            h["resource"]["title"]
                .as_str()
                .expect("a title")
                .to_string()
        })
        .collect();
    titles.sort();
    titles
}

async fn caller_with(pool: PgPool, resources: &[&str]) -> Caller {
    let app = common::setup_test_app(pool).await;
    let email = format!("question-text-{}@example.com", uuid::Uuid::new_v4());
    let (profile, context) =
        common::fixtures::create_test_profile_with_context(&app.pool, &email).await;
    let token = common::generate_test_jwt(&format!("test|{profile}"), &email);
    let caller = Caller { app, token };
    for title in resources {
        let body = json!({
            "kb_context_id": context.to_string(),
            "doc_type": "research",
            "origin_uri": format!("test://question-text-{}", uuid::Uuid::new_v4()),
            "title": title,
        });
        caller.post("/api/resources", body).await;
    }
    caller
}

/// Each question finds the same resources at both doors.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_pasted_question_is_answered_at_both_doors(pool: PgPool) {
    let caller = caller_with(pool, &["zkestrel zmerlin", "zkestrel zosprey"]).await;
    let both = vec!["zkestrel zmerlin", "zkestrel zosprey"];
    let divider = "-".repeat(80);
    let cases = [
        (
            format!("zkestrel {divider} zmerlin"),
            vec!["zkestrel zmerlin"],
        ),
        (format!("zkestrel\n{divider}\n"), both.clone()),
        // An odd run negates what follows it, as one minus sign does.
        (
            format!("zkestrel {divider}-zmerlin"),
            vec!["zkestrel zosprey"],
        ),
        (
            format!("| zkestrel |\n|{0}|{0}|\n| zmerlin |", "-".repeat(20)),
            vec!["zkestrel zmerlin"],
        ),
        ("- ".repeat(60) + "zkestrel", both.clone()),
        (
            format!("zkestrel <{divider}> zmerlin"),
            vec!["zkestrel zmerlin"],
        ),
        ("-----<".repeat(8) + "zkestrel", both.clone()),
        ("zkestrel\0zmerlin".to_string(), vec!["zkestrel zmerlin"]),
        (divider.clone(), vec![]),
        // As ordinary questions are.
        ("zkestrel -zmerlin".to_string(), vec!["zkestrel zosprey"]),
        ("\"zkestrel zosprey\"".to_string(), vec!["zkestrel zosprey"]),
        ("zmerlin or zosprey".to_string(), both.clone()),
    ];
    for (question, expected) in cases {
        assert_eq!(
            caller.search(&question).await,
            expected,
            "/api/search {question:?}"
        );
        assert_eq!(
            caller.query(&question).await,
            expected,
            "/api/query {question:?}"
        );
    }
}

/// A question of many words needs every one of them, at both doors.
#[sqlx::test(migrator = "temper_api::MIGRATOR")]
async fn a_question_of_many_words_needs_them_all_at_both_doors(pool: PgPool) {
    let words: Vec<String> = (0..30).map(|i| format!("zterm{i}")).collect();
    let (whole, short) = (words.join(" "), words[1..].join(" "));
    let caller = caller_with(pool, &[&whole, &short]).await;
    for (question, expected) in [
        (whole.clone(), vec![whole.clone()]),
        (format!("\"{whole}\""), vec![whole.clone()]),
        (format!("{short} -zterm0"), vec![short.clone()]),
    ] {
        assert_eq!(
            caller.search(&question).await,
            expected,
            "/api/search {question:?}"
        );
        assert_eq!(
            caller.query(&question).await,
            expected,
            "/api/query {question:?}"
        );
    }
}
