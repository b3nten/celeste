use super::*;
use celeste_client::{ModelConfig, PreferenceChange};

#[tokio::test]
async fn stopping_a_worker_after_disabling_delegation_unblocks_the_parent() {
    use celeste_core::{Script, ScriptedModel};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    celeste_server::Config {
        title_model: celeste_server::config::TitleModel::Disabled,
        ..Default::default()
    }
    .save(&dir.path().join(celeste_server::Config::FILE_NAME))
    .unwrap();
    let parent = Arc::new(ScriptedModel::named(
        "parent",
        vec![
            Script::calls(vec![ToolCall::new(
                "a",
                "spawn_worker",
                json!({"task":"check the tests"}),
            )]),
            Script::says("waiting"),
            Script::says("worker stopped"),
        ],
    ));
    let worker = Arc::new(ScriptedModel::named("fast", vec![Script::hanging("busy")]));
    let p = parent.clone();
    let listener = celeste_server::Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, model| {
            if model == "fast" {
                Ok(worker.clone())
            } else {
                Ok(p.clone())
            }
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client, SessionOptions::new("scripted", "parent"), workspace);
    enter(&mut app, "/new").await;
    enter(&mut app, "/worker scripted:fast").await;
    enter(&mut app, "delegate").await;
    while !app.waiting_for_subagents {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    enter(&mut app, "/worker none").await;
    enter(&mut app, "/workers").await;
    let screen = render(&mut app, 80, 16);
    assert!(
        screen.contains("scripted:fast") && screen.contains("check the tests"),
        "{screen}"
    );
    app.handle(ctrl('x')).await.unwrap();
    until_idle(&mut app).await;
    assert!(app.instances.is_empty());
    assert!(
        !parent
            .requests()
            .last()
            .unwrap()
            .tools
            .iter()
            .any(|t| t.name.contains("worker"))
    );
    service.abort();
}

#[tokio::test]
async fn none_is_worker_only_and_disables_without_changing_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, service) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    let original = app.options.main_model();
    enter(&mut app, "/worker").await;
    let picker = render(&mut app, 96, 24);
    assert!(picker.contains("› None") && picker.contains("Disable workers"));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    enter(&mut app, "/model").await;
    assert!(!render(&mut app, 96, 24).contains("Disable workers"));
    app.handle(key(KeyCode::Esc)).await.unwrap();
    enter(&mut app, "/worker other:fast").await;
    let default = ModelConfig {
        provider: "other".into(),
        model: "fast".into(),
        reasoning: None,
    };
    assert_eq!(
        client.preferences().await.unwrap().worker,
        Some(default.clone())
    );
    enter(&mut app, "/new").await;
    let id = app.thread.unwrap();
    assert_eq!(app.options.worker, Some(default.clone()));
    enter(&mut app, "/worker").await;
    assert!(render(&mut app, 96, 24).contains("› other • fast"));
    app.handle(key(KeyCode::Up)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.options.worker, None);
    assert_eq!(app.options.main_model(), original);
    assert_eq!(
        client.attach(id).await.unwrap().snapshot().options.worker,
        None
    );
    assert_eq!(client.fork_thread(id).await.unwrap().options.worker, None);
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.options.worker, None);
    enter(&mut app, "/back").await;
    assert_eq!(app.options.worker, Some(default));
    enter(&mut app, "/worker none").await;
    assert_eq!(client.preferences().await.unwrap().worker, None);
    assert_eq!(app.options.main_model(), original);
    service.abort();
}

#[tokio::test]
async fn worker_configuration_is_independent_of_main_settings_and_is_copied_to_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (client, service) = scripted_server(&dir, vec![]).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let mut app = App::new(client.clone(), fixture().options, workspace);
    enter(&mut app, "/new").await;
    let id = app.thread.unwrap();
    enter(&mut app, "/worker scripted:next").await;
    let worker = app.options.worker.clone().unwrap();
    enter(&mut app, "/model scripted:next").await;
    while app.options.model != "next" {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    enter(&mut app, "/model").await;
    app.handle(key(KeyCode::Right)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    while app.options.reasoning != Some(Reasoning::Off) {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    assert_eq!(app.options.worker.as_ref(), Some(&worker));
    assert!(worker.reasoning.is_none());
    enter(&mut app, "/model scripted:another").await;
    while app.options.model != "another" {
        let event = next_event(&mut app).await;
        app.receive(event);
    }
    assert!(app.options.reasoning.is_none());
    assert_eq!(
        client
            .attach(id)
            .await
            .unwrap()
            .snapshot()
            .options
            .worker
            .as_ref(),
        Some(&worker)
    );
    assert_eq!(
        client
            .fork_thread(id)
            .await
            .unwrap()
            .options
            .worker
            .as_ref(),
        Some(&worker)
    );
    enter(&mut app, "/threads").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.options.model, "another");
    assert_eq!(app.options.worker, Some(worker));
    enter(&mut app, "/new").await;
    assert_eq!(app.options.model, "model");
    assert_eq!(app.options.worker, None);
    enter(&mut app, "/workers").await;
    assert!(render(&mut app, 80, 15).contains("No workers"));
    enter(&mut app, "/back").await;
    assert!(app.menus.is_empty() && !app.on_list());
    service.abort();
}

#[tokio::test]
async fn favourites_are_shared_and_picker_opens_on_current_not_first_favourite() {
    let dir = tempfile::tempdir().unwrap();
    let (client, service) = scripted_server(&dir, vec![]).await;
    let mut app = App::new(client.clone(), fixture().options, fixture().workspace);
    let favourite = ModelConfig {
        provider: "p".into(),
        model: "fast".into(),
        reasoning: Some(Reasoning::High),
    };
    client
        .update_preferences(PreferenceChange::Favourite(favourite.clone()))
        .await
        .unwrap();
    enter(&mut app, "/model").await;
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("★ p • fast") && screen.contains("› provider • model"));
    app.handle(key(KeyCode::Right)).await.unwrap();
    app.handle(ctrl('f')).await.unwrap();
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(app.options.reasoning, None);
    assert_eq!(
        client.preferences().await.unwrap().favourites[1].reasoning,
        Some(Reasoning::Off)
    );
    enter(&mut app, "/worker").await;
    app.handle(key(KeyCode::Down)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.options.worker, Some(favourite.clone()));
    enter(&mut app, "/model p:fast").await;
    enter(&mut app, "/model").await;
    app.handle(key(KeyCode::Left)).await.unwrap();
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.options.reasoning, Some(Reasoning::Medium));
    assert_eq!(app.options.worker, Some(favourite.clone()));
    let prefs = client.preferences().await.unwrap();
    assert_eq!(prefs.model, Some(app.options.main_model()));
    assert_eq!(prefs.favourites[0], favourite);
    service.abort();
}
