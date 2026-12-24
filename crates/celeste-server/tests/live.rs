use celeste_agent::{Agent, EventKind, IdleReason};
use celeste_client::{Client, SessionOptions};
use celeste_core::Message;
use celeste_providers::{ProviderId, ProviderModel};
use celeste_server::{Config, Server};
use std::sync::Arc;

#[tokio::test]
#[ignore = "needs a network and DEEPSEEK_API_KEY"]
async fn a_thread_answers_a_question_against_a_real_provider() {
    if std::env::var("DEEPSEEK_API_KEY").is_err() {
        eprintln!("skipped: DEEPSEEK_API_KEY is not set");
        return;
    }
    let provider = ProviderId::DeepSeek
        .config()
        .with_key_from_env("DEEPSEEK_API_KEY");
    let model = ProviderModel::new(provider, "deepseek-chat").expect("the model should build");

    let mut handle = Agent::new(Arc::new(model)).spawn();

    handle.say(Message::user("Reply with exactly the word: pong"));

    let mut text = String::new();
    let mut committed = 0;
    loop {
        let event = handle.next().await.expect("the thread should answer");
        match event.kind {
            EventKind::Delta {
                delta: celeste_core::Delta::Text { text: chunk },
            } => text.push_str(&chunk),
            EventKind::Committed { content } if content.role == celeste_core::Role::Assistant => {
                committed += 1;
                assert!(
                    content.text().to_lowercase().contains("pong"),
                    "{content:?}"
                );
            }
            EventKind::Failed { error } => panic!("the thread failed: {error}"),
            EventKind::Idle { reason } => {
                assert!(matches!(reason, IdleReason::TurnComplete), "{reason:?}");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(committed, 1, "one message, committed once");
    assert!(!text.trim().is_empty(), "no deltas arrived");
}

#[tokio::test]
#[ignore = "needs a network and DEEPSEEK_API_KEY"]
async fn a_thread_reads_a_file_with_a_tool_and_answers_from_it() {
    if std::env::var("DEEPSEEK_API_KEY").is_err() {
        eprintln!("skipped: DEEPSEEK_API_KEY is not set");
        return;
    }
    let dir = tempfile::tempdir().expect("a temporary workspace");
    std::fs::write(dir.path().join("notes.txt"), "the secret word is orchid\n").expect("a file");

    let config_dir = tempfile::tempdir().unwrap();
    Config {
        read_only_workspace: Some(dir.path().to_owned()),
        ..Config::default()
    }
    .save(&config_dir.path().join(Config::FILE_NAME))
    .unwrap();
    let listener = Server::load_or_init_in(config_dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(config_dir.path()).unwrap();
    let server = tokio::spawn(listener.serve());
    let mut handle = client
        .create(SessionOptions::new("deepseek", "deepseek-chat"))
        .await
        .unwrap();

    handle
        .say(Message::user(
            "Use the read tool on notes.txt, then tell me the secret word. \
         Answer with just the word.",
        ))
        .await
        .unwrap();

    let mut tool_calls_ok = 0;
    let mut final_text = String::new();
    let mut tool_text = String::new();
    loop {
        let event = handle.next().await.expect("the thread should answer");
        match event.kind {
            EventKind::ToolFinished(result) => {
                if !result.is_error() {
                    tool_calls_ok += 1;
                    tool_text.push_str(result.text());
                }
            }
            EventKind::Committed { content } if content.role == celeste_core::Role::Assistant => {
                final_text = content.text();
            }
            EventKind::Failed { error } => panic!("the thread failed: {error}"),
            EventKind::Idle { .. } => break,
            _ => {}
        }
    }

    server.abort();
    assert!(tool_calls_ok >= 1, "the model should have read the file");
    assert!(tool_text.contains("orchid"), "the tool read {tool_text:?}");
    assert!(
        final_text.to_lowercase().contains("orchid"),
        "the answer was {final_text:?}"
    );
}
